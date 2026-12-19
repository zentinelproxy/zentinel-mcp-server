//! A backend that records what reaches it, and launchers for the server and
//! for Zentinel.
//!
//! The tests count requests at the backend rather than trusting replies: a
//! server that answers correctly while never calling the backend, or calls it
//! with the wrong request, is exactly what they are here to catch.

#![allow(dead_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// One request the backend received.
#[derive(Debug, Clone)]
pub struct Seen {
    pub method: String,
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl Seen {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// A plain HTTP/1.1 backend. Paths under `/v1`:
///
/// - `/v1/status/<code>`: answers `<code>` with body `status <code>`;
/// - `/v1/big`: answers 64 KiB;
/// - `/v1/slow`: answers after two seconds;
/// - anything else: 200 with a JSON echo of the request.
pub struct Backend {
    pub addr: SocketAddr,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Backend {
    pub fn start() -> Backend {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let record = record.clone();
                std::thread::spawn(move || serve(stream, record));
            }
        });
        Backend { addr, seen }
    }

    pub fn base_url(&self) -> String {
        format!("http://{}/v1", self.addr)
    }

    pub fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

fn serve(stream: TcpStream, record: Arc<Mutex<Vec<Seen>>>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut stream = stream;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let mut parts = line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_string();
        let target = parts.next().unwrap_or_default().to_string();
        let mut headers = Vec::new();
        loop {
            let mut h = String::new();
            if reader.read_line(&mut h).unwrap_or(0) == 0 {
                return;
            }
            let h = h.trim_end();
            if h.is_empty() {
                break;
            }
            if let Some((k, v)) = h.split_once(':') {
                headers.push((k.trim().to_string(), v.trim().to_string()));
            }
        }
        let length = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, v)| v.parse::<usize>().ok())
            .unwrap_or(0);
        let mut body = vec![0; length];
        if reader.read_exact(&mut body).is_err() {
            return;
        }
        let seen = Seen {
            method,
            target,
            headers,
            body: String::from_utf8_lossy(&body).into_owned(),
        };
        record.lock().unwrap().push(seen.clone());

        let path = seen.target.split('?').next().unwrap_or_default();
        let (status, body) = if let Some(code) = path.strip_prefix("/v1/status/") {
            (code.parse().unwrap_or(500), format!("status {code}"))
        } else if path == "/v1/big" {
            (200, "x".repeat(64 * 1024))
        } else if path == "/v1/slow" {
            std::thread::sleep(Duration::from_secs(2));
            (200, "slow".to_string())
        } else {
            (
                200,
                json!({ "method": seen.method, "target": seen.target, "body": seen.body })
                    .to_string(),
            )
        };
        let reply = format!(
            "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        );
        if stream.write_all(reply.as_bytes()).is_err() {
            return;
        }
    }
}

/// A child process killed on drop, with its stderr collected.
pub struct Process {
    child: Child,
    log: Arc<Mutex<String>>,
}

impl Process {
    pub fn log(&self) -> String {
        self.log.lock().unwrap().clone()
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn_logged(mut command: Command, stream_stdout: bool) -> Process {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("NO_COLOR", "1");
    let mut child = command.spawn().expect("spawn");
    let log = Arc::new(Mutex::new(String::new()));
    let pipes: Vec<Box<dyn Read + Send>> = vec![
        Box::new(child.stderr.take().unwrap()),
        Box::new(child.stdout.take().unwrap()),
    ];
    for (i, pipe) in pipes.into_iter().enumerate() {
        if i == 1 && !stream_stdout {
            std::thread::spawn(move || {
                let _ = std::io::copy(&mut BufReader::new(pipe), &mut std::io::sink());
            });
            continue;
        }
        let log = log.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                let mut l = log.lock().unwrap();
                l.push_str(&line);
                l.push('\n');
            }
        });
    }
    Process { child, log }
}

/// The server to test: the one just built, or the one `MCP_SERVER_BIN` names,
/// which is how the release workflow tests the binary it ships.
pub fn server_bin() -> PathBuf {
    std::env::var_os("MCP_SERVER_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_zentinel-mcp-server").into())
}

/// The MCP server, started on `config` with any `env` set.
pub struct McpServer {
    pub process: Process,
    pub addr: SocketAddr,
}

