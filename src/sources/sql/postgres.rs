//! PostgreSQL, queried in `READ ONLY` transactions.
//!
//! Arguments are sent in text form with the type PostgreSQL infers for the
//! parameter, so a string argument can be compared with a `uuid` or a `date`
//! column as it would be in `psql`. PostgreSQL also writes the rows as JSON,
//! which gives every type it has a defined form.

use std::collections::BTreeSet;
use std::error::Error as StdError;
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::Context;
use bytes::BytesMut;
use futures_util::{pin_mut, TryStreamExt};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::CertificateDer;
use serde_json::Value;
use tokio::time::Instant;
use tokio_postgres::error::SqlState;
use tokio_postgres::types::{to_sql_checked, Format, IsNull, ToSql, Type};
use tokio_postgres::{Client, Config, Error, Transaction};
use tokio_postgres_rustls::MakeRustlsConnect;

use super::{check_columns, Failure, Rows};
use crate::query::Query;
use crate::tools::as_text;

pub struct Postgres {
    config: Config,
    tls: MakeRustlsConnect,
    /// Connections not in use. There are never more than calls allowed at
    /// once.
    idle: Mutex<Vec<Client>>,
    /// Queries the database has accepted.
    checked: Mutex<BTreeSet<String>>,
}

/// How an attempt on one connection ended.
enum Attempt {
    /// No transaction could be begun, so nothing has run.
    NotBegun(Failure),
    Failed(Failure),
}

impl From<Failure> for Attempt {
    fn from(f: Failure) -> Self {
        Self::Failed(f)
    }
}

impl Postgres {
    pub fn new(config: &Config, ca_file: Option<&Path>) -> anyhow::Result<Self> {
        Ok(Self {
            config: config.clone(),
            tls: MakeRustlsConnect::new(tls(ca_file)?),
            idle: Mutex::new(Vec::new()),
            checked: Mutex::new(BTreeSet::new()),
        })
    }

    pub async fn verify(&self, query: &Query) -> Result<(), Failure> {
        let idle = self.idle.lock().expect("not poisoned").pop();
        let mut client = match idle {
            Some(client) => client,
            None => self.connect().await?,
        };
        let tx = client
            .build_transaction()
            .read_only(true)
            .start()
            .await
            .map_err(failure)?;
        self.check(&tx, query).await?;
        // What is sent is the query wrapped; see `wrapped`.
        tx.prepare(&wrapped(&query.sql, 1, 1))
            .await
            .map_err(failure)?;
        tx.commit().await.map_err(failure)?;
        self.put_back(client);
        Ok(())
    }

    pub async fn fetch(
        &self,
        query: &Query,
        values: &[Value],
        mut rows: Rows,
        deadline: Instant,
    ) -> Result<Rows, Failure> {
        loop {
            let idle = self.idle.lock().expect("not poisoned").pop();
            let (mut client, reused) = match idle {
                Some(client) => (client, true),
                None => (self.connect().await?, false),
            };
            let result = self
                .attempt(&mut client, query, values, &mut rows, deadline)
                .await;
            return match result {
                // The server closed the connection while it was idle. That
                // shows as a closed connection or as the server's parting
                // message, depending on which is noticed first.
                Err(Attempt::NotBegun(_)) if reused => continue,
                Err(Attempt::NotBegun(f)) => Err(f),
                Ok(()) => {
                    self.put_back(client);
                    Ok(rows)
                }
                // The transaction was rolled back when it was dropped, so the
                // connection can be used again.
                Err(Attempt::Failed(f)) => {
                    self.put_back(client);
                    Err(f)
                }
            };
        }
    }

    async fn attempt(
        &self,
        client: &mut Client,
        query: &Query,
        values: &[Value],
        rows: &mut Rows,
        deadline: Instant,
    ) -> Result<(), Attempt> {
        let tx = client
            .build_transaction()
            .read_only(true)
            .start()
            .await
            .map_err(|e| Attempt::NotBegun(failure(e)))?;
        // Giving up here does not stop the query there; this does.
        let left = deadline.saturating_duration_since(Instant::now());
        tx.batch_execute(&format!(
            "SET LOCAL statement_timeout = {}",
            left.as_millis().clamp(1, i32::MAX as u128)
        ))
        .await
        .map_err(failure)?;
        self.check(&tx, query).await?;

        let statement = tx
            .prepare(&wrapped(&query.sql, rows.max_rows, rows.max_bytes))
            .await
            .map_err(failure)?;
        let arguments: Vec<Argument> = values.iter().map(Argument::new).collect();
        {
            let stream = tx.query_raw(&statement, arguments).await.map_err(failure)?;
            pin_mut!(stream);
            while let Some(row) = stream.try_next().await.map_err(failure)? {
                match row.try_get::<_, Option<&str>>(0).map_err(failure)? {
                    Some(json) => rows.push(json)?,
                    None if rows.count == rows.max_rows => rows.push("")?,
                    None => return Err(rows.too_large().into()),
                };
            }
        }
        tx.commit().await.map_err(failure)?;
        Ok(())
    }

