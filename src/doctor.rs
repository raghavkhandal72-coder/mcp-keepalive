//! `doctor` subcommand: step-by-step self-diagnosis of an MCP
//! server before you wire it into a client.
//!
//! ```text
//! mcp-keepalive doctor -- npx -y @modelcontextprotocol/server-filesystem /path
//! mcp-keepalive doctor --http https://example.com/mcp
//! ```
//!
//! Unlike `--check` (one-line healthy/not), doctor runs each stage
//! separately — command resolution, spawn, `initialize` handshake
//! latency, `tools/list`, `ping`, clean shutdown — and reports
//! PASS / WARN / FAIL per step with a concrete fix hint, so a broken
//! setup tells you *where* it broke instead of just failing. Exit
//! code 0 when nothing FAILs (warnings allowed), 1 otherwise.
//! `--json` emits the same report machine-readably for CI.
//!
//! Doctor is a human/CI diagnostic, not proxy mode: the report goes
//! to stdout and no client is attached.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::supervisor;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Pass,
    Warn,
    Fail,
    Skip,
}

impl Status {
    fn label(self) -> &'static str {
        match self {
            Status::Pass => "PASS",
            Status::Warn => "WARN",
            Status::Fail => "FAIL",
            Status::Skip => "SKIP",
        }
    }
    fn icon(self) -> &'static str {
        match self {
            Status::Pass => "✓",
            Status::Warn => "⚠",
            Status::Fail => "✗",
            Status::Skip => "–",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Step {
    pub name: String,
    pub status: Status,
    pub detail: String,
    pub hint: Option<String>,
    pub latency_ms: Option<u128>,
}

impl Step {
    fn new(name: &str, status: Status, detail: impl Into<String>) -> Self {
        Step {
            name: name.to_string(),
            status,
            detail: detail.into(),
            hint: None,
            latency_ms: None,
        }
    }
    fn hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }
    fn latency(mut self, started: Instant) -> Self {
        self.latency_ms = Some(started.elapsed().as_millis());
        self
    }
}

#[derive(Debug, Default)]
pub struct DoctorReport {
    pub target: String,
    pub steps: Vec<Step>,
    /// Last stderr lines from the server (stdio mode), for context.
    pub stderr_tail: Vec<String>,
}

impl DoctorReport {
    pub fn failed(&self) -> bool {
        self.steps.iter().any(|s| s.status == Status::Fail)
    }

    fn counts(&self) -> (usize, usize, usize) {
        let count = |status: Status| self.steps.iter().filter(|s| s.status == status).count();
        (
            count(Status::Pass),
            count(Status::Warn),
            count(Status::Fail),
        )
    }

    pub fn render(&self) -> String {
        let mut out = String::new();
        out.push_str("🩺 mcp-keepalive doctor\n");
        out.push_str(&format!("   target: {}\n\n", self.target));
        for step in &self.steps {
            let latency = step
                .latency_ms
                .map(|ms| format!(" ({ms} ms)"))
                .unwrap_or_default();
            out.push_str(&format!(
                "  {} [{}] {:<22} {}{}\n",
                step.status.icon(),
                step.status.label(),
                step.name,
                step.detail,
                latency
            ));
            if let Some(hint) = &step.hint {
                out.push_str(&format!("       ↳ fix: {hint}\n"));
            }
        }
        if !self.stderr_tail.is_empty() && self.failed() {
            out.push_str("\n  server stderr (last lines):\n");
            for line in &self.stderr_tail {
                out.push_str(&format!("    | {line}\n"));
            }
        }
        let (pass, warn, fail) = self.counts();
        out.push_str(&format!(
            "\n  {pass} passed, {warn} warning(s), {fail} failed\n"
        ));
        if fail == 0 {
            out.push_str(
                "  ✓ healthy — thank you for connecting 🙏 wrap it with: mcp-keepalive -- <command>\n",
            );
        } else {
            out.push_str("  ✗ not healthy yet — fix the FAIL step(s) above and re-run doctor\n");
        }
        out
    }

    pub fn to_json(&self) -> Value {
        let (pass, warn, fail) = self.counts();
        json!({
            "target": self.target,
            "healthy": fail == 0,
            "summary": {"passed": pass, "warnings": warn, "failed": fail},
            "steps": self.steps.iter().map(|s| json!({
                "name": s.name,
                "status": s.status.label().to_lowercase(),
                "detail": s.detail,
                "hint": s.hint,
                "latency_ms": s.latency_ms,
            })).collect::<Vec<_>>(),
            "stderr_tail": self.stderr_tail,
        })
    }
}

