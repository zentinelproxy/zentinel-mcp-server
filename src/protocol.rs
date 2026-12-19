//! MCP over Streamable HTTP, statelessly.
//!
//! Two protocol generations are served:
//!
//! - **2026-07-28**, which has no handshake and no session. Every request
//!   carries its revision in `_meta` and in the `MCP-Protocol-Version` header,
//!   and mirrors `method` and the tool name in `Mcp-Method` and `Mcp-Name`.
//!   The server refuses a request whose headers and body disagree (`-32020`,
//!   400): that agreement is what lets Zentinel enforce policy from the body
//!   while other intermediaries route on the headers.
//! - **2025-03-26 to 2025-11-25**, which open with `initialize`. This server
//!   never issues an `Mcp-Session-Id`, which those revisions allow, so a
//!   client simply carries on without one.
//!
//! Every reply is one `application/json` document. Nothing is streamed: each
//! tool call is one request with one result.

use std::collections::BTreeMap;

use serde_json::{json, Map, Value};

use crate::config::{Config, Tool};
use crate::sources::Sources;
use crate::tools;

/// The revision without a handshake.
pub const MODERN: &str = "2026-07-28";

/// Earlier revisions, oldest first.
pub const EARLIER: &[&str] = &["2025-03-26", "2025-06-18", "2025-11-25"];

/// The revision a request without an `MCP-Protocol-Version` header is taken to
/// be on (2025-06-18: "the server SHOULD assume protocol version 2025-03-26").
const ASSUMED: &str = "2025-03-26";

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const HEADER_MISMATCH: i64 = -32020;
const UNSUPPORTED_PROTOCOL_VERSION: i64 = -32022;

const META_PROTOCOL_VERSION: &str = "io.modelcontextprotocol/protocolVersion";

/// Revisions served, newest first.
pub fn supported_versions() -> Vec<&'static str> {
    let mut v = vec![MODERN];
    v.extend(EARLIER.iter().rev().copied());
    v
}

/// The parts of an HTTP request the protocol looks at.
#[derive(Debug, Default, Clone, Copy)]
pub struct Request<'a> {
    pub protocol_version: Option<&'a str>,
    pub mcp_method: Option<&'a str>,
    pub mcp_name: Option<&'a str>,
    pub body: &'a [u8],
}

/// What to answer: a status and, unless it is 202, a JSON-RPC document.
#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    pub status: u16,
    pub body: Option<Value>,
}

impl Reply {
    fn accepted() -> Self {
        Self {
            status: 202,
            body: None,
        }
    }

    fn json(status: u16, body: Value) -> Self {
        Self {
            status,
            body: Some(body),
        }
    }
}

fn error(id: &Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message.into() },
    })
}

fn error_with_data(id: &Value, code: i64, message: &str, data: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message, "data": data },
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Era {
    Modern,
    Legacy,
}

/// The MCP server: its tools and the sources that run them.
pub struct Server {
    name: String,
    tools: BTreeMap<String, Tool>,
    sources: Sources,
}

impl Server {
    pub fn new(config: &Config) -> anyhow::Result<Self> {
        Ok(Self {
            name: config.server.name.clone(),
            tools: config
                .tools
                .iter()
                .map(|t| (t.name.clone(), t.clone()))
                .collect(),
            sources: Sources::new(config)?,
        })
    }

    /// Have the databases behind the tools check their queries.
    pub async fn verify(&self) -> anyhow::Result<()> {
        self.sources.verify(self.tools.values()).await
    }

    fn server_info(&self) -> Value {
        json!({ "name": self.name, "version": env!("CARGO_PKG_VERSION") })
    }

    /// Answer one POST to the MCP endpoint.
    pub async fn handle(&self, req: Request<'_>) -> Reply {
        let null = Value::Null;
        let doc: Value = match serde_json::from_slice(req.body) {
            Ok(v) => v,
            Err(e) => return Reply::json(400, error(&null, PARSE_ERROR, format!("not JSON: {e}"))),
        };
        let Some(msg) = doc.as_object() else {
            let why = if doc.is_array() {
                "batches are not supported"
            } else {
                "a request must be a JSON object"
            };
            return Reply::json(400, error(&null, INVALID_REQUEST, why));
        };
        let id = msg.get("id");
        if msg.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return Reply::json(
                400,
                error(
                    id.unwrap_or(&null),
                    INVALID_REQUEST,
                    "`jsonrpc` must be \"2.0\"",
                ),
            );
        }
        let method = msg.get("method").and_then(Value::as_str);
        let (Some(id), Some(method)) = (id, method) else {
            // A notification, or a response to a request this server never
            // sends. Neither needs an answer.
            if method.is_some() || msg.contains_key("result") || msg.contains_key("error") {
                return Reply::accepted();
            }
            return Reply::json(400, error(&null, INVALID_REQUEST, "no `method`"));
        };
        if !(id.is_string() || id.is_i64() || id.is_u64()) {
            return Reply::json(
                400,
                error(
                    &null,
                    INVALID_REQUEST,
                    "`id` must be a string or an integer",
                ),
            );
        }
        let params = match msg.get("params") {
            None | Some(Value::Null) => None,
            Some(Value::Object(p)) => Some(p),
            Some(_) => {
                return Reply::json(200, error(id, INVALID_PARAMS, "`params` must be an object"))
            }
        };

