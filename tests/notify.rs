//! Lifecycle notification tests: friendly stderr line, opt-in bell,
//! webhook delivery, and the invariant that stdout stays pure
//! JSON-RPC no matter what notifications are enabled.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

const MOCK_SERVER: &str = r#"
import json, os, sys
state_path = sys.argv[1]
def count():
    try:
        return int(open(state_path).read().strip() or "0")
    except FileNotFoundError:
        return 0
def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n"); sys.stdout.flush()
for line in sys.stdin:
    line = line.strip()
    if not line: continue
    msg = json.loads(line); method = msg.get("method"); msg_id = msg.get("id")
    if method == "initialize":
        send({"jsonrpc":"2.0","id":msg_id,"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"mock","version":"0.1.0"}}})
    elif method == "notifications/initialized":
        pass
    elif method == "ping":
        send({"jsonrpc":"2.0","id":msg_id,"result":{}})
    elif method == "tools/call":
        n = count() + 1
        open(state_path, "w").write(str(n))
        if n == 1:
            os._exit(1)  # crash mid-request, once
        text = msg.get("params", {}).get("arguments", {}).get("text", "")
        send({"jsonrpc":"2.0","id":msg_id,"result":{"content":[{"type":"text","text":f"call {n}: {text}"}]}})
    elif msg_id is not None:
        send({"jsonrpc":"2.0","id":msg_id,"error":{"code":-32601,"message":"nope"}})
"#;

fn temp_dir() -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "mcp-keepalive-notify-{}-{stamp}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct Proxy {
    child: Child,
    stdin: ChildStdin,
    messages: Receiver<Value>,
    stderr: Receiver<String>,
}

fn spawn(extra_args: &[&str]) -> (Proxy, PathBuf) {
    let dir = temp_dir();
    let script = dir.join("mock.py");
    let state = dir.join("count.txt");
    std::fs::write(&script, MOCK_SERVER).unwrap();
    let python = if cfg!(windows) { "python" } else { "python3" };
    let mut child = Command::new(env!("CARGO_BIN_EXE_mcp-keepalive"))
        .args(["--heartbeat-ms", "0", "--buffer-timeout-ms", "15000"])
        .args(extra_args)
        .args(["--replay-tool", "echo", "--", python])
        .arg(&script)
        .arg(&state)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn mcp-keepalive");
    let stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let stderr_pipe = child.stderr.take().unwrap();
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }
            // Stdout purity: every single line must be JSON-RPC.
            let value: Value = serde_json::from_str(&line)
                .unwrap_or_else(|_| panic!("non-JSON on stdout: {line:?}"));
            assert_eq!(value["jsonrpc"], json!("2.0"), "stdout line: {line}");
            if tx.send(value).is_err() {
                break;
            }
        }
    });
    let (etx, erx) = channel();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut pipe = stderr_pipe;
        let _ = pipe.read_to_end(&mut buf);
        let _ = etx.send(String::from_utf8_lossy(&buf).into_owned());
    });
    (
        Proxy {
            child,
            stdin,
            messages: rx,
            stderr: erx,
        },
        dir,
    )
}

impl Proxy {
    fn send(&mut self, message: &Value) {
        writeln!(self.stdin, "{message}").unwrap();
        self.stdin.flush().unwrap();
    }
    fn await_response(&mut self, id: i64) -> Value {
        loop {
            let message = self
                .messages
                .recv_timeout(Duration::from_secs(20))
                .unwrap_or_else(|_| panic!("timeout waiting for id={id}"));
            if message.get("method").is_some() {
                continue;
            }
            if message.get("id") == Some(&json!(id)) {
                return message;
            }
        }
    }
    fn handshake_and_crashy_call(&mut self) {
        self.send(
            &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2024-11-05","capabilities":{},
            "clientInfo":{"name":"notify-test","version":"0.1.0"}}}),
        );
        self.await_response(1);
        self.send(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        // First call crashes the upstream; replay after restart answers.
        self.send(&json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
            "params":{"name":"echo","arguments":{"text":"topsecret-text"}}}));
        let response = self.await_response(2);
        assert_eq!(
            response["result"]["content"][0]["text"],
            json!("call 2: topsecret-text")
        );
    }
    fn finish(mut self) -> String {
        drop(self.stdin);
        let status = self.child.wait().expect("wait proxy");
        assert!(status.success(), "proxy exited with {status}");
        self.stderr
            .recv_timeout(Duration::from_secs(5))
            .unwrap_or_default()
    }
}