pub struct DoctorOptions {
    pub timeout: Duration,
    pub shutdown_timeout: Duration,
}

/// Resolve a program name the way the OS would: paths containing a
/// separator are checked directly, bare names are searched on PATH
/// (with PATHEXT extensions on Windows).
pub fn resolve_program(program: &str) -> Option<PathBuf> {
    let path = Path::new(program);
    if program.contains('/') || program.contains('\\') {
        return is_executable(path).then(|| path.to_path_buf());
    }
    let path_var = std::env::var_os("PATH")?;
    let extensions: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".EXE;.CMD;.BAT".to_string())
            .split(';')
            .map(|e| e.to_lowercase())
            .collect()
    } else {
        vec![String::new()]
    };
    for dir in std::env::split_paths(&path_var) {
        for ext in &extensions {
            let candidate = dir.join(format!("{program}{ext}"));
            if is_executable(&candidate) {
                return Some(candidate);
            }
        }
        // Windows also tries the bare name (e.g. a shim without ext).
        let bare = dir.join(program);
        if is_executable(&bare) {
            return Some(bare);
        }
    }
    None
}

fn is_executable(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        true
    }
}

pub(crate) fn initialize_request(id: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "mcp-keepalive-doctor", "version": env!("CARGO_PKG_VERSION")}
        }
    })
}