        let era = match era(&req, method) {
            Ok(e) => e,
            Err(reply) => return reply.with_id(id),
        };
        if era == Era::Modern {
            if let Err(reply) = check_mirrored(&req, method, params) {
                return reply.with_id(id);
            }
        }

        match method {
            "initialize" => {
                let requested = params
                    .and_then(|p| p.get("protocolVersion"))
                    .and_then(Value::as_str);
                Reply::json(200, self.initialize(id, requested))
            }
            "server/discover" => Reply::json(200, self.discover(id)),
            "ping" => Reply::json(200, result(id, era, Map::new())),
            "tools/list" => {
                if params.and_then(|p| p.get("cursor")).is_some() {
                    return Reply::json(
                        200,
                        error(
                            id,
                            INVALID_PARAMS,
                            "invalid cursor: the list is not paginated",
                        ),
                    );
                }
                let mut r = Map::new();
                r.insert(
                    "tools".into(),
                    Value::Array(self.tools.values().map(tools::listing_entry).collect()),
                );
                if era == Era::Modern {
                    r.insert("ttlMs".into(), Value::from(0));
                    r.insert("cacheScope".into(), Value::from("private"));
                }
                Reply::json(200, result(id, era, r))
            }
            "tools/call" => Reply::json(200, self.call(id, era, params).await),
            _ if era == Era::Modern => Reply::json(
                404,
                error(
                    id,
                    METHOD_NOT_FOUND,
                    format!("method \"{method}\" is not served"),
                ),
            ),
            _ => Reply::json(
                200,
                error(
                    id,
                    METHOD_NOT_FOUND,
                    format!("method \"{method}\" is not served"),
                ),
            ),
        }
    }

    fn initialize(&self, id: &Value, requested: Option<&str>) -> Value {
        // "If the server supports the requested protocol version, it MUST
        // respond with the same version. Otherwise, the server MUST respond
        // with another protocol version it supports." A client that opens
        // with `initialize` is on an earlier revision, so the newest of those.
        let version = requested
            .filter(|r| supported_versions().contains(r))
            .unwrap_or(EARLIER[EARLIER.len() - 1]);
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": version,
                "capabilities": { "tools": {} },
                "serverInfo": self.server_info(),
            },
        })
    }

    fn discover(&self, id: &Value) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "resultType": "complete",
                "supportedVersions": supported_versions(),
                "capabilities": { "tools": {} },
                "_meta": { "io.modelcontextprotocol/serverInfo": self.server_info() },
                "ttlMs": 0,
                "cacheScope": "private",
            },
        })
    }

    async fn call(&self, id: &Value, era: Era, params: Option<&Map<String, Value>>) -> Value {
        let Some(name) = params.and_then(|p| p.get("name")).and_then(Value::as_str) else {
            return error(id, INVALID_PARAMS, "`params.name` is required");
        };
        let Some(tool) = self.tools.get(name) else {
            return error(id, INVALID_PARAMS, format!("unknown tool \"{name}\""));
        };
        // Arguments that do not match the declaration are a tool error, not a
        // protocol error, so the model sees why and can correct the call.
        let outcome = match tools::check_arguments(tool, params.and_then(|p| p.get("arguments"))) {
            Ok(args) => self.sources.call(tool, args).await,
            Err(why) => crate::sources::Outcome::error(why),
        };
        let mut r = Map::new();
        r.insert(
            "content".into(),
            json!([{ "type": "text", "text": outcome.text }]),
        );
        r.insert("isError".into(), Value::Bool(outcome.is_error));
        result(id, era, r)
    }
}

/// A result, with the `resultType` 2026-07-28 requires on every result.
fn result(id: &Value, era: Era, mut r: Map<String, Value>) -> Value {
    if era == Era::Modern {
        r.insert("resultType".into(), Value::from("complete"));
    }
    json!({ "jsonrpc": "2.0", "id": id, "result": r })
}