/// Tiny webhook receiver: collects request bodies, replies 200.
fn webhook_server() -> (String, Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let tx = tx.clone();
            std::thread::spawn(move || {
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                // Read headers, then Content-Length body.
                let mut header_end = None;
                while header_end.is_none() {
                    match stream.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            raw.extend_from_slice(&buf[..n]);
                            header_end =
                                raw.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4);
                        }
                        Err(_) => break,
                    }
                }
                if let Some(start) = header_end {
                    let headers = String::from_utf8_lossy(&raw[..start]).into_owned();
                    let length: usize = headers
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|v| v.trim().parse().ok())
                        })
                        .unwrap_or(0);
                    while raw.len() < start + length {
                        match stream.read(&mut buf) {
                            Ok(0) => break,
                            Ok(n) => raw.extend_from_slice(&buf[..n]),
                            Err(_) => break,
                        }
                    }
                    let body = String::from_utf8_lossy(&raw[start..]).into_owned();
                    let _ = tx.send(body);
                }
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
            });
        }
    });
    (format!("http://127.0.0.1:{port}/hook"), rx)
}

#[test]
fn bell_webhook_and_thank_you_with_pure_stdout() {
    let (url, bodies) = webhook_server();
    let (mut proxy, dir) = spawn(&["--bell", "--notify-webhook", &url]);
    proxy.handshake_and_crashy_call();
    // Give fire-and-forget webhooks a moment to land.
    std::thread::sleep(Duration::from_millis(800));
    let stderr = proxy.finish();

    assert!(
        stderr.contains("connected — thank you for connecting"),
        "friendly line missing from stderr: {stderr}"
    );
    assert!(stderr.contains('\x07'), "bell missing from stderr");

    let mut events = Vec::new();
    while let Ok(body) = bodies.try_recv() {
        assert!(
            !body.contains("topsecret-text"),
            "webhook leaked tool arguments: {body}"
        );
        let value: Value = serde_json::from_str(&body).expect("webhook JSON");
        events.push(value["event"].as_str().unwrap_or("").to_string());
    }
    for expected in ["connected", "crashed", "restarted"] {
        assert!(
            events.iter().any(|e| e == expected),
            "webhook missing {expected}, got {events:?}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn quiet_suppresses_line_and_no_bell_by_default() {
    let (mut proxy, dir) = spawn(&["--quiet"]);
    proxy.handshake_and_crashy_call();
    let stderr = proxy.finish();
    assert!(
        !stderr.contains("thank you for connecting"),
        "--quiet still printed friendly line: {stderr}"
    );
    assert!(
        !stderr.contains('\x07'),
        "bell rang without --bell/--sound: {stderr:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn dead_webhook_does_not_break_proxy() {
    // Port 9 (discard) on loopback: connection refused, fast.
    let (mut proxy, dir) = spawn(&["--notify-webhook", "http://127.0.0.1:9/hook"]);
    proxy.handshake_and_crashy_call();
    let stderr = proxy.finish();
    assert!(stderr.contains("thank you for connecting"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn non_https_remote_webhook_is_rejected() {
    let output = Command::new(env!("CARGO_BIN_EXE_mcp-keepalive"))
        .args([
            "--notify-webhook",
            "http://hooks.example.com/x",
            "--",
            "true",
        ])
        .output()
        .expect("run proxy");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("https://"), "stderr: {stderr}");
    assert!(output.stdout.is_empty(), "stdout must stay clean");
}
