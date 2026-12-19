//! The `http` source: each tool is one declared HTTP request.
//!
//! A call can only reach the source's `base-url`. Path arguments are
//! percent-encoded as a single segment (a `/` in a value is `%2F`), `.` and
//! `..` are refused as values, the finished URL is checked to still be under
//! the base, and redirects are not followed. Query arguments are encoded by the
//! URL builder and body arguments go into a JSON object, so no value is ever
//! spliced into a request as text.

use std::time::Instant;

use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde_json::{Map, Value};
use tokio::sync::Semaphore;
use url::Url;

use super::Outcome;
use crate::config::{HttpSource, Location, Tool};
use crate::tools::as_text;

/// Everything but RFC 3986 unreserved characters is encoded in a segment.
const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// How much of an error response is shown to the model.
const ERROR_PREVIEW_BYTES: usize = 2048;

pub struct HttpRuntime {
    source: HttpSource,
    client: reqwest::Client,
    slots: Semaphore,
}

impl HttpRuntime {
    pub fn new(source: HttpSource) -> anyhow::Result<Self> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(source.timeout)
            .build()?;
        let slots = Semaphore::new(source.max_concurrent);
        Ok(Self {
            source,
            client,
            slots,
        })
    }

    pub async fn call(&self, tool: &Tool, args: Option<&Map<String, Value>>) -> Outcome {
        let started = Instant::now();
        let outcome = match tokio::time::timeout(self.source.timeout, self.run(tool, args)).await {
            Ok(outcome) => outcome,
            Err(_) => Outcome::error(format!(
                "the request did not complete within {} ms",
                self.source.timeout.as_millis()
            )),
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

    async fn run(&self, tool: &Tool, args: Option<&Map<String, Value>>) -> Outcome {
        let url = match build_url(&self.source.base_url, tool, args) {
            Ok(u) => u,
            Err(e) => return Outcome::error(e),
        };
        let Ok(_slot) = self.slots.acquire().await else {
            return Outcome::error("the source is shutting down");
        };

        let method = reqwest::Method::from_bytes(tool.method.as_str().as_bytes())
            .expect("configured methods are valid");
        let mut request = self.client.request(method, url);
        for h in &self.source.headers {
            request = request.header(&h.name, &h.value);
        }
        if let Some(body) = body(tool, args) {
            request = request.json(&body);
        }

        let mut response = match request.send().await {
            Ok(r) => r,
            Err(e) => return Outcome::error(format!("the request failed: {}", describe(e))),
        };
        let status = response.status();
        let limit = self.source.max_response_bytes;
        let mut bytes = Vec::new();
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    if bytes.len() + chunk.len() > limit {
                        return Outcome::error(format!(
                            "the response is larger than {limit} bytes (HTTP {})",
                            status.as_u16()
                        ));
                    }
                    bytes.extend_from_slice(&chunk);
                }
                Ok(None) => break,
                Err(e) => {
                    return Outcome::error(format!("reading the response failed: {}", describe(e)))
                }
            }
        }
        let Ok(text) = String::from_utf8(bytes) else {
            return Outcome::error(format!(
                "the response is not UTF-8 text (HTTP {})",
                status.as_u16()
            ));
        };
        if status.is_success() {
            Outcome::ok(text)
        } else {
            Outcome::error(format!(
                "HTTP {}: {}",
                status.as_u16(),
                preview(&text, ERROR_PREVIEW_BYTES)
            ))
        }
    }
}

/// A reqwest error without the URL it carries, which may hold arguments.
fn describe(e: reqwest::Error) -> String {
    let e = e.without_url();
    if e.is_timeout() {
        "timed out".into()
    } else if e.is_connect() {
        "could not connect".into()
    } else {
        e.to_string()
    }
}

