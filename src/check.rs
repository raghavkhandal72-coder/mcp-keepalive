//! `--check` mode: spawn the upstream once, run a real MCP
//! `initialize` handshake plus `tools/list`, print a short report,
//! and exit 0/1. Use it in CI or before wiring a server into a
//! client config to prove the command actually speaks MCP.

use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::supervisor;

pub struct CheckReport {
    pub server_name: String,
    pub server_version: String,
    pub protocol_version: String,
    pub tool_count: Option<usize>,
    pub elapsed: Duration,
}

impl CheckReport {
    pub fn render(&self, command: &[String]) -> String {
        let tools = match self.tool_count {
            Some(n) => format!("{n} tool(s)"),
            None => "tools/list not answered".to_string(),
        };
        format!(
            "✓ MCP server OK: {} v{} (protocol {}, {})\n  command: {}\n  handshake+tools/list in {} ms",
            self.server_name,
            self.server_version,
            self.protocol_version,
            tools,
            command.join(" "),
            self.elapsed.as_millis()
        )
    }
}

/// Run the check. Returns Err (with a human-readable cause) if the
/// command cannot spawn, does not answer `initialize` in time, or
/// answers with a JSON-RPC error.
pub async fn run_check(
    command: &[String],
    env: &[(String, String)],
    timeout: Duration,
) -> Result<CheckReport> {
    let started = Instant::now();
    let mut process = supervisor::spawn_upstream(command, env)
        .context("check failed: could not spawn upstream command")?;

    // Drain stderr so a chatty server cannot block on a full pipe.
    let mut stderr_lines = BufReader::new(process.stderr).lines();
    tokio::spawn(async move {
        while let Ok(Some(line)) = stderr_lines.next_line().await {
            tracing::info!(target: "mcp_keepalive::upstream", "{line}");
        }
    });

    let result = handshake(&mut process.stdin, &mut process.stdout, timeout, started).await;
    supervisor::shutdown_child(&mut process.child).await;
    result
}

async fn handshake(
    stdin: &mut tokio::process::ChildStdin,
    stdout: &mut tokio::process::ChildStdout,
    timeout: Duration,
    started: Instant,
) -> Result<CheckReport> {
    let initialize = json!({
        "jsonrpc": "2.0",
        "id": "__mcp_keepalive_check__",
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "mcp-keepalive-check", "version": env!("CARGO_PKG_VERSION")}
        }
    });
    write_line(stdin, &initialize).await?;

    let mut lines = BufReader::new(stdout).lines();
    let response = read_response(&mut lines, "__mcp_keepalive_check__", timeout)
        .await
        .context("check failed: no initialize response")?;
    if let Some(error) = response.get("error") {
        bail!("check failed: initialize rejected: {error}");
    }
    let result = response.get("result").cloned().unwrap_or(Value::Null);
    let server_info = result.get("serverInfo").cloned().unwrap_or(Value::Null);

    write_line(
        stdin,
        &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    )
    .await?;

    // tools/list is best-effort: some servers need auth/session setup
    // first, and a good initialize already proves the command works.
    let tool_count = async {
        write_line(
            stdin,
            &json!({"jsonrpc": "2.0", "id": "__mcp_keepalive_check_tools__", "method": "tools/list"}),
        )
        .await
        .ok()?;
        let tools = read_response(&mut lines, "__mcp_keepalive_check_tools__", timeout)
            .await
            .ok()?;
        tools
            .pointer("/result/tools")?
            .as_array()
            .map(|tools| tools.len())
    }
    .await;

    Ok(CheckReport {
        server_name: server_info
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("<unnamed>")
            .to_string(),
        server_version: server_info
            .get("version")
            .and_then(Value::as_str)
            .unwrap_or("?")
            .to_string(),
        protocol_version: result
            .get("protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or("?")
            .to_string(),
        tool_count,
        elapsed: started.elapsed(),
    })
}

async fn write_line(stdin: &mut tokio::process::ChildStdin, message: &Value) -> Result<()> {
    stdin
        .write_all(format!("{message}\n").as_bytes())
        .await
        .context("check failed: writing to upstream stdin")?;
    stdin.flush().await?;
    Ok(())
}

/// Read lines until the response with `id` arrives (skipping
/// notifications and server-initiated requests), or time out.
async fn read_response(
    lines: &mut tokio::io::Lines<BufReader<&mut tokio::process::ChildStdout>>,
    id: &str,
    timeout: Duration,
) -> Result<Value> {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            bail!("timed out after {} ms", timeout.as_millis());
        }
        let line = tokio::time::timeout(remaining, lines.next_line())
            .await
            .map_err(|_| anyhow::anyhow!("timed out after {} ms", timeout.as_millis()))?
            .context("reading upstream stdout")?
            .context("upstream closed stdout before answering (crashed or exited)")?;
        if line.trim().is_empty() {
            continue;
        }
        let message: Value = match serde_json::from_str(&line) {
            Ok(message) => message,
            Err(_) => continue, // Banner/noise on stdout: keep looking.
        };
        if message.get("id").and_then(Value::as_str) == Some(id) {
            return Ok(message);
        }
    }
}
