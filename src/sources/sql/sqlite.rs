//! SQLite, opened read-only.
//!
//! Each call opens the file anew: that costs little, and a file replaced by a
//! newer one is picked up. Queries run on a blocking thread and stop at the
//! deadline through SQLite's progress handler.

use std::path::{Path, PathBuf};

use rusqlite::types::{Value as SqlValue, ValueRef};
use rusqlite::{Connection, ErrorCode, OpenFlags, Statement};
use serde_json::Value;
use tokio::sync::OwnedSemaphorePermit;
use tokio::time::Instant;

use super::{check_columns, Failure, Rows};
use crate::query::Query;

/// How many virtual machine steps run between looks at the clock.
const STEPS: i32 = 1000;

pub struct Sqlite {
    path: PathBuf,
}

impl Sqlite {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub async fn verify(&self, query: &Query) -> Result<(), Failure> {
        let (path, sql) = (self.path.clone(), query.sql.clone());
        blocking(move || {
            let connection = open(&path)?;
            prepare(&connection, &sql).map(drop)
        })
        .await
    }

    pub async fn fetch(
        &self,
        query: &Query,
        values: Vec<Value>,
        mut rows: Rows,
        deadline: Instant,
        slot: OwnedSemaphorePermit,
    ) -> Result<Rows, Failure> {
        let (path, sql) = (self.path.clone(), query.sql.clone());
        blocking(move || {
            let _slot = slot;
            let mut connection = open(&path)?;
            connection
                .busy_timeout(deadline.saturating_duration_since(Instant::now()))
                .map_err(failure)?;
            connection
                .progress_handler(STEPS, Some(move || Instant::now() >= deadline))
                .map_err(failure)?;
            let mut statement = prepare(&connection, &sql)?;
            for (i, value) in values.iter().enumerate() {
                statement
                    .raw_bind_parameter(i + 1, bind(value)?)
                    .map_err(failure)?;
            }
            let names: Vec<String> = statement
                .column_names()
                .map(|n| Value::from(n).to_string())
                .collect();
            let mut results = statement.raw_query();
            while let Some(row) = results.next().map_err(failure)? {
                let mut json = String::from("{");
                for (i, name) in names.iter().enumerate() {
                    if i > 0 {
                        json.push(',');
                    }
                    json.push_str(name);
                    json.push(':');
                    let value = row.get_ref(i).map_err(failure)?;
                    if size(&value) > rows.max_bytes.saturating_sub(json.len()) {
                        return Err(rows.too_large());
                    }
                    push_json(&mut json, value)?;
                }
                json.push('}');
                if !rows.push(&json)? {
                    break;
                }
            }
            Ok(rows)
        })
        .await
    }
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, Failure> + Send + 'static,
) -> Result<T, Failure> {
    tokio::task::spawn_blocking(f).await.unwrap_or_else(|e| {
        tracing::error!(error = %e, "a SQLite query panicked");
        Err(Failure::Refused("the query failed".into()))
    })
}

fn open(path: &Path) -> Result<Connection, Failure> {
    // Without SQLITE_OPEN_URI, so the path is only ever a path.
    Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| {
        tracing::warn!(path = %path.display(), error = %e, "cannot open the database");
        Failure::Unavailable
    })
}

fn prepare<'c>(connection: &'c Connection, sql: &str) -> Result<Statement<'c>, Failure> {
    let statement = connection.prepare(sql).map_err(failure)?;
    if !statement.readonly() {
        return Err(Failure::Refused("the query is not read-only".into()));
    }
    check_columns(statement.column_names())?;
    Ok(statement)
}

/// An argument as SQLite stores its type: booleans are 0 and 1.
fn bind(value: &Value) -> Result<SqlValue, Failure> {
    Ok(match value {
        Value::Null => SqlValue::Null,
        Value::Bool(b) => SqlValue::Integer(i64::from(*b)),
        Value::String(s) => SqlValue::Text(s.clone()),
        Value::Number(n) => match (n.as_i64(), n.as_f64()) {
            (Some(i), _) => SqlValue::Integer(i),
            (None, Some(f)) if !n.is_u64() => SqlValue::Real(f),
            _ => return Err(Failure::Refused(format!("{n} is out of range"))),
        },
        Value::Array(_) | Value::Object(_) => {
            return Err(Failure::Refused(
                "an argument may not be a list or object".into(),
            ))
        }
    })
}

/// At least how many bytes a value takes as JSON.
fn size(value: &ValueRef<'_>) -> usize {
    match value {
        ValueRef::Text(t) => t.len(),
        ValueRef::Blob(b) => b.len().saturating_mul(2),
        _ => 0,
    }
}

fn push_json(json: &mut String, value: ValueRef<'_>) -> Result<(), Failure> {
    use std::fmt::Write;
    match value {
        ValueRef::Null => json.push_str("null"),
        ValueRef::Integer(i) => json.push_str(&i.to_string()),
        // JSON has no infinity; text, as PostgreSQL gives it.
        ValueRef::Real(f) if f.is_infinite() => json.push_str(if f > 0.0 {
            "\"Infinity\""
        } else {
            "\"-Infinity\""
        }),
        ValueRef::Real(f) => json.push_str(&Value::from(f).to_string()),
        ValueRef::Text(t) => {
            let text = std::str::from_utf8(t)
                .map_err(|_| Failure::Refused("the result holds text that is not UTF-8".into()))?;
            json.push_str(&Value::from(text).to_string());
        }
        // Hexadecimal, as PostgreSQL gives `bytea`.
        ValueRef::Blob(b) => {
            json.push_str("\"\\\\x");
            for byte in b {
                let _ = write!(json, "{byte:02x}");
            }
            json.push('"');
        }
    }
    Ok(())
}

fn failure(e: rusqlite::Error) -> Failure {
    let message = match &e {
        // Without the query's text, which the full error repeats.
        rusqlite::Error::SqlInputError { msg, .. } => msg.clone(),
        _ => match e.sqlite_error_code() {
            Some(ErrorCode::OperationInterrupted) => return Failure::TimedOut,
            Some(ErrorCode::CannotOpen | ErrorCode::NotADatabase) => {
                tracing::warn!(error = %e, "cannot read the database");
                return Failure::Unavailable;
            }
            _ => e.to_string(),
        },
    };
    Failure::Refused(format!("the query failed: {message}"))
}
