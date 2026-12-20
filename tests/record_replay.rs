//! Integration tests for `--record` / `--replay`: record a real
//! session against the bundled mock MCP server through the proxy,
//! replay it against the same mock (must match, exit 0), then
//! against a different/broken server (must diverge, exit 1).

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc::channel;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_mcp-keepalive")
}

fn mock_server() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("examples/mock_mcp_server.py")
}

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "mcp-keepalive-record-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Drive one recorded session through the proxy and return the
/// recording path. Crash-on-call is disabled so the session is clean.
fn record_session(dir: &std::path::Path) -> PathBuf {
    let recording = dir.join("session.jsonl");
    let counter = dir.join("counter.txt");
    let mut child = Command::new(bin())
        .arg("--record")
        .arg(&recording)
        .args(["--heartbeat-ms", "0"])
        .args(["--env", "MOCK_CRASH_ON_CALL=0"])
        .arg("--env")
        .arg(format!("MOCK_COUNTER_FILE={}", counter.display()))
        .arg("--")
        .arg("python3")
        .arg(mock_server())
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
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call",
               "params":{"name":"counter","arguments":{}}}),
    ] {
        writeln!(stdin, "{message}").unwrap();
    }
    stdin.flush().unwrap();

    // initialize + tools/list + tools/call responses.
    for _ in 0..3 {
        rx.recv_timeout(Duration::from_secs(15)).unwrap();
    }
    drop(stdin);
    assert!(child.wait().unwrap().success());
    recording
}

fn replay(recording: &PathBuf, server_args: &[&str], envs: &[String]) -> std::process::Output {
    let mut cmd = Command::new(bin());
    cmd.arg("--replay").arg(recording);
    cmd.args(["--replay-timeout-ms", "3000"]);
    for env in envs {
        cmd.args(["--env", env]);
    }
    cmd.arg("--").args(server_args);
    cmd.output().unwrap()
}

#[test]
fn record_then_replay_against_same_mock_matches() {
    let dir = temp_dir("match");
    let recording = record_session(&dir);

    // The recording itself: lifecycle events + both directions,
    // monotonic timestamps, valid JSON per line.
    let text = std::fs::read_to_string(&recording).unwrap();
    let records: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let events: Vec<&str> = records
        .iter()
        .filter(|r| r["kind"] == "event")
        .filter_map(|r| r["event"].as_str())
        .collect();
    assert!(events.contains(&"session_start"), "{events:?}");
    assert!(events.contains(&"spawn"), "{events:?}");
    assert!(events.contains(&"shutdown"), "{events:?}");
    let dirs: Vec<&str> = records
        .iter()
        .filter(|r| r["kind"] == "message")
        .filter_map(|r| r["dir"].as_str())
        .collect();
    assert!(dirs.contains(&"client_to_server"), "{dirs:?}");
    assert!(dirs.contains(&"server_to_proxy"), "{dirs:?}");
    assert!(dirs.contains(&"proxy_to_client"), "{dirs:?}");
    let stamps: Vec<u64> = records.iter().filter_map(|r| r["t_ms"].as_u64()).collect();
    assert!(stamps.windows(2).all(|w| w[0] <= w[1]));

    let counter = dir.join("replay-counter.txt");
    let output = replay(
        &recording,
        &["python3", mock_server().to_str().unwrap()],
        &[
            "MOCK_CRASH_ON_CALL=0".to_string(),
            format!("MOCK_COUNTER_FILE={}", counter.display()),
        ],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}");
    assert!(stdout.contains("matched: 3"), "{stdout}");
    assert!(stdout.contains("mismatched: 0"), "{stdout}");
    assert!(stdout.contains("missing: 0"), "{stdout}");
}

#[test]
fn replay_against_broken_server_diverges() {
    let dir = temp_dir("broken");
    let recording = record_session(&dir);
    // Server that exits immediately: every recorded response is missing.
    let output = replay(&recording, &["python3", "-c", "pass"], &[]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!output.status.success(), "{stdout}");
    assert!(stdout.contains("missing: 3"), "{stdout}");
    assert!(stdout.contains("diverged"), "{stdout}");
}

#[test]
fn replay_against_different_tools_mismatches() {
    let dir = temp_dir("drift");
    let recording = record_session(&dir);
    // A server with a different name and different tool list.
    let other = dir.join("other.py");
    std::fs::write(
        &other,
        r#"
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
            "serverInfo": {"name": "someone-else", "version": "9"}}})
    elif method == "tools/list":
        send({"jsonrpc": "2.0", "id": mid, "result": {"tools": [
            {"name": "renamed", "inputSchema": {"type": "object"}}]}})
    elif mid is not None:
        send({"jsonrpc": "2.0", "id": mid, "result": {}})
"#,
    )
    .unwrap();
    let output = replay(&recording, &["python3", other.to_str().unwrap()], &[]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!output.status.success(), "{stdout}");
    assert!(stdout.contains("mismatched: 2"), "{stdout}");
}
