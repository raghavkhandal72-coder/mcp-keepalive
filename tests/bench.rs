//! Integration tests for `mcp-keepalive bench`: healthy fake
//! server (text + JSON), missing command failure, and the --http
//! variant against a local fake Streamable HTTP endpoint.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_mcp-keepalive")
}

fn temp_dir(tag: &str) -> PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "mcp-keepalive-bench-{tag}-{}-{nanos}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

const HEALTHY_SERVER: &str = r#"
import json, sys
def send(o):
    sys.stdout.write(json.dumps(o) + "\n"); sys.stdout.flush()
for line in sys.stdin:
    if not line.strip():
        continue
    msg = json.loads(line)
    method, mid = msg.get("method"), msg.get("id")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {
            "protocolVersion": "2024-11-05", "capabilities": {"tools": {}},
            "serverInfo": {"name": "bench-fake", "version": "1.0"}}})
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": mid, "result": {"tools": [
            {"name": "alpha", "inputSchema": {"type": "object"}}]}})
    elif mid is not None:
        send({"jsonrpc": "2.0", "id": mid, "result": {}})
"#;

fn write_server(dir: &Path) -> PathBuf {
    let path = dir.join("server.py");
    std::fs::write(&path, HEALTHY_SERVER).unwrap();
    path
}

fn bench(args: &[&str]) -> (bool, String) {
    let output = Command::new(bin())
        .arg("bench")
        .args(args)
        .output()
        .unwrap();
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
    )
}

#[test]
fn bench_healthy_server_reports_phases_and_verdict() {
    let dir = temp_dir("healthy");
    let server = write_server(&dir);
    let (ok, stdout) = bench(&["--rounds", "3", "--", "python3", server.to_str().unwrap()]);
    assert!(ok, "{stdout}");
    for needle in [
        "mcp-keepalive bench",
        "rounds: 3",
        "initialize",
        "tools/list",
        "ping",
        "total",
        "median",
        "p95",
        "3/3 rounds fully succeeded (100%)",
        "verdict:",
    ] {
        assert!(stdout.contains(needle), "missing {needle:?} in:\n{stdout}");
    }
}

#[test]
fn bench_json_report_is_machine_readable() {
    let dir = temp_dir("json");
    let server = write_server(&dir);
    let (ok, stdout) = bench(&[
        "--rounds",
        "2",
        "--json",
        "--",
        "python3",
        server.to_str().unwrap(),
    ]);
    assert!(ok, "{stdout}");
    let report: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["rounds"], 2);
    assert_eq!(report["successful_rounds"], 2);
    assert_eq!(report["success_rate_percent"], 100.0);
    for phase in ["initialize", "tools_list", "ping", "total"] {
        let p = &report["phases"][phase];
        assert_eq!(p["samples"], 2, "{phase}: {p}");
        assert_eq!(p["failures"], 0, "{phase}: {p}");
        assert!(p["median_ms"].is_number(), "{phase}: {p}");
        assert!(p["p95_ms"].is_number(), "{phase}: {p}");
        assert!(p["min_ms"].as_f64().unwrap() <= p["max_ms"].as_f64().unwrap());
    }
}

#[test]
fn bench_missing_command_fails_every_round() {
    let (ok, stdout) = bench(&["--rounds", "2", "--", "mcp-keepalive-no-such-command-xyz"]);
    assert!(!ok, "{stdout}");
    assert!(
        stdout.contains("0/2 rounds fully succeeded (0%)"),
        "{stdout}"
    );
    assert!(stdout.contains("not found"), "{stdout}");
    assert!(stdout.contains("broken"), "{stdout}");
}

#[test]
fn bench_http_against_local_fake_endpoint() {
    // 2 rounds × (initialize + initialized + tools/list + ping +
    // DELETE) = 10 requests.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        for _ in 0..10 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).unwrap_or(0);
            let request = String::from_utf8_lossy(&buf[..n]).into_owned();
            let (status, extra, body) = if request.starts_with("DELETE") {
                ("200 OK", String::new(), String::new())
            } else if request.contains("\"initialize\"") {
                (
                    "200 OK",
                    "Mcp-Session-Id: bench-session\r\n".to_string(),
                    r#"{"jsonrpc":"2.0","id":"__bench_init__","result":{"protocolVersion":"2025-03-26","capabilities":{},"serverInfo":{"name":"http-fake","version":"2.0"}}}"#.to_string(),
                )
            } else if request.contains("tools/list") {
                (
                    "200 OK",
                    String::new(),
                    r#"{"jsonrpc":"2.0","id":"__bench_tools__","result":{"tools":[{"name":"only","inputSchema":{"type":"object"}}]}}"#.to_string(),
                )
            } else if request.contains("\"ping\"") {
                (
                    "200 OK",
                    String::new(),
                    r#"{"jsonrpc":"2.0","id":"__bench_ping__","result":{}}"#.to_string(),
                )
            } else {
                ("202 Accepted", String::new(), String::new())
            };
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    let url = format!("http://{addr}/mcp");
    let (ok, stdout) = bench(&["--rounds", "2", "--http", &url]);
    assert!(ok, "{stdout}");
    assert!(
        stdout.contains("2/2 rounds fully succeeded (100%)"),
        "{stdout}"
    );
    assert!(stdout.contains("verdict:"), "{stdout}");
    let _ = server.join();
}