fn preview(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// The URL a call goes to.
pub fn build_url(
    base: &Url,
    tool: &Tool,
    args: Option<&Map<String, Value>>,
) -> Result<Url, String> {
    let get = |name: &str| args.and_then(|m| m.get(name)).filter(|v| !v.is_null());

    let mut path = String::new();
    let mut rest = tool.path.as_str();
    while let Some(open) = rest.find('{') {
        path.push_str(&rest[..open]);
        let close = open + rest[open..].find('}').expect("checked when loaded");
        let name = &rest[open + 1..close];
        let value = as_text(get(name).ok_or_else(|| format!("argument \"{name}\" is required"))?);
        if value.is_empty() || value == "." || value == ".." {
            return Err(format!("argument \"{name}\" may not be empty, `.` or `..`"));
        }
        path.push_str(&utf8_percent_encode(&value, SEGMENT).to_string());
        rest = &rest[close + 1..];
    }
    path.push_str(rest);

    let joined = format!("{}{}", base.as_str().trim_end_matches('/'), path);
    let mut url = Url::parse(&joined).map_err(|e| format!("the request URL is not valid: {e}"))?;
    let base_path = base.path().trim_end_matches('/');
    if url.origin() != base.origin()
        || !(url.path() == base_path || url.path().starts_with(&format!("{base_path}/")))
    {
        return Err("the arguments would take the request outside the source".into());
    }

    let query: Vec<(&str, String)> = tool
        .arguments
        .iter()
        .filter(|a| a.location == Location::Query)
        .filter_map(|a| get(&a.name).map(|v| (a.name.as_str(), as_text(v))))
        .collect();
    if !query.is_empty() {
        let mut pairs = url.query_pairs_mut();
        for (k, v) in &query {
            pairs.append_pair(k, v);
        }
    }
    Ok(url)
}

/// The JSON body of a call: its body arguments, if it has any.
pub fn body(tool: &Tool, args: Option<&Map<String, Value>>) -> Option<Value> {
    let mut out = Map::new();
    for a in tool
        .arguments
        .iter()
        .filter(|a| a.location == Location::Body)
    {
        if let Some(v) = args.and_then(|m| m.get(&a.name)).filter(|v| !v.is_null()) {
            out.insert(a.name.clone(), v.clone());
        }
    }
    let has_body_args = tool.arguments.iter().any(|a| a.location == Location::Body);
    has_body_args.then_some(Value::Object(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ArgType, Argument, Method};
    use serde_json::json;

    fn arg(name: &str, location: Location, required: bool) -> Argument {
        Argument {
            name: name.into(),
            kind: ArgType::String,
            required,
            description: None,
            location,
        }
    }

    fn tool(path: &str, arguments: Vec<Argument>) -> Tool {
        Tool {
            name: "t".into(),
            description: "d".into(),
            source: "s".into(),
            method: Method::Post,
            path: path.into(),
            arguments,
        }
    }

    fn url(base: &str, t: &Tool, args: Value) -> Result<String, String> {
        build_url(&Url::parse(base).unwrap(), t, args.as_object()).map(|u| u.to_string())
    }

    #[test]
    fn path_arguments_fill_one_segment_each() {
        let t = tool("/items/{id}", vec![arg("id", Location::Path, true)]);
        assert_eq!(
            url("http://h/v1", &t, json!({"id": "a b/c?d"})).unwrap(),
            "http://h/v1/items/a%20b%2Fc%3Fd"
        );
        assert_eq!(
            url("http://h/v1/", &t, json!({"id": "x"})).unwrap(),
            "http://h/v1/items/x"
        );
    }

    #[test]
    fn a_path_argument_cannot_leave_the_base() {
        let t = tool("/{id}", vec![arg("id", Location::Path, true)]);
        for v in ["..", ".", ""] {
            assert!(url("http://h/v1", &t, json!({ "id": v })).is_err(), "{v:?}");
        }
        assert_eq!(
            url("http://h/v1", &t, json!({"id": "../admin"})).unwrap(),
            "http://h/v1/..%2Fadmin"
        );
    }

    #[test]
    fn query_arguments_are_encoded_and_absent_ones_left_out() {
        let t = tool(
            "/search",
            vec![
                arg("q", Location::Query, true),
                arg("page", Location::Query, false),
            ],
        );
        assert_eq!(
            url("http://h", &t, json!({"q": "a&b=c"})).unwrap(),
            "http://h/search?q=a%26b%3Dc"
        );
        assert_eq!(
            url("http://h", &t, json!({"q": "x", "page": 2})).unwrap(),
            "http://h/search?q=x&page=2"
        );
    }

    #[test]
    fn body_arguments_form_a_json_object() {
        let t = tool(
            "/items",
            vec![
                arg("name", Location::Body, true),
                arg("note", Location::Body, false),
            ],
        );
        assert_eq!(
            body(&t, json!({"name": "n"}).as_object()),
            Some(json!({"name": "n"}))
        );
        let none = tool("/items", vec![arg("q", Location::Query, false)]);
        assert_eq!(body(&none, None), None);
    }
}
