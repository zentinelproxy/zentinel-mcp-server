//! The `sql` source: each tool is one declared, read-only query.
//!
//! Arguments are bound to the query's parameters and are never part of its
//! text. The database itself enforces that nothing is written: PostgreSQL
//! queries run in a `READ ONLY` transaction, SQLite files are opened read-only.
//! Every call is bounded by a timeout that also stops the query, a number of
//! rows and a result size.

mod postgres;
mod sqlite;

use std::collections::BTreeSet;
use std::sync::Arc;

use anyhow::bail;
use serde_json::{Map, Value};
use tokio::sync::Semaphore;
use tokio::time::Instant;

use super::Outcome;
use crate::config::{Database, SqlSource};
use crate::query::Query;

/// Why a query produced no result.
#[derive(Debug)]
enum Failure {
    /// It ran out of time.
    TimedOut,
    /// The database could not be reached. Details are logged, not returned.
    Unavailable,
    /// The database, or a check here, refused it.
    Refused(String),
}

enum Engine {
    Postgres(Box<postgres::Postgres>),
    Sqlite(sqlite::Sqlite),
}

pub struct SqlRuntime {
    source: SqlSource,
    engine: Engine,
    slots: Arc<Semaphore>,
}

impl SqlRuntime {
    pub fn new(source: SqlSource) -> anyhow::Result<Self> {
        let engine = match &source.database {
            Database::Postgres {
                connection,
                ca_file,
            } => {
                let pg = postgres::Postgres::new(connection, ca_file.as_deref())?;
                Engine::Postgres(Box::new(pg))
            }
            Database::Sqlite { path } => Engine::Sqlite(sqlite::Sqlite::new(path.clone())),
        };
        let slots = Arc::new(Semaphore::new(source.max_concurrent));
        Ok(Self {
            source,
            engine,
            slots,
        })
    }

    /// Have the database check the queries of the tools in `queries`.
    pub async fn verify(&self, source: &str, queries: &[(&str, &Query)]) -> anyhow::Result<()> {
        for (tool, query) in queries {
            let checked = tokio::time::timeout(self.source.timeout, async {
                match &self.engine {
                    Engine::Postgres(pg) => pg.verify(query).await,
                    Engine::Sqlite(db) => db.verify(query).await,
                }
            })
            .await
            .unwrap_or(Err(Failure::TimedOut));
            match (checked, &self.engine) {
                (Ok(()), _) => {}
                (Err(Failure::Refused(why)), _) => bail!("tool \"{tool}\" > `query`: {why}"),
                (Err(_), Engine::Sqlite(db)) => {
                    bail!("source \"{source}\": cannot read {}", db.path().display())
                }
                (Err(_), Engine::Postgres(_)) => {
                    tracing::warn!(
                        source,
                        "the database cannot be reached; its queries are unchecked until it can"
                    );
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    pub async fn call(&self, query: &Query, args: Option<&Map<String, Value>>) -> Outcome {
        let deadline = Instant::now() + self.source.timeout;
        let result = tokio::time::timeout_at(deadline, self.run(query, args, deadline)).await;
        match result.unwrap_or(Err(Failure::TimedOut)) {
            Ok(rows) => Outcome::ok(rows.finish()),
            Err(Failure::TimedOut) => Outcome::timed_out(self.source.timeout),
            Err(Failure::Unavailable) => Outcome::error("the database could not be reached"),
            Err(Failure::Refused(why)) => Outcome::error(why),
        }
    }

    async fn run(
        &self,
        query: &Query,
        args: Option<&Map<String, Value>>,
        deadline: Instant,
    ) -> Result<Rows, Failure> {
        // An argument left out is bound as NULL.
        let values: Vec<Value> = query
            .parameters
            .iter()
            .map(|p| args.and_then(|m| m.get(p)).cloned().unwrap_or(Value::Null))
            .collect();
        let rows = Rows::new(self.source.max_rows, self.source.max_response_bytes);
        let slot = Arc::clone(&self.slots)
            .acquire_owned()
            .await
            .map_err(|_| Failure::Unavailable)?;
        match &self.engine {
            Engine::Postgres(pg) => {
                let _slot = slot;
                pg.fetch(query, &values, rows, deadline).await
            }
            // The slot goes along, since the query's thread can outlive this
            // future by a moment when the call times out.
            Engine::Sqlite(db) => db.fetch(query, values, rows, deadline, slot).await,
        }
    }
}

/// Collects rows, each already JSON text, up to the source's limits.
struct Rows {
    json: String,
    count: usize,
    max_rows: usize,
    max_bytes: usize,
    truncated: bool,
}

impl Rows {
    fn new(max_rows: usize, max_bytes: usize) -> Self {
        Self {
            json: String::new(),
            count: 0,
            max_rows,
            max_bytes,
            truncated: false,
        }
    }

    /// Add a row. `false` means the row limit was reached and the row was left
    /// out.
    fn push(&mut self, row: &str) -> Result<bool, Failure> {
        if self.count == self.max_rows {
            self.truncated = true;
            return Ok(false);
        }
        if self.json.len() + row.len() + 1 > self.max_bytes {
            return Err(self.too_large());
        }
        if self.count > 0 {
            self.json.push(',');
        }
        self.json.push_str(row);
        self.count += 1;
        Ok(true)
    }

    fn too_large(&self) -> Failure {
        Failure::Refused(format!(
            "the result is larger than {} bytes; ask for less",
            self.max_bytes
        ))
    }

    fn finish(self) -> String {
        format!(
            "{{\"rows\":[{}],\"truncated\":{}}}",
            self.json, self.truncated
        )
    }
}

/// Rows are JSON objects, so two columns of one name would lose a value.
fn check_columns<'a>(names: impl Iterator<Item = &'a str>) -> Result<(), Failure> {
    let mut seen = BTreeSet::new();
    for name in names {
        if !seen.insert(name) {
            return Err(Failure::Refused(format!(
                "two columns are named \"{name}\"; give one another name with AS"
            )));
        }
    }
    Ok(())
}