/// Diagnose a stdio server command.
pub async fn run_doctor_stdio(
    command: &[String],
    env: &[(String, String)],
    opts: &DoctorOptions,
) -> DoctorReport {
    let mut report = DoctorReport {
        target: command.join(" "),
        ..Default::default()
    };
    let Some(program) = command.first() else {
        report.steps.push(
            Step::new("command", Status::Fail, "no command given")
                .hint("usage: mcp-keepalive doctor -- <server command...>"),
        );
        return report;
    };

    // 1. Command resolution.
    match resolve_program(program) {
        Some(path) => report.steps.push(Step::new(
            "command on PATH",
            Status::Pass,
            path.display().to_string(),
        )),
        None => {
            report.steps.push(
                Step::new(
                    "command on PATH",
                    Status::Fail,
                    format!("`{program}` not found or not executable"),
                )
                .hint(format!(
                    "install `{program}`, fix the spelling, or pass an absolute path; \
                     check with `which {program}` (Windows: `where {program}`)"
                )),
            );
            for name in [
                "spawn",
                "initialize",
                "tools/list",
                "ping",
                "clean shutdown",
            ] {
                report
                    .steps
                    .push(Step::new(name, Status::Skip, "command not resolved"));
            }
            return report;
        }
    }

    // 2. Spawn.
    let started = Instant::now();
    let mut process = match supervisor::spawn_upstream(command, env) {
        Ok(process) => {
            let pid = process
                .child
                .id()
                .map(|p| p.to_string())
                .unwrap_or_default();
            report
                .steps
                .push(Step::new("spawn", Status::Pass, format!("pid {pid}")).latency(started));
            process
        }
        Err(err) => {
            report.steps.push(
                Step::new("spawn", Status::Fail, format!("{err:#}"))
                    .hint("the command resolved but could not start — check file permissions and that any interpreter it needs (node/python) is installed"),
            );
            return report;
        }
    };

    // Capture stderr tail for the report instead of losing it.
    let tail: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
    {
        let tail = tail.clone();
        let mut lines = BufReader::new(process.stderr).lines();
        tokio::spawn(async move {
            while let Ok(Some(line)) = lines.next_line().await {
                let mut tail = tail.lock().unwrap();
                if tail.len() >= 5 {
                    tail.pop_front();
                }
                tail.push_back(line);
            }
        });
    }

    let mut lines = BufReader::new(&mut process.stdout).lines();
    let mut noise_lines = 0usize;

    // 3. Initialize handshake + latency.
    let started = Instant::now();
    let init = async {
        write_line(
            &mut process.stdin,
            &initialize_request("__mcp_keepalive_doctor__"),
        )
        .await?;
        read_response(
            &mut lines,
            "__mcp_keepalive_doctor__",
            opts.timeout,
            &mut noise_lines,
        )
        .await
    }
    .await;
    let mut handshake_ok = false;
    match init {
        Ok(response) => {
            if let Some(error) = response.get("error") {
                report.steps.push(
                    Step::new("initialize", Status::Fail, format!("rejected: {error}"))
                        .hint("the server answered but refused initialize — check its required env vars/args and its stderr below")
                        .latency(started),
                );
            } else {
                handshake_ok = true;
                let result = response.get("result").cloned().unwrap_or(Value::Null);
                let info = result.get("serverInfo").cloned().unwrap_or(Value::Null);
                let name = info
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("<unnamed>");
                let version = info.get("version").and_then(Value::as_str).unwrap_or("?");
                let protocol = result
                    .get("protocolVersion")
                    .and_then(Value::as_str)
                    .unwrap_or("?");
                report.steps.push(
                    Step::new(
                        "initialize",
                        Status::Pass,
                        format!("{name} v{version} (protocol {protocol})"),
                    )
                    .latency(started),
                );
                let _ = write_line(
                    &mut process.stdin,
                    &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
                )
                .await;
            }
        }
        Err(err) => {
            report.steps.push(
                Step::new("initialize", Status::Fail, format!("{err:#}"))
                    .hint("no MCP handshake — is this really an MCP stdio server? It must read JSON-RPC lines on stdin and answer on stdout; banners/logs belong on stderr")
                    .latency(started),
            );
        }
    }

    if noise_lines > 0 {
        report.steps.push(
            Step::new(
                "stdout purity",
                Status::Warn,
                format!("{noise_lines} non-JSON line(s) on stdout before the handshake reply"),
            )
            .hint("MCP stdio stdout must carry only JSON-RPC; move banners/logs to stderr or strict clients will break"),
        );
    }

    // 4/5. tools/list + ping (only meaningful after a handshake).
    if handshake_ok {
        let started = Instant::now();
        let tools = async {
            write_line(
                &mut process.stdin,
                &json!({"jsonrpc": "2.0", "id": "__doctor_tools__", "method": "tools/list"}),
            )
            .await?;
            read_response(
                &mut lines,
                "__doctor_tools__",
                opts.timeout,
                &mut noise_lines,
            )
            .await
        }
        .await;
        match tools {
            Ok(response) => match response.pointer("/result/tools").and_then(Value::as_array) {
                Some(tools) => {
                    let names: Vec<&str> = tools
                        .iter()
                        .filter_map(|t| t.get("name").and_then(Value::as_str))
                        .take(5)
                        .collect();
                    let suffix = if tools.len() > names.len() { ", …" } else { "" };
                    report.steps.push(
                        Step::new(
                            "tools/list",
                            Status::Pass,
                            format!("{} tool(s): {}{}", tools.len(), names.join(", "), suffix),
                        )
                        .latency(started),
                    );
                }
                None => report.steps.push(
                    Step::new(
                        "tools/list",
                        Status::Fail,
                        format!(
                            "no tools array in reply: {}",
                            response.get("error").cloned().unwrap_or(Value::Null)
                        ),
                    )
                    .hint("initialize worked but tools/list did not — the server may need auth/session setup, or it is not a tools server")
                    .latency(started),
                ),
            },
            Err(err) => report.steps.push(
                Step::new("tools/list", Status::Fail, format!("{err:#}"))
                    .hint("tools/list went unanswered — check server logs/stderr below")
                    .latency(started),
            ),
        }

        let started = Instant::now();
        let ping = async {
            write_line(
                &mut process.stdin,
                &json!({"jsonrpc": "2.0", "id": "__doctor_ping__", "method": "ping"}),
            )
            .await?;
            read_response(
                &mut lines,
                "__doctor_ping__",
                opts.timeout,
                &mut noise_lines,
            )
            .await
        }
        .await;
        match ping {
            Ok(response) if response.get("error").is_none() => {
                report
                    .steps
                    .push(Step::new("ping", Status::Pass, "pong").latency(started));
            }
            Ok(response) => report.steps.push(
                Step::new(
                    "ping",
                    Status::Warn,
                    format!(
                        "ping rejected: {}",
                        response.get("error").cloned().unwrap_or(Value::Null)
                    ),
                )
                .hint("optional in practice, but mcp-keepalive heartbeat uses ping — a server that rejects it may be restarted by the heartbeat; consider --heartbeat-ms 0")
                .latency(started),
            ),
            Err(err) => report.steps.push(
                Step::new("ping", Status::Warn, format!("{err:#}"))
                    .hint("heartbeat ping would fail against this server; consider --heartbeat-ms 0")
                    .latency(started),
            ),
        }
    } else {
        for name in ["tools/list", "ping"] {
            report
                .steps
                .push(Step::new(name, Status::Skip, "no handshake"));
        }
    }

    // 6. Clean shutdown: close stdin, expect the server to exit.
    let started = Instant::now();
    drop(lines);
    drop(process.stdin);
    match tokio::time::timeout(opts.shutdown_timeout, process.child.wait()).await {
        Ok(Ok(status)) => report.steps.push(
            Step::new(
                "clean shutdown",
                Status::Pass,
                format!("exited on stdin close ({status})"),
            )
            .latency(started),
        ),
        Ok(Err(err)) => report.steps.push(
            Step::new(
                "clean shutdown",
                Status::Warn,
                format!("wait failed: {err}"),
            )
            .latency(started),
        ),
        Err(_) => {
            supervisor::shutdown_child(&mut process.child).await;
            report.steps.push(
                Step::new(
                    "clean shutdown",
                    Status::Fail,
                    format!(
                        "still running {} ms after stdin closed (killed)",
                        opts.shutdown_timeout.as_millis()
                    ),
                )
                .hint("a well-behaved MCP stdio server exits when stdin closes; this one will be force-killed on client disconnect")
                .latency(started),
            );
        }
    }

    // Give the stderr drain a moment to collect the final lines.
    tokio::time::sleep(Duration::from_millis(50)).await;
    report.stderr_tail = tail.lock().unwrap().iter().cloned().collect();
    report
}