    /// Have the database parse a query as written, once.
    async fn check(&self, tx: &Transaction<'_>, query: &Query) -> Result<(), Failure> {
        if self
            .checked
            .lock()
            .expect("not poisoned")
            .contains(&query.sql)
        {
            return Ok(());
        }
        let statement = tx.prepare(&query.sql).await.map_err(failure)?;
        check_columns(statement.columns().iter().map(|c| c.name()))?;
        self.checked
            .lock()
            .expect("not poisoned")
            .insert(query.sql.clone());
        Ok(())
    }

    async fn connect(&self) -> Result<Client, Failure> {
        let (client, connection) = self.config.connect(self.tls.clone()).await.map_err(|e| {
            tracing::warn!(error = %chain(&e), "cannot connect to the database");
            Failure::Unavailable
        })?;
        tokio::spawn(async move {
            if let Err(e) = connection.await {
                tracing::debug!(error = %chain(&e), "a database connection ended");
            }
        });
        Ok(client)
    }

    fn put_back(&self, client: Client) {
        if !client.is_closed() {
            self.idle.lock().expect("not poisoned").push(client);
        }
    }
}

/// The query with each row as one JSON text, or NULL for a row over
/// `max_bytes`, so that a huge value is never sent. One row more than
/// `max_rows` is asked for, to know whether there are more.
///
/// The line breaks keep a trailing `--` comment from swallowing the rest.
fn wrapped(sql: &str, max_rows: usize, max_bytes: usize) -> String {
    let max_bytes = max_bytes.min(i32::MAX as usize);
    format!(
        "SELECT CASE WHEN pg_catalog.octet_length(j) <= {max_bytes} THEN j END FROM \
         (SELECT pg_catalog.row_to_json(t)::pg_catalog.text AS j FROM (\n{sql}\n) AS t \
         LIMIT {}) AS r",
        max_rows + 1
    )
}

/// An argument in PostgreSQL's text form, whatever the parameter's type. The
/// database parses it, and refuses what does not fit.
#[derive(Debug)]
struct Argument(Option<String>);

impl Argument {
    fn new(value: &Value) -> Self {
        Self((!value.is_null()).then(|| as_text(value)))
    }
}

impl ToSql for Argument {
    fn to_sql(
        &self,
        _: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn StdError + Sync + Send>> {
        Ok(match &self.0 {
            None => IsNull::Yes,
            Some(text) => {
                out.extend_from_slice(text.as_bytes());
                IsNull::No
            }
        })
    }

    fn accepts(_: &Type) -> bool {
        true
    }

    fn encode_format(&self, _: &Type) -> Format {
        Format::Text
    }

    to_sql_checked!();
}

fn tls(ca_file: Option<&Path>) -> anyhow::Result<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    match ca_file {
        None => roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned()),
        Some(path) => {
            let what = || format!("`ca-file` {}", path.display());
            for certificate in CertificateDer::pem_file_iter(path).with_context(what)? {
                roots
                    .add(certificate.with_context(what)?)
                    .with_context(what)?;
            }
            anyhow::ensure!(!roots.is_empty(), "{} holds no certificate", what());
        }
    }
    // The provider the http source's client uses too. It is deprecated only for
    // having no post-quantum key exchange; aws-lc is the
    // alternative, and heavier to cross-compile.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    Ok(rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth())
}

/// What the model is told: the database's message, without the details and
/// hints that can quote data or name other objects.
fn failure(e: Error) -> Failure {
    let Some(db) = e.as_db_error() else {
        tracing::warn!(error = %chain(&e), "the database connection failed");
        return Failure::Unavailable;
    };
    if *db.code() == SqlState::QUERY_CANCELED {
        return Failure::TimedOut;
    }
    // Connection, resource, operator and internal errors say nothing about
    // the query.
    let class = &db.code().code()[..2];
    if ["08", "53", "57", "58", "XX"].contains(&class) {
        tracing::warn!(error = %chain(&e), "the database could not run a query");
        return Failure::Unavailable;
    }
    let mut message = format!("the query failed: {}", db.message());
    if *db.code() == SqlState::INDETERMINATE_DATATYPE {
        // `:since IS NULL` alone says nothing about the type of `:since`.
        message.push_str("; give it one with a cast, such as `:name::date`");
    }
    Failure::Refused(message)
}

/// An error with its causes; a driver error alone says only where it arose.
fn chain(e: &Error) -> String {
    let mut text = e.to_string();
    let mut source = e.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}
