//! The `sql` source on PostgreSQL, end to end: a real server process, a real
//! database, and what the database itself says happened.
//!
//! Needs `TEST_POSTGRES_URL` (see `support::postgres_url`).

mod support;

use std::time::{Duration, Instant};

use serde_json::{json, Value};
use support::*;
use tokio_postgres::Client;

const CONFIG: &str = r#"
server { listen "127.0.0.1:0" }
source "shop" type="sql" {
    postgres env="SHOP_URL"
    timeout-ms 1000
    max-rows 3
    max-response-bytes 1000
    max-concurrent 2
}
tool "orders" source="shop" {
    description "Orders, all or those placed since a day."
    query "SELECT * FROM SCHEMA.orders WHERE (:since::date IS NULL OR placed >= :since) ORDER BY n -- oldest first"
    argument "since" type="string"
}
tool "order" source="shop" {
    description "One order."
    query "SELECT n FROM SCHEMA.orders WHERE id = :id;"
    argument "id" type="string" required=#true
}
tool "by_number" source="shop" {
    description "Orders by number and state."
    query "SELECT n FROM SCHEMA.orders WHERE n = :n AND paid = :paid AND total >= :total"
    argument "n" type="integer" required=#true
    argument "paid" type="boolean" required=#true
    argument "total" type="number" required=#true
}
tool "count" source="shop" {
    description "Numbers from 1."
    query "SELECT i, repeat('x', :width) AS x FROM generate_series(1, :n) AS i ORDER BY i"
    argument "n" type="integer" required=#true
    argument "width" type="integer" required=#true
}
tool "write" source="shop" {
    description "Calls a function that writes."
    query "SELECT SCHEMA.pay_all() AS paid"
}
tool "sleep" source="shop" {
    description "Waits."
    query "SELECT pg_sleep(:s) IS NULL AS done"
    argument "s" type="number" required=#true
}
"#;

struct Fixture {
    url: String,
    schema: String,
    admin: Client,
    dir: tempfile::TempDir,
}

impl Fixture {
    /// A schema of the test's own, and a connection URL that names the test.
    async fn new(schema: &str) -> Option<Self> {
        let url = postgres_url()?;
        let (admin, _) = postgres_admin(&url).await;
        admin
            .batch_execute(
                &"DROP SCHEMA IF EXISTS {s} CASCADE;
                  CREATE SCHEMA {s};
                  CREATE TABLE {s}.orders
                      (n bigint, id uuid, placed date, total numeric, paid bool, tags jsonb, raw bytea);
                  INSERT INTO {s}.orders VALUES
                      (9007199254740993, '6f1c1c1e-0000-4000-8000-000000000001', '2026-01-31',
                       0.10, false, '{\"a\": [1]}', '\\x00ff'),
                      (9007199254740994, '6f1c1c1e-0000-4000-8000-000000000002', '2026-02-01',
                       12345678901234567890.5, true, NULL, NULL);
                  CREATE FUNCTION {s}.pay_all() RETURNS int LANGUAGE sql AS
                      'UPDATE {s}.orders SET paid = true; SELECT 1';"
                    .replace("{s}", schema),
            )
            .await
            .unwrap();
        let separator = if url.contains('?') { '&' } else { '?' };
        Some(Self {
            url: format!("{url}{separator}application_name={schema}"),
            schema: schema.into(),
            admin,
            dir: tempfile::tempdir().unwrap(),
        })
    }

    fn config(&self) -> String {
        CONFIG.replace("SCHEMA", &self.schema)
    }

    fn start(&self) -> McpServer {
        McpServer::start(self.dir.path(), &self.config(), &[("SHOP_URL", &self.url)])
    }

    /// Connections the server has open, or those running a query.
    async fn connections(&self, active: bool) -> i64 {
        self.admin
            .query_one(
                "SELECT count(*) FROM pg_stat_activity
                 WHERE application_name = $1 AND (NOT $2 OR state = 'active')",
                &[&self.schema, &active],
            )
            .await
            .unwrap()
            .get(0)
    }
}

fn parsed(result: &Value) -> Value {
    assert_eq!(result["isError"], false, "{result}");
    serde_json::from_str(text_of(result)).unwrap_or_else(|e| panic!("{e}: {result}"))
}

fn error(result: &Value) -> &str {
    assert_eq!(result["isError"], true, "{result}");
    text_of(result)
}