impl McpServer {
    pub fn start(dir: &Path, config: &str, env: &[(&str, &str)]) -> McpServer {
        let path = dir.join("server.kdl");
        std::fs::write(&path, config).unwrap();
        let mut command = Command::new(server_bin());
        command.arg("--config").arg(&path);
        for (k, v) in env {
            command.env(k, v);
        }
        let process = spawn_logged(command, true);
        let deadline = Instant::now() + Duration::from_secs(10);
        let addr = loop {
            let log = process.log();
            if let Some(addr) = log
                .lines()
                .find(|l| l.contains("listening"))
                .and_then(|l| l.split("address=").nth(1))
                .and_then(|r| r.split_whitespace().next())
                .and_then(|a| a.parse().ok())
            {
                break addr;
            }
            assert!(
                Instant::now() < deadline,
                "the server did not start:\n{log}"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        McpServer { process, addr }
    }

    pub fn url(&self) -> String {
        format!("http://{}/mcp", self.addr)
    }
}

/// Run `check` on `config`: whether it passed, and everything it printed.
pub fn check(dir: &Path, config: &str, env: &[(&str, &str)]) -> (bool, String) {
    let path = dir.join("check.kdl");
    std::fs::write(&path, config).unwrap();
    let out = Command::new(server_bin())
        .arg("--config")
        .arg(&path)
        .arg("check")
        .env("NO_COLOR", "1")
        .envs(env.iter().copied())
        .output()
        .unwrap();
    let text = [out.stdout, out.stderr].concat();
    (
        out.status.success(),
        String::from_utf8_lossy(&text).into_owned(),
    )
}

/// The PostgreSQL the tests that need one run against, as a superuser.
///
/// `TEST_POSTGRES_URL` names it, on this machine. Without it these tests are
/// skipped, or fail if `POSTGRES_REQUIRED` is set, as in CI.
pub fn postgres_url() -> Option<String> {
    match std::env::var("TEST_POSTGRES_URL") {
        Ok(url) => Some(url),
        Err(_) if std::env::var_os("POSTGRES_REQUIRED").is_some() => {
            panic!("POSTGRES_REQUIRED is set but TEST_POSTGRES_URL is not")
        }
        Err(_) => {
            eprintln!("skipped: set TEST_POSTGRES_URL to a PostgreSQL URL to run this test");
            None
        }
    }
}

/// A connection for setting up and looking at the database, with the
/// notifications sent to it.
pub async fn postgres_admin(
    url: &str,
) -> (
    tokio_postgres::Client,
    tokio::sync::mpsc::UnboundedReceiver<String>,
) {
    let (client, mut connection) = tokio_postgres::connect(url, tokio_postgres::NoTls)
        .await
        .expect("TEST_POSTGRES_URL");
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(Ok(message)) = std::future::poll_fn(|cx| connection.poll_message(cx)).await {
            if let tokio_postgres::AsyncMessage::Notification(n) = message {
                let _ = tx.send(n.payload().to_string());
            }
        }
    });
    (client, rx)
}

/// A free local port. Racy, as every such helper is; the Zentinel launcher
/// retries on a new one if the port was taken meanwhile.
pub fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// The Zentinel binary for tests that run behind a real MCP route.
///
/// `ZENTINEL_BIN` names it. Without it these tests are skipped, unless
/// `ZENTINEL_REQUIRED` is set, as CI does, in which case they fail: a skipped
/// test must not be how CI learns the binary went missing.
pub fn zentinel_bin() -> Option<PathBuf> {
    match std::env::var_os("ZENTINEL_BIN") {
        Some(p) => Some(PathBuf::from(p)),
        None if std::env::var_os("ZENTINEL_REQUIRED").is_some() => {
            panic!("ZENTINEL_REQUIRED is set but ZENTINEL_BIN is not")
        }
        None => {
            eprintln!("skipped: set ZENTINEL_BIN to a zentinel binary to run this test");
            None
        }
    }
}

/// Zentinel, listening on the port it returns, with `config(port)`.
pub fn start_zentinel(bin: &Path, dir: &Path, config: impl Fn(u16) -> String) -> (Process, u16) {
    let mut last = String::new();
    for _ in 0..5 {
        let port = free_port();
        let path = dir.join("zentinel.kdl");
        std::fs::write(&path, config(port)).unwrap();
        let mut command = Command::new(bin);
        command.arg("-c").arg(&path);
        let process = spawn_logged(command, true);
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            if TcpStream::connect(("127.0.0.1", port)).is_ok() {
                return (process, port);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        last = process.log();
    }
    panic!("zentinel did not start:\n{last}");
}

/// A 2026-07-28 request: `_meta` and the mirrored headers set as a
/// compliant client sets them.
pub fn modern_request(id: u64, method: &str, mut params: Value) -> (Value, Vec<(String, String)>) {
    params["_meta"] = json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {},
    });
    let mut headers = vec![
        ("mcp-protocol-version".to_string(), "2026-07-28".to_string()),
        ("mcp-method".to_string(), method.to_string()),
    ];
    if let Some(name) = params.get("name").and_then(Value::as_str) {
        headers.push(("mcp-name".to_string(), name.to_string()));
    }
    let body = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
    (body, headers)
}

/// POST a JSON-RPC document; returns the status and the parsed body.
pub async fn post(url: &str, body: &Value, headers: &[(String, String)]) -> (u16, Option<Value>) {
    let mut request = reqwest::Client::new()
        .post(url)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(body.to_string());
    for (k, v) in headers {
        request = request.header(k, v);
    }
    let response = request.send().await.expect("request");
    let status = response.status().as_u16();
    let text = response.text().await.unwrap_or_default();
    (status, serde_json::from_str(&text).ok())
}

/// A modern `tools/call`, returning the `result` (or the whole document if
/// there is none).
pub async fn call_tool(url: &str, name: &str, arguments: Value) -> (u16, Value) {
    let (body, headers) = modern_request(
        1,
        "tools/call",
        json!({ "name": name, "arguments": arguments }),
    );
    let (status, doc) = post(url, &body, &headers).await;
    let doc = doc.unwrap_or(Value::Null);
    let result = doc.get("result").cloned().unwrap_or(doc);
    (status, result)
}

pub fn text_of(result: &Value) -> &str {
    result["content"][0]["text"].as_str().unwrap_or_default()
}
