//! End-to-end crash-recovery test.
//!
//! A mock MCP server (a small Python script) counts `tools/call`
//! invocations in a state file that survives restarts, and deliberately
//! crashes — without responding — on the 2nd call. The client drives
//! the real `mcp-keepalive` binary over stdio and verifies that:
//!
//! * the crashed request is replayed after restart and answered,
//! * `notifications/tools/list_changed` is emitted to the client,
//! * the session keeps working afterwards,
//! * the proxy exits cleanly when the client disconnects.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

const MOCK_SERVER: &str = r#"
import json
import os
import sys

state_path = sys.argv[1]

def load_count():
    try:
        with open(state_path) as f:
            return int(f.read().strip() or "0")
    except FileNotFoundError:
        return 0

def save_count(n):
    with open(state_path, "w") as f:
        f.write(str(n))

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    msg_id = msg.get("id")

    if method == "initialize":
        send({
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {
                "protocolVersion": "2024-11-05",
                "capabilities": {"tools": {"listChanged": True}},
                "serverInfo": {"name": "mock-crashy-server", "version": "0.1.0"},
            },
        })
    elif method == "notifications/initialized":
        pass
    elif method == "ping":
        send({"jsonrpc": "2.0", "id": msg_id, "result": {}})
    elif method == "tools/list":
        send({
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {"tools": [{"name": "echo", "inputSchema": {"type": "object"}}]},
        })
    elif method == "tools/call":
        count = load_count() + 1
        save_count(count)
        if count == 2:
            # Crash mid-request: no response, non-zero exit.
            print("mock server crashing on call 2", file=sys.stderr, flush=True)
            os._exit(1)
        text = msg.get("params", {}).get("arguments", {}).get("text", "")
        send({
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {"content": [{"type": "text", "text": f"call {count}: {text}"}]},
        })
    elif msg_id is not None:
        send({
            "jsonrpc": "2.0",
            "id": msg_id,
            "error": {"code": -32601, "message": f"method not found: {method}"},
        })
"#;

struct Client {
    child: Child,
    stdin: ChildStdin,
    messages: Receiver<Value>,
    notifications: Vec<Value>,
}

impl Client {
    fn send(&mut self, message: &Value) {
        writeln!(self.stdin, "{message}").expect("write to proxy stdin");
        self.stdin.flush().expect("flush proxy stdin");
    }

    /// Read messages until the response with `id` arrives, collecting
    /// any notifications seen along the way.
    fn await_response(&mut self, id: i64) -> Value {
        let deadline = Duration::from_secs(20);
        loop {
            let message = self
                .messages
                .recv_timeout(deadline)
                .unwrap_or_else(|_| panic!("timed out waiting for response id={id}"));
            if message.get("method").is_some() {
                self.notifications.push(message);
                continue;
            }
            if message.get("id") == Some(&json!(id)) {
                return message;
            }
            panic!("unexpected message while waiting for id={id}: {message}");
        }
    }

    fn tool_call(&mut self, id: i64, text: &str) -> String {
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {"name": "echo", "arguments": {"text": text}}
        }));
        let response = self.await_response(id);
        response["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("malformed tool result: {response}"))
            .to_owned()
    }
}

fn temp_dir() -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("mcp-keepalive-test-{}-{stamp}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn replays_only_explicitly_allowed_calls() {
    recovery(true);
}

#[test]
fn does_not_duplicate_an_action_after_crash() {
    recovery(false);
}

fn recovery(allow: bool) {
    let dir = temp_dir();
    let script = dir.join("mock_server.py");
    let state = dir.join("call-count.txt");
    std::fs::write(&script, MOCK_SERVER).unwrap();

    let python = if cfg!(windows) { "python" } else { "python3" };
    let mut child = Command::new(env!("CARGO_BIN_EXE_mcp-keepalive"))
        .args(if allow {
            vec!["--replay-tool", "echo"]
        } else {
            vec![]
        })
        .args([
            "--heartbeat-ms",
            "1000",
            "--buffer-timeout-ms",
            "15000",
            "--",
            python,
        ])
        .arg(&script)
        .arg(&state)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        // Inherit stderr so proxy/mock logs show up in test output.
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn mcp-keepalive");

    let stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }
            let value: Value = serde_json::from_str(&line)
                .unwrap_or_else(|_| panic!("proxy emitted non-JSON on stdout: {line}"));
            if tx.send(value).is_err() {
                break;
            }
        }
    });

    let mut client = Client {
        child,
        stdin,
        messages: rx,
        notifications: Vec::new(),
    };

    // Handshake.
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "crash-recovery-test", "version": "0.1.0"}
        }
    }));
    let initialize = client.await_response(1);
    assert_eq!(
        initialize["result"]["serverInfo"]["name"],
        json!("mock-crashy-server")
    );
    client.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));

    // First call succeeds normally.
    assert_eq!(client.tool_call(2, "hello"), "call 1: hello");

    // Second call crashes the upstream mid-request. The proxy must
    // restart it, replay the handshake, replay this very request, and
    // deliver the response (the mock's counter makes it "call 3").
    if allow {
        assert_eq!(client.tool_call(3, "survive"), "call 3: survive");
    } else {
        client
            .send(&json!({"jsonrpc":"2.0","method":"tools/call","id":3,"params":{"name":"echo"}}));
        assert_eq!(client.await_response(3)["error"]["code"], -32004);
        // The counter was incremented before the crash. The next request
        // must be the third call, even when buffered during restart.
        assert_eq!(client.tool_call(4, "again"), "call 3: again");
    }

    // The client was told the tool list may have changed.
    assert!(
        client
            .notifications
            .iter()
            .any(|n| n["method"] == json!("notifications/tools/list_changed")),
        "expected notifications/tools/list_changed, got: {:?}",
        client.notifications
    );

    // The session is fully usable after recovery.
    if allow {
        assert_eq!(client.tool_call(4, "again"), "call 4: again");
    }

    // Clean shutdown on client disconnect.
    drop(client.stdin);
    let status = client.child.wait().expect("wait for proxy exit");
    assert!(status.success(), "proxy exited with {status}");

    let _ = std::fs::remove_dir_all(&dir);
}
