//! The `sql` source on SQLite, end to end: a real server process and a real
//! database file.

mod support;

use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use support::*;

const CONFIG: &str = r#"
server { listen "127.0.0.1:0" }
source "shop" type="sql" {
    sqlite "shop.db"
    timeout-ms 500
    max-rows 3
    max-response-bytes 1000
    max-concurrent 1
}
tool "items" source="shop" {
    description "Items, all or those of one name."
    query "SELECT name, id, price, photo, note FROM items WHERE (:name IS NULL OR name = :name) ORDER BY id"
    argument "name" type="string"
}
tool "in_stock" source="shop" {
    description "Items by stock and lowest price."
    query "SELECT id FROM items WHERE stocked = :stocked AND price >= :price ORDER BY id -- by id"
    argument "stocked" type="boolean" required=#true
    argument "price" type="number" required=#true
}
tool "repeat" source="shop" {
    description "A text of some length."
    query "SELECT replace(hex(zeroblob(:n)), '00', 'x') AS x"
    argument "n" type="integer" required=#true
}
tool "forever" source="shop" {
    description "A query that never ends."
    query "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n) SELECT count(*) AS c FROM n"
}
"#;

fn database(dir: &Path) {
    rusqlite::Connection::open(dir.join("shop.db"))
        .unwrap()
        .execute_batch(
            "CREATE TABLE items (id INTEGER, name TEXT, price REAL, stocked INTEGER, photo BLOB, note TEXT);
             INSERT INTO items VALUES
                (9007199254740993, 'bolt', 0.5, 1, x'00ff', NULL),
                (9007199254740994, 'n\"ut', 2.0, 1, NULL, 'größe'),
                (9007199254740995, 'nail', 3.25, 0, NULL, NULL);",
        )
        .unwrap();
}

fn start() -> (tempfile::TempDir, McpServer) {
    let dir = tempfile::tempdir().unwrap();
    database(dir.path());
    let server = McpServer::start(dir.path(), CONFIG, &[]);
    (dir, server)
}

fn parsed(result: &Value) -> Value {
    assert_eq!(result["isError"], false, "{result}");
    serde_json::from_str(text_of(result)).unwrap_or_else(|e| panic!("{e}: {result}"))
}

#[tokio::test]
async fn rows_are_returned_as_json_in_the_order_of_the_query() {
    let (_dir, server) = start();
    let (status, result) = call_tool(&server.url(), "items", json!({"name": "bolt"})).await;
    assert_eq!(status, 200);
    assert_eq!(result["isError"], false, "{result}");
    assert_eq!(
        text_of(&result),
        r#"{"rows":[{"name":"bolt","id":9007199254740993,"price":0.5,"photo":"\\x00ff","note":null}],"truncated":false}"#
    );

    // An argument left out is NULL, which this query takes to mean all.
    let (_, result) = call_tool(&server.url(), "items", json!({})).await;
    let all = parsed(&result);
    assert_eq!(all["rows"].as_array().unwrap().len(), 3);
    assert_eq!(all["truncated"], false);
    assert_eq!(all["rows"][1]["name"], "n\"ut");
    assert_eq!(all["rows"][1]["note"], "größe");
}

#[tokio::test]
async fn arguments_are_bound_with_their_type_and_never_read_as_sql() {
    let (dir, server) = start();
    let (_, result) = call_tool(
        &server.url(),
        "in_stock",
        json!({"stocked": true, "price": 2}),
    )
    .await;
    assert_eq!(
        parsed(&result)["rows"],
        json!([{"id": 9007199254740994_i64}])
    );

    for name in ["' OR 1=1 --", "x'; DROP TABLE items; --", ":name", "?1"] {
        let (_, result) = call_tool(&server.url(), "items", json!({ "name": name })).await;
        assert_eq!(parsed(&result)["rows"], json!([]), "{name}");
    }
    let left: i64 = rusqlite::Connection::open(dir.path().join("shop.db"))
        .unwrap()
        .query_row("SELECT count(*) FROM items", [], |r| r.get(0))
        .unwrap();
    assert_eq!(left, 3);

    let (_, result) = call_tool(&server.url(), "repeat", json!({"n": u64::MAX})).await;
    assert_eq!(result["isError"], true);
    assert!(text_of(&result).contains("out of range"), "{result}");
}

#[tokio::test]
async fn a_result_is_cut_at_max_rows_and_refused_over_max_response_bytes() {
    let (dir, server) = start();
    rusqlite::Connection::open(dir.path().join("shop.db"))
        .unwrap()
        .execute("INSERT INTO items (id, name) VALUES (1, 'a')", [])
        .unwrap();
    let (_, result) = call_tool(&server.url(), "items", json!({})).await;
    let result = parsed(&result);
    assert_eq!(result["rows"].as_array().unwrap().len(), 3);
    assert_eq!(result["truncated"], true);

    let (_, result) = call_tool(&server.url(), "repeat", json!({"n": 900})).await;
    assert_eq!(parsed(&result)["rows"][0]["x"], "x".repeat(900));
    let (_, result) = call_tool(&server.url(), "repeat", json!({"n": 1000})).await;
    assert_eq!(result["isError"], true);
    assert!(
        text_of(&result).contains("larger than 1000 bytes"),
        "{result}"
    );
}

#[tokio::test]
async fn a_query_that_runs_too_long_is_stopped() {
    let (_dir, server) = start();
    let started = Instant::now();
    let (_, result) = call_tool(&server.url(), "forever", json!({})).await;
    assert_eq!(result["isError"], true);
    assert!(text_of(&result).contains("within 500 ms"), "{result}");
    assert!(started.elapsed() < Duration::from_secs(3));

    // The only slot comes free again, so the query did stop.
    let (_, result) = call_tool(&server.url(), "items", json!({"name": "nail"})).await;
    assert_eq!(
        parsed(&result)["rows"].as_array().unwrap().len(),
        1,
        "{result}"
    );
}

#[test]
fn check_has_the_database_check_the_queries() {
    let dir = tempfile::tempdir().unwrap();
    let (ok, text) = check(dir.path(), CONFIG, &[]);
    assert!(!ok && text.contains("cannot read"), "{text}");
    assert!(
        !dir.path().join("shop.db").exists(),
        "check created the file"
    );

    database(dir.path());
    let (ok, text) = check(dir.path(), CONFIG, &[]);
    assert!(ok, "{text}");

    for (from, to, expected) in [
        ("SELECT id FROM items", "SELECT idd FROM items", "idd"),
        (
            "SELECT id FROM items",
            "SELECT id, price AS id FROM items",
            "two columns",
        ),
        (
            "SELECT id FROM items WHERE stocked = :stocked AND price >= :price ORDER BY id",
            "WITH a AS (SELECT 1) DELETE FROM items WHERE stocked = :stocked AND price >= :price",
            "not read-only",
        ),
    ] {
        let (ok, text) = check(dir.path(), &CONFIG.replace(from, to), &[]);
        assert!(!ok, "{to}");
        assert!(
            text.contains(expected) && text.contains("in_stock"),
            "{text}"
        );
    }
}
