//! The deployment this server is built for: behind a Zentinel MCP route,
//! where Zentinel's policy, listing filter and header checks apply to it as
//! to any MCP upstream.
//!
//! Needs `ZENTINEL_BIN` (see `support::zentinel_bin`).

mod support;

use serde_json::{json, Value};
use support::*;

const SERVER: &str = r#"
server { listen "127.0.0.1:0" }
source "api" type="http" { base-url "BASE" }
tool "get_item" source="api" {
    description "Fetch one item."
    method "GET"
    path "/items/{id}"
    argument "id" type="string" in="path" required=#true
}
tool "delete_item" source="api" {
    description "Delete one item."
    method "DELETE"
    path "/items/{id}"
    argument "id" type="string" in="path" required=#true
}
"#;

fn zentinel_config(port: u16, upstream: std::net::SocketAddr) -> String {
    format!(
        r#"
system {{ worker-threads 2 }}
listeners {{
    listener "http" {{
        address "127.0.0.1:{port}"
        protocol "http"
    }}
}}
upstreams {{
    upstream "tools" {{ target "{upstream}" }}
}}
routes {{
    route "mcp" {{
        matches {{ path "/mcp" }}
        upstream "tools"
        mcp {{
            tools {{ allow "get_item" }}
        }}
    }}
}}
observability {{
    metrics {{ enabled #false }}
}}
"#
    )
}

fn tool_names(doc: &Value) -> Vec<String> {
    doc["result"]["tools"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|t| t["name"].as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread")]
async fn zentinel_policy_applies_to_the_served_tools() {
    let Some(bin) = zentinel_bin() else { return };
    let backend = Backend::start();
    let dir = tempfile::tempdir().unwrap();
    let server = McpServer::start(
        dir.path(),
        &SERVER.replace("BASE", &backend.base_url()),
        &[],
    );
    let (zentinel, port) = start_zentinel(&bin, dir.path(), |p| zentinel_config(p, server.addr));
    let url = format!("http://127.0.0.1:{port}/mcp");
    let log = || {
        format!(
            "zentinel:\n{}\nserver:\n{}",
            zentinel.log(),
            server.process.log()
        )
    };

    // The server offers both tools; the route lists only what it allows.
    let (body, headers) = modern_request(1, "tools/list", json!({}));
    let (_, direct) = post(&server.url(), &body, &headers).await;
    assert_eq!(tool_names(&direct.unwrap()), ["delete_item", "get_item"]);
    let (status, proxied) = post(&url, &body, &headers).await;
    assert_eq!(status, 200, "{}", log());
    assert_eq!(tool_names(&proxied.unwrap()), ["get_item"], "{}", log());

    // An allowed call goes through to the backend.
    let (status, result) = call_tool(&url, "get_item", json!({"id": "1"})).await;
    assert_eq!(status, 200, "{result}\n{}", log());
    assert_eq!(result["isError"], false, "{result}");
    assert_eq!(backend.seen().len(), 1);

    // A forbidden call is refused by Zentinel and never reaches the backend.
    let (status, _) = call_tool(&url, "delete_item", json!({"id": "1"})).await;
    assert_ne!(status, 200, "{}", log());
    let seen = backend.seen();
    assert_eq!(
        seen.len(),
        1,
        "a forbidden call reached the backend: {seen:?}"
    );
    assert_eq!(seen[0].method, "GET");

    // A body that names a forbidden tool behind a header naming an allowed
    // one is refused too: Zentinel decides from the body, and the server
    // would refuse the disagreement as well.
    let (body, mut headers) = modern_request(
        2,
        "tools/call",
        json!({"name": "delete_item", "arguments": {"id": "1"}}),
    );
    for h in headers.iter_mut().filter(|(k, _)| k == "mcp-name") {
        h.1 = "get_item".into();
    }
    let (status, _) = post(&url, &body, &headers).await;
    assert_ne!(status, 200);
    assert_eq!(backend.seen().len(), 1, "{:?}", backend.seen());
}