/// A refusal decided before the request's id was looked at.
struct Early {
    status: u16,
    code: i64,
    message: String,
    data: Option<Value>,
}

impl Early {
    fn with_id(self, id: &Value) -> Reply {
        let body = match self.data {
            Some(d) => error_with_data(id, self.code, &self.message, d),
            None => error(id, self.code, self.message),
        };
        Reply::json(self.status, body)
    }
}

/// Which generation a request is on.
fn era(req: &Request, method: &str) -> Result<Era, Early> {
    let version = match req.protocol_version {
        Some(v) => v,
        // `initialize` precedes any header, and earlier revisions without
        // the header are taken to be 2025-03-26.
        None if method == "initialize" => return Ok(Era::Legacy),
        None => ASSUMED,
    };
    if version == MODERN {
        Ok(Era::Modern)
    } else if EARLIER.contains(&version) {
        Ok(Era::Legacy)
    } else {
        Err(Early {
            status: 400,
            code: UNSUPPORTED_PROTOCOL_VERSION,
            message: format!("protocol version \"{version}\" is not supported"),
            data: Some(json!({ "supported": supported_versions() })),
        })
    }
}

/// On 2026-07-28, the headers must say what the body says.
fn check_mirrored(
    req: &Request,
    method: &str,
    params: Option<&Map<String, Value>>,
) -> Result<(), Early> {
    let mismatch = |message: String| Early {
        status: 400,
        code: HEADER_MISMATCH,
        message,
        data: None,
    };
    let meta_version = params
        .and_then(|p| p.get("_meta"))
        .and_then(|m| m.get(META_PROTOCOL_VERSION))
        .and_then(Value::as_str);
    if meta_version != req.protocol_version {
        return Err(mismatch(format!(
            "`_meta` protocol version {meta_version:?} does not match the MCP-Protocol-Version header"
        )));
    }
    if req.mcp_method != Some(method) {
        return Err(mismatch(format!(
            "the Mcp-Method header {:?} does not match the method \"{method}\"",
            req.mcp_method
        )));
    }
    if method == "tools/call" {
        let name = params.and_then(|p| p.get("name")).and_then(Value::as_str);
        if name.is_some() && req.mcp_name != name {
            return Err(mismatch(format!(
                "the Mcp-Name header {:?} does not match the tool {name:?}",
                req.mcp_name
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn server() -> Server {
        let config = Config::parse(
            r#"
server { listen "127.0.0.1:0"; name "test" }
source "api" type="http" { base-url "http://127.0.0.1:9" }
tool "echo" source="api" {
    description "Echo."
    method "GET"
    path "/echo"
    argument "q" type="string" in="query" required=#true
}
"#,
            Path::new("."),
        )
        .unwrap();
        Server::new(&config).unwrap()
    }

    fn modern(method: &str, name: Option<&str>, params: Value) -> (Value, Vec<Option<String>>) {
        let mut params = params;
        params["_meta"] = json!({ META_PROTOCOL_VERSION: MODERN });
        let body = json!({ "jsonrpc": "2.0", "id": 7, "method": method, "params": params });
        (
            body,
            vec![
                Some(MODERN.into()),
                Some(method.into()),
                name.map(String::from),
            ],
        )
    }

    async fn send(s: &Server, body: &Value, headers: &[Option<String>]) -> Reply {
        let bytes = serde_json::to_vec(body).unwrap();
        s.handle(Request {
            protocol_version: headers.first().and_then(|h| h.as_deref()),
            mcp_method: headers.get(1).and_then(|h| h.as_deref()),
            mcp_name: headers.get(2).and_then(|h| h.as_deref()),
            body: &bytes,
        })
        .await
    }

    #[tokio::test]
    async fn a_modern_listing_has_the_required_fields() {
        let s = server();
        let (b, h) = modern("tools/list", None, json!({}));
        let r = send(&s, &b, &h).await;
        assert_eq!(r.status, 200);
        let res = &r.body.unwrap()["result"];
        assert_eq!(res["resultType"], "complete");
        assert_eq!(res["ttlMs"], 0);
        assert_eq!(res["tools"][0]["name"], "echo");
        assert_eq!(res["tools"][0]["inputSchema"]["required"], json!(["q"]));
    }

    #[tokio::test]
    async fn headers_that_disagree_with_the_body_are_refused() {
        let s = server();
        let (b, mut h) = modern("tools/call", Some("echo"), json!({"name": "echo"}));
        h[2] = Some("other".into());
        let r = send(&s, &b, &h).await;
        assert_eq!(r.status, 400);
        assert_eq!(r.body.unwrap()["error"]["code"], HEADER_MISMATCH);

        let (b, mut h) = modern("tools/list", None, json!({}));
        h[1] = Some("tools/call".into());
        assert_eq!(send(&s, &b, &h).await.status, 400);

        let (mut b, h) = modern("tools/list", None, json!({}));
        b["params"]["_meta"] = json!({});
        assert_eq!(send(&s, &b, &h).await.status, 400);
    }

    #[tokio::test]
    async fn an_unknown_revision_is_refused_with_the_supported_ones() {
        let s = server();
        let (b, mut h) = modern("tools/list", None, json!({}));
        h[0] = Some("2099-01-01".into());
        let r = send(&s, &b, &h).await;
        assert_eq!(r.status, 400);
        let e = &r.body.unwrap()["error"];
        assert_eq!(e["code"], UNSUPPORTED_PROTOCOL_VERSION);
        assert_eq!(e["data"]["supported"][0], MODERN);
    }

    #[tokio::test]
    async fn discover_and_unknown_methods_follow_the_modern_rules() {
        let s = server();
        let (b, h) = modern("server/discover", None, json!({}));
        let r = send(&s, &b, &h).await;
        assert_eq!(r.status, 200);
        assert_eq!(r.body.unwrap()["result"]["supportedVersions"][0], MODERN);

        let (b, h) = modern("resources/list", None, json!({}));
        let r = send(&s, &b, &h).await;
        assert_eq!(r.status, 404);
        assert_eq!(r.body.unwrap()["error"]["code"], METHOD_NOT_FOUND);
    }

    #[tokio::test]
    async fn an_earlier_client_initializes_without_a_session() {
        let s = server();
        let b = json!({"jsonrpc":"2.0","id":"i","method":"initialize",
            "params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"c","version":"1"}}});
        let r = send(&s, &b, &[]).await;
        let res = &r.body.unwrap()["result"];
        assert_eq!(res["protocolVersion"], "2025-06-18");
        assert_eq!(res["serverInfo"]["name"], "test");
        assert!(res.get("resultType").is_none());

        let b = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
        assert_eq!(send(&s, &b, &[Some("2025-06-18".into())]).await.status, 202);

        let b = json!({"jsonrpc":"2.0","id":2,"method":"tools/list"});
        let r = send(&s, &b, &[Some("2025-06-18".into())]).await;
        assert_eq!(r.body.unwrap()["result"]["tools"][0]["name"], "echo");

        let b = json!({"jsonrpc":"2.0","id":3,"method":"resources/list"});
        let r = send(&s, &b, &[Some("2025-06-18".into())]).await;
        assert_eq!(r.status, 200);
        assert_eq!(r.body.unwrap()["error"]["code"], METHOD_NOT_FOUND);
    }

    #[tokio::test]
    async fn a_client_on_an_unknown_revision_is_offered_the_newest_earlier_one() {
        let s = server();
        let b = json!({"jsonrpc":"2.0","id":1,"method":"initialize",
            "params":{"protocolVersion":"2024-11-05","capabilities":{}}});
        let r = send(&s, &b, &[]).await;
        assert_eq!(r.body.unwrap()["result"]["protocolVersion"], "2025-11-25");
    }

    #[tokio::test]
    async fn bad_arguments_are_a_tool_error_and_unknown_tools_a_protocol_error() {
        let s = server();
        let (b, h) = modern(
            "tools/call",
            Some("echo"),
            json!({"name": "echo", "arguments": {}}),
        );
        let res = send(&s, &b, &h).await.body.unwrap()["result"].clone();
        assert_eq!(res["isError"], true);
        assert!(res["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("required"));

        let (b, h) = modern("tools/call", Some("nope"), json!({"name": "nope"}));
        let r = send(&s, &b, &h).await.body.unwrap();
        assert_eq!(r["error"]["code"], INVALID_PARAMS);
    }

    #[tokio::test]
    async fn malformed_requests_are_refused() {
        let s = server();
        for (body, code) in [
            (&b"{"[..], PARSE_ERROR),
            (&b"[]"[..], INVALID_REQUEST),
            (
                &br#"{"jsonrpc":"1.0","id":1,"method":"ping"}"#[..],
                INVALID_REQUEST,
            ),
            (
                &br#"{"jsonrpc":"2.0","id":1.5,"method":"ping"}"#[..],
                INVALID_REQUEST,
            ),
        ] {
            let r = s
                .handle(Request {
                    body,
                    ..Default::default()
                })
                .await;
            assert_eq!(r.status, 400, "{}", String::from_utf8_lossy(body));
            assert_eq!(r.body.unwrap()["error"]["code"], code);
        }
    }
}
