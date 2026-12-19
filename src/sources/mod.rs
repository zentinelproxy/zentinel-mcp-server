//! The systems tools are served from.
//!
//! A closed set: each source is a type in this module, configured
//! declaratively. There is no scripting and no command execution source.

pub mod http;
pub mod sql;

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use anyhow::Context;
use serde_json::{Map, Value};

use crate::config::{Action, Config, Source, Tool};

/// What a tool call produced, before it is put into a `tools/call` result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// The text returned to the model.
    pub text: String,
    /// Whether the call failed. A failed call is still a result, so the model
    /// can read why and correct itself.
    pub is_error: bool,
}

impl Outcome {
    pub fn ok(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: false,
        }
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: true,
        }
    }

    pub fn timed_out(limit: Duration) -> Self {
        Self::error(format!(
            "the request did not complete within {} ms",
            limit.as_millis()
        ))
    }
}

enum Runtime {
    Http(http::HttpRuntime),
    Sql(sql::SqlRuntime),
}

/// The running sources, by name.
pub struct Sources(BTreeMap<String, Runtime>);

impl Sources {
    pub fn new(config: &Config) -> anyhow::Result<Self> {
        let mut sources = BTreeMap::new();
        for (name, source) in &config.sources {
            let runtime = match source {
                Source::Http(s) => Runtime::Http(http::HttpRuntime::new(s.clone())?),
                Source::Sql(s) => Runtime::Sql(
                    sql::SqlRuntime::new(s.clone())
                        .with_context(|| format!("source \"{name}\""))?,
                ),
            };
            sources.insert(name.clone(), runtime);
        }
        Ok(Self(sources))
    }

    /// Have each database check the queries written for it.
    ///
    /// A query the database refuses is an error. A PostgreSQL server that
    /// cannot be reached is only a warning: it may come up later, and the
    /// queries are checked when they are first called.
    pub async fn verify<'a>(&self, tools: impl Iterator<Item = &'a Tool>) -> anyhow::Result<()> {
        let mut queries: BTreeMap<&str, Vec<_>> = BTreeMap::new();
        for tool in tools {
            if let Action::Query(query) = &tool.action {
                queries
                    .entry(&tool.source)
                    .or_default()
                    .push((tool.name.as_str(), query));
            }
        }
        for (name, queries) in queries {
            if let Some(Runtime::Sql(rt)) = self.0.get(name) {
                rt.verify(name, &queries).await?;
            }
        }
        Ok(())
    }

    /// Run a tool whose arguments have been checked.
    pub async fn call(&self, tool: &Tool, args: Option<&Map<String, Value>>) -> Outcome {
        let started = Instant::now();
        let outcome = match (self.0.get(&tool.source), &tool.action) {
            (Some(Runtime::Http(rt)), Action::Request { method, path }) => {
                rt.call(tool, *method, path, args).await
            }
            (Some(Runtime::Sql(rt)), Action::Query(query)) => rt.call(query, args).await,
            // Config::parse refuses a tool naming an undeclared source, and
            // reads its action according to the source's type.
            _ => Outcome::error("this tool's source is not configured"),
        };
        tracing::info!(
            tool = %tool.name,
            source = %tool.source,
            is_error = outcome.is_error,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "tool call"
        );
        outcome
    }
}