pub(crate) async fn write_line(
    stdin: &mut tokio::process::ChildStdin,
    message: &Value,
) -> Result<()> {
    stdin.write_all(format!("{message}\n").as_bytes()).await?;
    stdin.flush().await?;
    Ok(())
}

pub(crate) async fn read_response(
    lines: &mut tokio::io::Lines<BufReader<&mut tokio::process::ChildStdout>>,
    id: &str,
    timeout: Duration,
    noise_lines: &mut usize,
) -> Result<Value> {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            anyhow::bail!("timed out after {} ms", timeout.as_millis());
        }
        let line = tokio::time::timeout(remaining, lines.next_line())
            .await
            .map_err(|_| anyhow::anyhow!("timed out after {} ms", timeout.as_millis()))??
            .ok_or_else(|| {
                anyhow::anyhow!("server closed stdout before answering (crashed or exited)")
            })?;
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(&line) {
            Ok(message) => {
                if message.get("id").and_then(Value::as_str) == Some(id) {
                    return Ok(message);
                }
            }
            Err(_) => *noise_lines += 1,
        }
    }
}

/// Diagnose a Streamable HTTP MCP endpoint.
pub async fn run_doctor_http(
    url: &str,
    headers: &[(String, String)],
    opts: &DoctorOptions,
) -> DoctorReport {
    let mut report = DoctorReport {
        target: url.to_string(),
        ..Default::default()
    };
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        report.steps.push(
            Step::new("url", Status::Fail, "not an http(s) URL")
                .hint("usage: mcp-keepalive doctor --http https://example.com/mcp"),
        );
        return report;
    }
    report
        .steps
        .push(Step::new("url", Status::Pass, url.to_string()));

    let client = match reqwest::Client::builder().timeout(opts.timeout).build() {
        Ok(client) => client,
        Err(err) => {
            report
                .steps
                .push(Step::new("http client", Status::Fail, format!("{err}")));
            return report;
        }
    };
    let mut session_id: Option<String> = None;
    let mut protocol_version: Option<String> = None;

    let post = |message: Value, session_id: Option<String>, protocol_version: Option<String>| {
        let client = client.clone();
        let url = url.to_string();
        let headers = headers.to_vec();
        async move {
            let mut builder = client
                .post(&url)
                .header("Accept", "application/json, text/event-stream")
                .header("Content-Type", "application/json");
            if let Some(id) = &session_id {
                builder = builder.header("Mcp-Session-Id", id);
            }
            if let Some(version) = &protocol_version {
                builder = builder.header("MCP-Protocol-Version", version);
            }
            for (name, value) in &headers {
                builder = builder.header(name, value);
            }
            let response = builder.json(&message).send().await?;
            let status = response.status();
            let new_session = response
                .headers()
                .get("mcp-session-id")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            let body = response.text().await.unwrap_or_default();
            Ok::<_, reqwest::Error>((status, new_session, body))
        }
    };

    // Initialize.
    let started = Instant::now();
    let mut handshake_ok = false;
    match post(initialize_request("__mcp_keepalive_doctor__"), None, None).await {
        Ok((status, new_session, body)) => {
            session_id = new_session;
            match parse_http_message(&body, "__mcp_keepalive_doctor__") {
                Some(response) if response.get("error").is_none() => {
                    handshake_ok = true;
                    let result = response.get("result").cloned().unwrap_or(Value::Null);
                    let info = result.get("serverInfo").cloned().unwrap_or(Value::Null);
                    protocol_version = result
                        .get("protocolVersion")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    let session_note = if session_id.is_some() {
                        ", session id issued"
                    } else {
                        ", stateless (no session id)"
                    };
                    report.steps.push(
                        Step::new(
                            "initialize",
                            Status::Pass,
                            format!(
                                "{} v{} (protocol {}, HTTP {}{})",
                                info.get("name").and_then(Value::as_str).unwrap_or("<unnamed>"),
                                info.get("version").and_then(Value::as_str).unwrap_or("?"),
                                protocol_version.as_deref().unwrap_or("?"),
                                status.as_u16(),
                                session_note
                            ),
                        )
                        .latency(started),
                    );
                    let _ = post(
                        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
                        session_id.clone(),
                        protocol_version.clone(),
                    )
                    .await;
                }
                Some(response) => report.steps.push(
                    Step::new(
                        "initialize",
                        Status::Fail,
                        format!(
                            "rejected (HTTP {}): {}",
                            status.as_u16(),
                            response.get("error").cloned().unwrap_or(Value::Null)
                        ),
                    )
                    .hint("check auth headers (--http-header \"Authorization: Bearer …\") and that this URL is the MCP endpoint, not a web page")
                    .latency(started),
                ),
                None => report.steps.push(
                    Step::new(
                        "initialize",
                        Status::Fail,
                        format!("HTTP {} with no JSON-RPC reply", status.as_u16()),
                    )
                    .hint("the endpoint answered HTTP but not MCP — wrong path? Streamable HTTP MCP usually lives at /mcp")
                    .latency(started),
                ),
            }
        }
        Err(err) => report.steps.push(
            Step::new("initialize", Status::Fail, format!("request failed: {err}"))
                .hint("unreachable — check the URL, DNS/TLS, and that the server is running")
                .latency(started),
        ),
    }

    if handshake_ok {
        for (name, id, method) in [
            ("tools/list", "__doctor_tools__", "tools/list"),
            ("ping", "__doctor_ping__", "ping"),
        ] {
            let started = Instant::now();
            let request = json!({"jsonrpc": "2.0", "id": id, "method": method});
            match post(request, session_id.clone(), protocol_version.clone()).await {
                Ok((status, _, body)) => match parse_http_message(&body, id) {
                    Some(response) if name == "tools/list" => {
                        match response.pointer("/result/tools").and_then(Value::as_array) {
                            Some(tools) => report.steps.push(
                                Step::new(name, Status::Pass, format!("{} tool(s)", tools.len()))
                                    .latency(started),
                            ),
                            None => report.steps.push(
                                Step::new(
                                    name,
                                    Status::Fail,
                                    format!(
                                        "no tools array (HTTP {}): {}",
                                        status.as_u16(),
                                        response.get("error").cloned().unwrap_or(Value::Null)
                                    ),
                                )
                                .latency(started),
                            ),
                        }
                    }
                    Some(response) if response.get("error").is_none() => report
                        .steps
                        .push(Step::new(name, Status::Pass, "pong").latency(started)),
                    Some(response) => report.steps.push(
                        Step::new(
                            name,
                            Status::Warn,
                            format!(
                                "rejected: {}",
                                response.get("error").cloned().unwrap_or(Value::Null)
                            ),
                        )
                        .hint("heartbeat ping would fail against this server; consider --heartbeat-ms 0")
                        .latency(started),
                    ),
                    None => report.steps.push(
                        Step::new(
                            name,
                            Status::Fail,
                            format!("HTTP {} with no JSON-RPC reply", status.as_u16()),
                        )
                        .latency(started),
                    ),
                },
                Err(err) => report.steps.push(
                    Step::new(name, Status::Fail, format!("request failed: {err}"))
                        .latency(started),
                ),
            }
        }
    } else {
        for name in ["tools/list", "ping"] {
            report
                .steps
                .push(Step::new(name, Status::Skip, "no handshake"));
        }
    }

    // Clean shutdown: DELETE the session if one was issued.
    let started = Instant::now();
    match &session_id {
        Some(id) => {
            let mut builder = client.delete(url).header("Mcp-Session-Id", id);
            for (name, value) in headers {
                builder = builder.header(name, value);
            }
            match builder.send().await {
                Ok(response) if response.status().is_success() => report.steps.push(
                    Step::new(
                        "clean shutdown",
                        Status::Pass,
                        format!("session DELETE accepted (HTTP {})", response.status().as_u16()),
                    )
                    .latency(started),
                ),
                Ok(response) => report.steps.push(
                    Step::new(
                        "clean shutdown",
                        Status::Warn,
                        format!("session DELETE answered HTTP {}", response.status().as_u16()),
                    )
                    .hint("server does not support session termination; sessions will expire server-side instead")
                    .latency(started),
                ),
                Err(err) => report.steps.push(
                    Step::new("clean shutdown", Status::Warn, format!("DELETE failed: {err}"))
                        .latency(started),
                ),
            }
        }
        None => report.steps.push(Step::new(
            "clean shutdown",
            Status::Pass,
            "stateless endpoint, nothing to terminate",
        )),
    }
    report
}

