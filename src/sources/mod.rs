//! The systems tools are served from.
//!
//! A closed set: each source is a type in this module, configured
//! declaratively. There is no scripting and no command execution source.

pub mod http;

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::{Map, Value};

use crate::config::{Config, Source, Tool};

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
}

/// The running sources, by name.
pub struct Sources {
    http: BTreeMap<String, Arc<http::HttpRuntime>>,
}

impl Sources {
    pub fn new(config: &Config) -> anyhow::Result<Self> {
        let mut http = BTreeMap::new();
        for (name, source) in &config.sources {
            match source {
                Source::Http(s) => {
                    http.insert(name.clone(), Arc::new(http::HttpRuntime::new(s.clone())?));
                }
            }
        }
        Ok(Self { http })
    }

    /// Run a tool whose arguments have been checked.
    pub async fn call(&self, tool: &Tool, args: Option<&Map<String, Value>>) -> Outcome {
        match self.http.get(&tool.source) {
            Some(rt) => rt.call(tool, args).await,
            // Config::parse refuses a tool naming an undeclared source.
            None => Outcome::error("this tool's source is not configured"),
        }
    }
}
