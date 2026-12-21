//! Integration tests for `mcp-keepalive doctor`: healthy server,
//! missing command, non-MCP command, noisy stdout, no clean
//! shutdown, JSON report, and the --http variant against a local
//! fake Streamable HTTP endpoint.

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
        "mcp-keepalive-doctor-{tag}-{}-{nanos}-{}",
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
            "serverInfo": {"name": "doctor-fake", "version": "9.9.9"}}})
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": mid, "result": {"tools": [
            {"name": "alpha", "inputSchema": {"type": "object"}},
            {"name": "beta", "inputSchema": {"type": "object"}}]}})
    elif mid is not None:
        send({"jsonrpc": "2.0", "id": mid, "result": {}})
"#;

fn write_server(dir: &Path, body: &str) -> PathBuf {
    let path = dir.join("server.py");
    std::fs::write(&path, body).unwrap();
    path
}

fn doctor(args: &[&str]) -> (bool, String) {
    let output = Command::new(bin())
        .arg("doctor")
        .args(args)
        .output()
        .unwrap();
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
    )
}

#[test]
fn doctor_healthy_server_passes_every_step() {
    let dir = temp_dir("healthy");
    let server = write_server(&dir, HEALTHY_SERVER);
    let (ok, stdout) = doctor(&["--", "python3", server.to_str().unwrap()]);
    assert!(ok, "{stdout}");
    for step in [
        "[PASS] command on PATH",
        "[PASS] spawn",
        "[PASS] initialize",
        "doctor-fake v9.9.9",
        "[PASS] tools/list",
        "2 tool(s): alpha, beta",
        "[PASS] ping",
        "[PASS] clean shutdown",
        "0 failed",
        "thank you for connecting",
    ] {
        assert!(stdout.contains(step), "missing {step:?} in:\n{stdout}");
    }
    assert!(stdout.contains("ms)"), "latency reported:\n{stdout}");
}

#[test]
fn doctor_missing_command_fails_with_hint() {
    let (ok, stdout) = doctor(&["--", "mcp-keepalive-no-such-command-xyz", "--flag"]);
    assert!(!ok, "{stdout}");
    assert!(stdout.contains("[FAIL] command on PATH"), "{stdout}");
    assert!(stdout.contains("fix:"), "{stdout}");
    assert!(stdout.contains("[SKIP] initialize"), "{stdout}");
}

#[test]
fn doctor_non_mcp_command_fails_initialize() {
    let (ok, stdout) = doctor(&[
        "--timeout-ms",
        "3000",
        "--",
        "python3",
        "-c",
        "import sys; print('hello', file=sys.stderr)",
    ]);
    assert!(!ok, "{stdout}");
    assert!(stdout.contains("[PASS] spawn"), "{stdout}");
    assert!(stdout.contains("[FAIL] initialize"), "{stdout}");
    assert!(stdout.contains("[SKIP] tools/list"), "{stdout}");
    assert!(stdout.contains("server stderr"), "{stdout}");
    assert!(stdout.contains("hello"), "{stdout}");
}

#[test]
fn doctor_noisy_stdout_warns_but_passes() {
    let dir = temp_dir("noisy");
    let noisy = format!("print('BANNER: starting up', flush=True)\n{HEALTHY_SERVER}");
    let server = write_server(&dir, &noisy);
    let (ok, stdout) = doctor(&["--", "python3", server.to_str().unwrap()]);
    assert!(ok, "warnings must not fail doctor:\n{stdout}");
    assert!(stdout.contains("[WARN] stdout purity"), "{stdout}");
    assert!(stdout.contains("1 warning(s), 0 failed"), "{stdout}");
}

#[test]
fn doctor_server_ignoring_stdin_close_fails_shutdown() {
    let dir = temp_dir("hangs");
    // Answers the handshake, then sleeps forever ignoring stdin EOF.
    let hanging = r#"
import json, sys, time
def send(o):
    sys.stdout.write(json.dumps(o) + "\n"); sys.stdout.flush()
for line in sys.stdin:
    msg = json.loads(line)
    method, mid = msg.get("method"), msg.get("id")
    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {
            "protocolVersion": "2024-11-05", "capabilities": {},
            "serverInfo": {"name": "hanging", "version": "0.1"}}})
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": mid, "result": {"tools": []}})
    elif method == "ping":
        send({"jsonrpc": "2.0", "id": mid, "result": {}})
        time.sleep(60)
"#;
    let server = write_server(&dir, hanging);
    let (ok, stdout) = doctor(&[
        "--shutdown-timeout-ms",
        "500",
        "--",
        "python3",
        server.to_str().unwrap(),
    ]);
    assert!(!ok, "{stdout}");
    assert!(stdout.contains("[FAIL] clean shutdown"), "{stdout}");
    assert!(stdout.contains("force-killed"), "{stdout}");
}

#[test]
fn doctor_json_report_is_machine_readable() {
    let dir = temp_dir("json");
    let server = write_server(&dir, HEALTHY_SERVER);
    let (ok, stdout) = doctor(&["--json", "--", "python3", server.to_str().unwrap()]);
    assert!(ok, "{stdout}");
    let report: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["healthy"], true);
    assert_eq!(report["summary"]["failed"], 0);
    let steps = report["steps"].as_array().unwrap();
    assert!(steps.iter().any(|s| s["name"] == "initialize"
        && s["status"] == "pass"
        && s["latency_ms"].is_number()));
    assert!(steps.iter().any(|s| s["name"] == "tools/list"));
}

#[test]
fn doctor_http_against_local_fake_endpoint() {
    // Minimal Streamable HTTP MCP endpoint: POST initialize /
    // tools/list / ping, DELETE session.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        for _ in 0..5 {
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
                    "Mcp-Session-Id: doctor-session-1\r\n".to_string(),
                    r#"{"jsonrpc":"2.0","id":"__mcp_keepalive_doctor__","result":{"protocolVersion":"2025-03-26","capabilities":{},"serverInfo":{"name":"http-fake","version":"2.0"}}}"#.to_string(),
                )
            } else if request.contains("tools/list") {
                (
                    "200 OK",
                    String::new(),
                    r#"{"jsonrpc":"2.0","id":"__doctor_tools__","result":{"tools":[{"name":"only","inputSchema":{"type":"object"}}]}}"#.to_string(),
                )
            } else if request.contains("\"ping\"") {
                (
                    "200 OK",
                    String::new(),
                    r#"{"jsonrpc":"2.0","id":"__doctor_ping__","result":{}}"#.to_string(),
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
    let (ok, stdout) = doctor(&["--http", &url]);
    assert!(ok, "{stdout}");
    for step in [
        "[PASS] initialize",
        "http-fake v2.0",
        "session id issued",
        "[PASS] tools/list",
        "1 tool(s)",
        "[PASS] ping",
        "[PASS] clean shutdown",
    ] {
        assert!(stdout.contains(step), "missing {step:?} in:\n{stdout}");
    }
    let _ = server.join();
}