#[tokio::test]
async fn rows_keep_their_values_whatever_their_type() {
    let Some(f) = Fixture::new("mcp_rows").await else {
        return;
    };
    let server = f.start();
    let (_, result) = call_tool(&server.url(), "orders", json!({"since": "2026-02-01"})).await;
    assert_eq!(
        text_of(&result),
        r#"{"rows":[{"n":9007199254740994,"id":"6f1c1c1e-0000-4000-8000-000000000002","placed":"2026-02-01","total":12345678901234567890.5,"paid":true,"tags":null,"raw":null}],"truncated":false}"#
    );
    // An argument left out is NULL, which this query takes to mean all.
    let (_, result) = call_tool(&server.url(), "orders", json!({})).await;
    let rows = parsed(&result)["rows"].clone();
    assert_eq!(rows.as_array().unwrap().len(), 2);
    assert_eq!(rows[0]["tags"], json!({"a": [1]}));
    assert_eq!(rows[0]["raw"], "\\x00ff");
}

#[tokio::test]
async fn arguments_take_the_type_of_their_parameter_and_are_never_read_as_sql() {
    let Some(f) = Fixture::new("mcp_arguments").await else {
        return;
    };
    let server = f.start();
    let id = "6f1c1c1e-0000-4000-8000-000000000001";
    let (_, result) = call_tool(&server.url(), "order", json!({ "id": id })).await;
    assert_eq!(
        parsed(&result)["rows"],
        json!([{"n": 9007199254740993_i64}])
    );

    let (_, result) = call_tool(
        &server.url(),
        "by_number",
        json!({"n": 9007199254740994_i64, "paid": true, "total": 1.5}),
    )
    .await;
    assert_eq!(
        parsed(&result)["rows"],
        json!([{"n": 9007199254740994_i64}])
    );

    let drop = format!("{id}'; DROP TABLE mcp_arguments.orders; --");
    let (_, result) = call_tool(&server.url(), "order", json!({ "id": drop })).await;
    assert!(error(&result).contains("uuid"), "{result}");
    let (_, result) = call_tool(&server.url(), "order", json!({ "id": id })).await;
    assert_eq!(parsed(&result)["rows"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn a_query_that_writes_is_refused_by_the_database() {
    let Some(f) = Fixture::new("mcp_write").await else {
        return;
    };
    let server = f.start();
    let (_, result) = call_tool(&server.url(), "write", json!({})).await;
    assert!(error(&result).contains("read-only transaction"), "{result}");
    let unpaid: i64 = f
        .admin
        .query_one("SELECT count(*) FROM mcp_write.orders WHERE NOT paid", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(unpaid, 1);
    // The failed transaction does not spoil its connection.
    let (_, result) = call_tool(&server.url(), "orders", json!({})).await;
    parsed(&result);
    assert_eq!(f.connections(false).await, 1);
}

#[tokio::test]
async fn a_result_is_cut_at_max_rows_and_refused_over_max_response_bytes() {
    let Some(f) = Fixture::new("mcp_limits").await else {
        return;
    };
    let server = f.start();
    let count = |n: i64, width: i64| {
        let url = server.url();
        async move {
            call_tool(&url, "count", json!({"n": n, "width": width}))
                .await
                .1
        }
    };
    let result = parsed(&count(3, 0).await);
    assert_eq!(result["truncated"], false);
    assert_eq!(result["rows"].as_array().unwrap().len(), 3);

    let result = parsed(&count(100_000, 0).await);
    assert_eq!(result["truncated"], true);
    assert_eq!(result["rows"][2]["i"], 3);

    for (n, width) in [(1, 2000), (3, 400), (1, 5_000_000)] {
        let result = count(n, width).await;
        assert!(
            error(&result).contains("larger than 1000 bytes"),
            "{result}"
        );
    }
}

#[tokio::test]
async fn a_query_that_runs_too_long_is_stopped_at_the_database() {
    let Some(f) = Fixture::new("mcp_timeout").await else {
        return;
    };
    let server = f.start();
    let (_, result) = call_tool(&server.url(), "sleep", json!({"s": 30})).await;
    assert!(error(&result).contains("within 1000 ms"), "{result}");
    let started = Instant::now();
    while f.connections(true).await > 0 {
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the query is still running"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn no_more_connections_are_opened_than_calls_are_allowed() {
    let Some(f) = Fixture::new("mcp_concurrent").await else {
        return;
    };
    let server = f.start();
    let calls: Vec<_> = (0..6)
        .map(|_| {
            let url = server.url();
            tokio::spawn(async move { call_tool(&url, "sleep", json!({"s": 0.2})).await.1 })
        })
        .collect();
    let mut most = 0;
    while !calls.iter().all(|c| c.is_finished()) {
        most = most.max(f.connections(false).await);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    for call in calls {
        parsed(&call.await.unwrap());
    }
    assert_eq!(most, 2);
}

#[tokio::test]
async fn a_connection_the_server_closed_is_replaced() {
    let Some(f) = Fixture::new("mcp_closed").await else {
        return;
    };
    let server = f.start();
    let (_, result) = call_tool(&server.url(), "orders", json!({})).await;
    parsed(&result);
    let ended = f
        .admin
        .execute(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE application_name = $1",
            &[&f.schema],
        )
        .await
        .unwrap();
    assert_eq!(ended, 1);
    let (_, result) = call_tool(&server.url(), "orders", json!({})).await;
    parsed(&result);
}

#[tokio::test]
async fn check_has_the_database_check_the_queries() {
    let Some(f) = Fixture::new("mcp_check").await else {
        return;
    };
    let env = [("SHOP_URL", f.url.as_str())];
    let (ok, text) = check(f.dir.path(), &f.config(), &env);
    assert!(ok && !text.contains("WARN"), "{text}");

    let query = "SELECT n FROM mcp_check.orders WHERE id = :id;";
    for (to, expected) in [
        (
            "SELECT nn FROM mcp_check.orders WHERE id = :id",
            "\"nn\" does not exist",
        ),
        (
            "SELECT n FROM mcp_check.orders WHERE :id IS NULL",
            "`:name::date`",
        ),
        (
            "SELECT n, paid AS n FROM mcp_check.orders WHERE id = :id",
            "two columns",
        ),
        (
            "WITH d AS (DELETE FROM mcp_check.orders WHERE id = :id RETURNING n) SELECT n FROM d",
            "data-modifying",
        ),
    ] {
        let (ok, text) = check(f.dir.path(), &f.config().replace(query, to), &env);
        assert!(!ok, "{to}");
        assert!(
            text.contains(expected) && text.contains("tool \"order\""),
            "{text}"
        );
    }
}

/// Needs no database: there is none at the address.
#[tokio::test]
async fn a_database_that_is_down_fails_calls_and_not_the_server() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("postgres://shop:hunter2@127.0.0.1:{}/shop", free_port());
    let server = McpServer::start(dir.path(), CONFIG, &[("SHOP_URL", &url)]);
    assert!(
        server.process.log().contains("cannot be reached"),
        "{}",
        server.process.log()
    );
    let (_, result) = call_tool(&server.url(), "write", json!({})).await;
    assert_eq!(error(&result), "the database could not be reached");
    assert!(!server.process.log().contains("hunter2"));
}

/// Needs `TEST_POSTGRES_CA`, the authority that signed the server's
/// certificate for `localhost`.
#[tokio::test]
async fn a_tls_connection_checks_the_certificate() {
    let Some(f) = Fixture::new("mcp_tls").await else {
        return;
    };
    let Ok(ca) = std::env::var("TEST_POSTGRES_CA") else {
        assert!(
            std::env::var_os("POSTGRES_REQUIRED").is_none(),
            "POSTGRES_REQUIRED is set but TEST_POSTGRES_CA is not"
        );
        eprintln!("skipped: set TEST_POSTGRES_CA to run this test");
        return;
    };
    let url = format!("{}&sslmode=require", f.url);
    let env = [("SHOP_URL", url.as_str())];

    // Not signed by a public authority.
    let server = McpServer::start(f.dir.path(), &f.config(), &env);
    let (_, result) = call_tool(&server.url(), "orders", json!({})).await;
    assert_eq!(error(&result), "the database could not be reached");
    assert!(
        server.process.log().contains("certificate"),
        "{}",
        server.process.log()
    );
    drop(server);

    let config = f.config().replace(
        "timeout-ms 1000",
        &format!("timeout-ms 1000\n ca-file {}", json!(ca)),
    );
    let server = McpServer::start(f.dir.path(), &config, &env);
    let (_, result) = call_tool(&server.url(), "orders", json!({})).await;
    parsed(&result);
    let encrypted: bool = f
        .admin
        .query_one(
            "SELECT bool_and(ssl) FROM pg_stat_ssl JOIN pg_stat_activity USING (pid)
             WHERE application_name = $1",
            &[&f.schema],
        )
        .await
        .unwrap()
        .get(0);
    assert!(encrypted);
}
