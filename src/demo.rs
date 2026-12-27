//! `mcp-keepalive demo` — self-contained crash/recovery demo.
//! Writes the bundled mock MCP server to a temp dir, runs it behind
//! this same binary as proxy, crashes it mid-request, and shows the
//! client still getting its response. Needs python3 on PATH.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{bail, Context, Result};

const MOCK: &str = include_str!("../examples/mock_mcp_server.py");

fn read_line(rx: &mpsc::Receiver<String>, what: &str) -> Result<String> {
    rx.recv_timeout(Duration::from_secs(20))
        .with_context(|| format!("timed out waiting for {what}"))
}

pub fn run() -> Result<()> {
    if Command::new("python3").arg("--version").output().is_err() {
        bail!("demo needs python3 on PATH (for the bundled mock MCP server)");
    }
    let dir = std::env::temp_dir().join(format!("mcp-keepalive-demo-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let mock = dir.join("mock_mcp_server.py");
    std::fs::write(&mock, MOCK)?;
    let counter = dir.join("counter");
    let exe = std::env::current_exe().context("locate own binary")?;
    println!("mcp-keepalive demo — mock server crashes on the 2nd tool call;");
    println!("watch the client still get its response (restart + replay).\n");
    let mut child: Child = Command::new(exe)
        .args(["--replay-tool", "counter", "--"])
        .arg("python3")
        .arg(&mock)
        .env("MOCK_COUNTER_FILE", &counter)
        .env("MOCK_CRASH_ON_CALL", "2")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .context("spawn proxy")?;
    let mut stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let send = |stdin: &mut std::process::ChildStdin, msg: &str| -> Result<()> {
        writeln!(stdin, "{msg}")?;
        stdin.flush()?;
        Ok(())
    };
    send(
        &mut stdin,
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"demo","version":"0"}}}"#,
    )?;
    println!("initialize -> {}", read_line(&rx, "initialize response")?);
    send(
        &mut stdin,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
    )?;
    for id in [2, 3] {
        send(
            &mut stdin,
            &format!(
                r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"counter","arguments":{{}}}}}}"#
            ),
        )?;
        // Skip server notifications (e.g. tools/list_changed after replay).
        loop {
            let line = read_line(&rx, "tools/call response")?;
            if line.contains(&format!("\"id\":{id}")) || line.contains(&format!("\"id\": {id}")) {
                println!("tools/call id={id} -> {line}");
                break;
            }
            println!("(notification) {line}");
        }
    }
    drop(stdin);
    let _ = child.kill();
    let _ = std::fs::remove_dir_all(&dir);
    println!("\nDemo OK: the 2nd call crashed the server; keepalive restarted it,");
    println!("replayed the handshake + request, and the client never noticed.");
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn mock_is_bundled() {
        assert!(super::MOCK.contains("MOCK_CRASH_ON_CALL"));
    }
}
