//! The `http` source end to end: a real server process, a real backend, and
//! what actually arrives at the backend.

mod support;

use serde_json::json;
use support::*;

fn config(backend: &Backend, extra_source: &str) -> String {
    format!(
        r#"
server {{ listen "127.0.0.1:0" }}
source "api" type="http" {{
    base-url "{base}"
    timeout-ms 500
    max-response-bytes 8192
    header "Authorization" env="API_TOKEN" prefix="Bearer "
    {extra_source}
}}
tool "get_item" source="api" {{
    description "Fetch one item."
    method "GET"
    path "/items/{{id}}"
    argument "id" type="string" in="path" required=#true
    argument "expand" type="boolean" in="query"
}}
tool "create_item" source="api" {{
    description "Create an item."
    method "POST"
    path "/items"
    argument "name" type="string" in="body" required=#true
    argument "count" type="integer" in="body"
}}
tool "status" source="api" {{
    description "Answer with a status."
    method "GET"
    path "/status/{{code}}"
    argument "code" type="integer" in="path" required=#true
}}
tool "big" source="api" {{
    description "A large answer."
    method "GET"
    path "/big"
}}
tool "slow" source="api" {{
    description "A slow answer."
    method "GET"
    path "/slow"
}}
"#,
        base = backend.base_url()
    )
}

fn start(backend: &Backend) -> (tempfile::TempDir, McpServer) {
    let dir = tempfile::tempdir().unwrap();
    let server = McpServer::start(dir.path(), &config(backend, ""), &[("API_TOKEN", "t0ken")]);
    (dir, server)
}

#[tokio::test]
async fn a_call_reaches_the_backend_as_declared() {
    let backend = Backend::start();
    let (_dir, server) = start(&backend);

    let (status, result) = call_tool(
        &server.url(),
        "get_item",
        json!({"id": "a b/../c", "expand": true}),
    )
    .await;
    assert_eq!(status, 200, "{result}");
    assert_eq!(result["isError"], false, "{result}");
    assert_eq!(result["resultType"], "complete");

    let seen = backend.seen();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(seen[0].method, "GET");
    assert_eq!(seen[0].target, "/v1/items/a%20b%2F..%2Fc?expand=true");
    assert_eq!(seen[0].header("authorization"), Some("Bearer t0ken"));
    // What the backend answered is what the model reads.
    let echoed: serde_json::Value = serde_json::from_str(text_of(&result)).unwrap();
    assert_eq!(echoed["target"], "/v1/items/a%20b%2F..%2Fc?expand=true");
}

#[tokio::test]
async fn body_arguments_are_sent_as_json() {
    let backend = Backend::start();
    let (_dir, server) = start(&backend);

    let (_, result) = call_tool(
        &server.url(),
        "create_item",
        json!({"name": "n", "count": 3}),
    )
    .await;
    assert_eq!(result["isError"], false, "{result}");
    let seen = backend.seen();
    assert_eq!(seen[0].method, "POST");
    assert_eq!(seen[0].target, "/v1/items");
    assert_eq!(seen[0].header("content-type"), Some("application/json"));
    let body: serde_json::Value = serde_json::from_str(&seen[0].body).unwrap();
    assert_eq!(body, json!({"name": "n", "count": 3}));
}

#[tokio::test]
async fn a_call_with_bad_arguments_never_reaches_the_backend() {
    let backend = Backend::start();
    let (_dir, server) = start(&backend);

    for args in [
        json!({}),
        json!({"id": 5}),
        json!({"id": "x", "admin": true}),
        json!({"id": ".."}),
    ] {
        let (status, result) = call_tool(&server.url(), "get_item", args.clone()).await;
        assert_eq!(status, 200);
        assert_eq!(result["isError"], true, "{args} -> {result}");
    }
    assert!(backend.seen().is_empty(), "{:?}", backend.seen());
}

#[tokio::test]
async fn backend_failures_are_tool_errors_the_model_can_read() {
    let backend = Backend::start();
    let (_dir, server) = start(&backend);

    let (_, result) = call_tool(&server.url(), "status", json!({"code": 503})).await;
    assert_eq!(result["isError"], true);
    assert_eq!(text_of(&result), "HTTP 503: status 503");

    let (_, result) = call_tool(&server.url(), "big", json!({})).await;
    assert_eq!(result["isError"], true);
    assert!(
        text_of(&result).contains("larger than 8192 bytes"),
        "{result}"
    );

    let (_, result) = call_tool(&server.url(), "slow", json!({})).await;
    assert_eq!(result["isError"], true);
    assert!(text_of(&result).contains("within 500 ms"), "{result}");
}

#[tokio::test]
async fn an_earlier_client_initializes_lists_and_calls() {
    let backend = Backend::start();
    let (_dir, server) = start(&backend);
    let v = |v: &str| vec![("mcp-protocol-version".to_string(), v.to_string())];

    let (status, doc) = post(
        &server.url(),
        &json!({"jsonrpc":"2.0","id":0,"method":"initialize",
            "params":{"protocolVersion":"2025-11-25","capabilities":{},
                      "clientInfo":{"name":"t","version":"1"}}}),
        &[],
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(doc.unwrap()["result"]["protocolVersion"], "2025-11-25");

    let (status, _) = post(
        &server.url(),
        &json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        &v("2025-11-25"),
    )
    .await;
    assert_eq!(status, 202);

    let (_, doc) = post(
        &server.url(),
        &json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
        &v("2025-11-25"),
    )
    .await;
    let names: Vec<String> = doc.unwrap()["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names, ["big", "create_item", "get_item", "slow", "status"]);

    let (_, doc) = post(
        &server.url(),
        &json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
            "params":{"name":"get_item","arguments":{"id":"7"}}}),
        &v("2025-11-25"),
    )
    .await;
    let result = &doc.unwrap()["result"];
    assert_eq!(result["isError"], false, "{result}");
    assert_eq!(backend.seen()[0].target, "/v1/items/7");
}

#[tokio::test]
async fn only_json_posts_are_served() {
    let backend = Backend::start();
    let (_dir, server) = start(&backend);
    let client = reqwest::Client::new();

    let r = client.get(server.url()).send().await.unwrap();
    assert_eq!(r.status(), 405);
    let r = client
        .post(server.url())
        .header("content-type", "text/plain")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 415);
    let r = client
        .post(server.url())
        .header("content-type", "application/json")
        .header("origin", "http://evil.example")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    let r = client
        .get(format!("http://{}/healthz", server.addr))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
}

#[test]
fn check_refuses_a_credential_written_in_the_config() {
    let backend = Backend::start();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bad.kdl");
    std::fs::write(
        &path,
        config(&backend, "").replace(
            r#"header "Authorization" env="API_TOKEN" prefix="Bearer ""#,
            r#"header "Authorization" value="Bearer t0ken""#,
        ),
    )
    .unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_zentinel-mcp-server"))
        .arg("--config")
        .arg(&path)
        .arg("check")
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("credential"), "{stderr}");
    assert!(!stderr.contains("t0ken"), "{stderr}");
}
