//! Integration tests for the operator features: `--check`, `--config`
//! + `--env` + `--stats-file`, JSON logs, and the restart budget.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::channel;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_mcp-keepalive")
}

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "mcp-keepalive-features-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

const ECHO_ENV_SERVER: &str = r#"
import json, os, sys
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
            "serverInfo": {"name": "echo-env-server", "version": "1.2.3"}}})
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": mid, "result": {"tools": [
            {"name": "echo", "inputSchema": {"type": "object"}},
            {"name": "env", "inputSchema": {"type": "object"}}]}})
    elif method == "tools/call":
        send({"jsonrpc": "2.0", "id": mid, "result": {"content": [
            {"type": "text", "text": os.environ.get("MY_MARKER", "<unset>")}]}})
    elif mid is not None:
        send({"jsonrpc": "2.0", "id": mid, "result": {}})
"#;

fn write_server(dir: &Path) -> PathBuf {
    let path = dir.join("server.py");
    std::fs::write(&path, ECHO_ENV_SERVER).unwrap();
    path
}

#[test]
fn check_mode_reports_healthy_server() {
    let dir = temp_dir("check");
    let server = write_server(&dir);
    let output = Command::new(bin())
        .args(["--check", "--", "python3"])
        .arg(&server)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("echo-env-server"), "{stdout}");
    assert!(stdout.contains("2 tool(s)"), "{stdout}");
}

#[test]
fn check_mode_fails_for_non_mcp_command() {
    let output = Command::new(bin())
        .args([
            "--check",
            "--check-timeout-ms",
            "2000",
            "--",
            "python3",
            "-c",
            "pass",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
}

#[test]
fn version_flag_works() {
    let output = Command::new(bin()).arg("--version").output().unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("mcp-keepalive"));
}

#[test]
fn config_env_stats_and_json_logs_end_to_end() {
    let dir = temp_dir("config");
    let server = write_server(&dir);
    let stats = dir.join("stats.json");
    let log = dir.join("proxy.log");
    let config = dir.join("keepalive.json");
    std::fs::write(
        &config,
        json!({
            "heartbeat-ms": 0,
            "log-format": "json",
            "log-file": log.to_string_lossy(),
            "stats-file": stats.to_string_lossy(),
            "env": {"MY_MARKER": "from-config"},
            "command": ["python3", server.to_string_lossy()]
        })
        .to_string(),
    )
    .unwrap();

    // No command on the CLI (it comes from the config); --env must win
    // over the config-file value.
    let mut child = Command::new(bin())
        .arg("--config")
        .arg(&config)
        .args(["--env", "MY_MARKER=from-cli"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = channel::<Value>();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if let Ok(value) = serde_json::from_str::<Value>(&line.unwrap()) {
                let _ = tx.send(value);
            }
        }
    });

    for message in [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2024-11-05","capabilities":{},
            "clientInfo":{"name":"test","version":"0"}}}),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"env"}}),
    ] {
        writeln!(stdin, "{message}").unwrap();
    }
    stdin.flush().unwrap();

    let mut saw_marker = false;
    for _ in 0..2 {
        let message = rx.recv_timeout(Duration::from_secs(15)).unwrap();
        if message["id"] == json!(2) {
            assert_eq!(message["result"]["content"][0]["text"], "from-cli");
            saw_marker = true;
        }
    }
    assert!(saw_marker);

    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success());

    let stats: Value = serde_json::from_str(&std::fs::read_to_string(&stats).unwrap()).unwrap();
    assert_eq!(stats["state"], "down");
    assert_eq!(stats["restarts"], 0);
    assert_eq!(stats["requests_forwarded"], 2);
    assert_eq!(stats["responses_forwarded"], 2);

    // Every log line must be valid JSON.
    let log_text = std::fs::read_to_string(&log).unwrap();
    assert!(!log_text.is_empty());
    for line in log_text.lines() {
        let _: Value = serde_json::from_str(line).unwrap_or_else(|_| panic!("not JSON: {line}"));
    }
}

#[test]
fn restart_budget_stops_crash_loop() {
    // Server exits immediately, every time. With max-retries=0 the
    // proxy would retry forever; the per-minute budget must stop it.
    let mut child = Command::new(bin())
        .args([
            "--max-restarts-per-minute",
            "2",
            "--heartbeat-ms",
            "0",
            "--",
            "python3",
            "-c",
            "import sys; sys.exit(1)",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Keep stdin open so the proxy does not shut down on client EOF.
    let _stdin = child.stdin.take().unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert!(!status.success(), "budget exhaustion must exit non-zero");
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "proxy did not give up"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}
