//! Streamable HTTP transport: mock MCP server over a real socket.
//! Covers initialize + session-id capture, SSE response parsing,
//! session loss (404) -> re-initialize -> request replay.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

/// Minimal mock Streamable HTTP MCP server. Sessions: first
/// initialize gets `sess-1`, which is then "terminated" — any
/// later request carrying it gets 404, forcing re-init (`sess-2`).
fn spawn_mock() -> (u16, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_clone = seen.clone();
    std::thread::spawn(move || {
        let mut initializes = 0;
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).is_err() {
                continue;
            }
            let mut content_length = 0usize;
            let mut session_id = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                    break;
                }
                let lower = line.to_lowercase();
                if let Some(v) = lower.strip_prefix("content-length:") {
                    content_length = v.trim().parse().unwrap_or(0);
                }
                if let Some(v) = lower.strip_prefix("mcp-session-id:") {
                    session_id = v.trim().to_owned();
                }
            }
            if request_line.starts_with("GET") {
                let _ = stream
                    .write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\n\r\n");
                continue;
            }
            if request_line.starts_with("DELETE") {
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
                continue;
            }
            let mut body = vec![0u8; content_length];
            let _ = reader.read_exact(&mut body);
            let message: Value = serde_json::from_slice(&body).unwrap_or(json!({}));
            let method = message["method"].as_str().unwrap_or("").to_owned();
            seen_clone
                .lock()
                .unwrap()
                .push(format!("{method} session={session_id}"));

            let respond = |stream: &mut std::net::TcpStream,
                           status: &str,
                           headers: &str,
                           body: &str| {
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
            };

            match method.as_str() {
                "initialize" => {
                    initializes += 1;
                    let sid = format!("sess-{initializes}");
                    let result = json!({
                        "jsonrpc": "2.0", "id": message["id"],
                        "result": {"protocolVersion": "2025-03-26", "capabilities": {},
                                   "serverInfo": {"name": "mock", "version": "0"}}
                    });
                    respond(
                        &mut stream,
                        "200 OK",
                        &format!("Content-Type: application/json\r\nMcp-Session-Id: {sid}\r\n"),
                        &result.to_string(),
                    );
                }
                "notifications/initialized" => {
                    respond(&mut stream, "202 Accepted", "", "");
                }
                "tools/call" => respond(&mut stream, "503 Unavailable", "", ""),
                "tools/list" if session_id == "sess-1" => {
                    // Session terminated server-side.
                    respond(&mut stream, "404 Not Found", "", "session terminated");
                }
                "tools/list" => {
                    // SSE response: a notification, then the result.
                    let notif = json!({"jsonrpc":"2.0","method":"notifications/progress",
                                       "params":{"progressToken":1,"progress":1}});
                    let result = json!({"jsonrpc":"2.0","id":message["id"],
                                        "result":{"tools":[{"name":"echo"}]}});
                    let body = format!("event: message\ndata: {notif}\n\ndata: {result}\n\n");
                    respond(
                        &mut stream,
                        "200 OK",
                        "Content-Type: text/event-stream\r\n",
                        &body,
                    );
                }
                _ => respond(&mut stream, "400 Bad Request", "", "unknown method"),
            }
        }
    });
    (port, seen)
}

fn read_until(child: &mut Child, needle: &str) -> Vec<Value> {
    let stdout = child.stdout.as_mut().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut messages = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {needle}; got {messages:?}"
        );
        let mut line = String::new();
        let n = reader.read_line(&mut line).unwrap();
        assert!(n > 0, "proxy stdout closed; got {messages:?}");
        if line.trim().is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(&line).unwrap();
        let matched = line.contains(needle);
        messages.push(value);
        if matched {
            return messages;
        }
    }
}

#[test]
fn http_session_loss_reinitializes_and_replays() {
    let (port, seen) = spawn_mock();
    let mut child = Command::new(env!("CARGO_BIN_EXE_mcp-keepalive"))
        .args([
            "--http",
            &format!("http://127.0.0.1:{port}/mcp"),
            "--heartbeat-ms",
            "0",
            "--buffer-timeout-ms",
            "10000",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let send = |stdin: &mut std::process::ChildStdin, msg: Value| {
        writeln!(stdin, "{msg}").unwrap();
        stdin.flush().unwrap();
    };

    send(
        &mut stdin,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize",
        "params":{"protocolVersion":"2025-03-26","capabilities":{},
                  "clientInfo":{"name":"test","version":"0"}}}),
    );
    let msgs = read_until(&mut child, "\"id\":1");
    assert_eq!(msgs[0]["result"]["serverInfo"]["name"], "mock");

    send(
        &mut stdin,
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
    );
    // sess-1 is terminated: this must 404, re-init as sess-2, replay,
    // and still answer id=2 (with the SSE progress notification first).
    send(
        &mut stdin,
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
    );
    let msgs = read_until(&mut child, "\"id\":2");
    assert!(
        msgs.iter().any(|m| m["method"] == "notifications/progress"),
        "SSE notification forwarded: {msgs:?}"
    );
    let result = msgs.iter().find(|m| m["id"] == 2).unwrap();
    assert_eq!(result["result"]["tools"][0]["name"], "echo");

    send(
        &mut stdin,
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"charge"}}),
    );
    let msgs = read_until(&mut child, "\"id\":3");
    assert_eq!(msgs.last().unwrap()["error"]["code"], -32004);
    assert_eq!(
        seen.lock()
            .unwrap()
            .iter()
            .filter(|s| s.starts_with("tools/call"))
            .count(),
        1
    );
    drop(stdin);
    let _ = child.wait();

    let seen = seen.lock().unwrap().clone();
    assert_eq!(
        seen.iter().filter(|s| s.starts_with("initialize")).count(),
        2,
        "initial + re-initialize: {seen:?}"
    );
    assert!(
        seen.iter().any(|s| s == "tools/list session=sess-2"),
        "replayed on fresh session: {seen:?}"
    );
}