/// Extract the JSON-RPC message with `id` from an HTTP body that is
/// either plain JSON or an SSE stream (`data:` lines).
pub(crate) fn parse_http_message(body: &str, id: &str) -> Option<Value> {
    if let Ok(value) = serde_json::from_str::<Value>(body.trim()) {
        if value.get("id").and_then(Value::as_str) == Some(id) {
            return Some(value);
        }
    }
    for line in body.lines() {
        if let Some(data) = line.strip_prefix("data:") {
            if let Ok(value) = serde_json::from_str::<Value>(data.trim()) {
                if value.get("id").and_then(Value::as_str) == Some(id) {
                    return Some(value);
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_program_finds_path_and_rejects_missing() {
        // `sh` exists on every unix CI; on Windows PATH lookup of a
        // nonsense name must still miss.
        #[cfg(unix)]
        assert!(resolve_program("sh").is_some());
        assert!(resolve_program("mcp-keepalive-definitely-not-a-real-command-xyz").is_none());
        assert!(resolve_program("/definitely/not/here/server").is_none());
    }

    #[test]
    fn report_render_and_json_agree() {
        let mut report = DoctorReport {
            target: "python3 server.py".into(),
            ..Default::default()
        };
        report
            .steps
            .push(Step::new("initialize", Status::Pass, "fake v1"));
        report
            .steps
            .push(Step::new("ping", Status::Warn, "rejected").hint("consider --heartbeat-ms 0"));
        assert!(!report.failed());
        let text = report.render();
        assert!(text.contains("[PASS] initialize"), "{text}");
        assert!(text.contains("1 passed, 1 warning(s), 0 failed"), "{text}");
        let json = report.to_json();
        assert_eq!(json["healthy"], true);
        assert_eq!(json["steps"][1]["status"], "warn");

        report
            .steps
            .push(Step::new("tools/list", Status::Fail, "boom"));
        assert!(report.failed());
        assert_eq!(report.to_json()["healthy"], false);
    }

    #[test]
    fn parse_http_message_handles_json_and_sse() {
        let json = r#"{"jsonrpc":"2.0","id":"x","result":{}}"#;
        assert!(parse_http_message(json, "x").is_some());
        let sse = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":\"x\",\"result\":{}}\n\n";
        assert!(parse_http_message(sse, "x").is_some());
        assert!(parse_http_message(sse, "other").is_none());
        assert!(parse_http_message("<html>hi</html>", "x").is_none());
    }
}
