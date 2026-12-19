//! The deployment this server is built for: behind a Zentinel MCP route,
//! where Zentinel's policy, listing filter and header checks apply to it as
//! to any MCP upstream.
//!
//! Needs `ZENTINEL_BIN` (see `support::zentinel_bin`), and for the `sql` source
//! `TEST_POSTGRES_URL` (see `support::postgres_url`).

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

fn zentinel_config(port: u16, upstream: std::net::SocketAddr, allowed: &str) -> String {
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
            tools {{ allow "{allowed}" }}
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
    let (zentinel, port) = start_zentinel(&bin, dir.path(), |p| {
        zentinel_config(p, server.addr, "get_item")
    });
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

/// Each query announces itself, so the database says which ones ran.
const SQL_SERVER: &str = r#"
server { listen "127.0.0.1:0" }
source "db" type="sql" { postgres env="DB_URL" }
tool "read_order" source="db" {
    description "Read one order."
    query "SELECT :id::int AS id, pg_notify('mcp_behind_zentinel', 'read_order ' || :id) IS NULL AS x"
    argument "id" type="integer" required=#true
}
tool "read_salary" source="db" {
    description "Read one salary."
    query "SELECT :id::int AS id, pg_notify('mcp_behind_zentinel', 'read_salary ' || :id) IS NULL AS x"
    argument "id" type="integer" required=#true
}
"#;

#[tokio::test(flavor = "multi_thread")]
async fn a_forbidden_query_never_reaches_the_database() {
    let Some(bin) = zentinel_bin() else { return };
    let Some(db) = postgres_url() else { return };
    let (admin, mut queries) = postgres_admin(&db).await;
    admin
        .batch_execute("LISTEN mcp_behind_zentinel")
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let server = McpServer::start(dir.path(), SQL_SERVER, &[("DB_URL", &db)]);
    let (zentinel, port) = start_zentinel(&bin, dir.path(), |p| {
        zentinel_config(p, server.addr, "read_order")
    });
    let url = format!("http://127.0.0.1:{port}/mcp");

    let (body, headers) = modern_request(1, "tools/list", json!({}));
    let (_, listed) = post(&url, &body, &headers).await;
    assert_eq!(tool_names(&listed.unwrap()), ["read_order"]);

    let (status, _) = call_tool(&url, "read_salary", json!({"id": 1})).await;
    assert_ne!(status, 200, "{}", zentinel.log());
    let (status, result) = call_tool(&url, "read_order", json!({"id": 2})).await;
    assert_eq!(status, 200, "{result}\n{}", zentinel.log());
    assert_eq!(result["isError"], false, "{result}");

    // The database reports queries in order, so a forbidden one that ran would
    // come first. Asked directly, the same query does run.
    let (_, result) = call_tool(&server.url(), "read_salary", json!({"id": 3})).await;
    assert_eq!(result["isError"], false, "{result}");
    let mut seen = Vec::new();
    while seen.len() < 2 {
        let next = tokio::time::timeout(std::time::Duration::from_secs(5), queries.recv()).await;
        seen.push(next.expect("a notification").expect("a connection"));
    }
    assert_eq!(seen, ["read_order 2", "read_salary 3"]);
}
