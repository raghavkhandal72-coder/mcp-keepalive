//! Streamable HTTP transport mode (`--http <url>`).
//!
//! The client side is unchanged: newline-delimited JSON-RPC on
//! stdin/stdout, stdout reserved for protocol traffic. The upstream
//! side speaks MCP Streamable HTTP: each client message is an HTTP
//! POST (`Accept: application/json, text/event-stream`), responses
//! arrive as plain JSON or an SSE stream, and the server-assigned
//! `Mcp-Session-Id` is preserved across requests.
//!
//! Keepalive semantics, adapted honestly to a remote server we do
//! not own: there is no process to restart, so "restart" becomes
//! reconnect + session re-initialization. On connection failure,
//! 5xx, or session loss (HTTP 404 for a known session id, per the
//! MCP spec), the proxy backs off, replays the cached `initialize`
//! handshake to obtain a fresh session, sends
//! `notifications/initialized`, then replays the eligible request that
//! failed. Tool calls require explicit opt-in. Replay is at-least-once, exactly like stdio mode: a
//! request the server processed but whose response was lost may
//! execute twice. A request that cannot reach the server within
//! `--buffer-timeout-ms` is answered with a JSON-RPC error instead
//! of hanging the client forever; a request the server is actively
//! processing has no such deadline.
//!
//! A background GET stream (`Accept: text/event-stream`) forwards
//! server-initiated notifications/requests when the server offers
//! one; servers answering 405 simply do not, and that is fine.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use futures_util::StreamExt;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, Mutex};
use tracing::{info, warn};

use crate::jsonrpc;
use crate::notify::{Notifier, NotifyConfig, NotifyEvent};
use crate::record::{Direction, Recorder};
use crate::rehydrator::Rehydrator;
use crate::stats::Stats;
use crate::supervisor::Backoff;

#[derive(Debug, Clone)]
pub struct HttpConfig {
    pub url: String,
    /// Extra headers sent on every request (e.g. Authorization).
    pub headers: Vec<(String, String)>,
    pub max_retries: u32,
    pub heartbeat_ms: u64,
    pub buffer_timeout_ms: u64,
    pub jitter_ms: u64,
    pub replay_tools: Vec<String>,
    pub stats_file: Option<PathBuf>,
    pub record_file: Option<PathBuf>,
    /// Opt-in bell/chime/webhook lifecycle notifications.
    pub notify: NotifyConfig,
}

#[derive(Default)]
struct Session {
    session_id: Option<String>,
    protocol_version: Option<String>,
    established: bool,
    generation: u64,
    rehydrator: Rehydrator,
    /// Serializes re-initialization so concurrent failures share
    /// one fresh session instead of stampeding the server.
    reinit_lock: Arc<Mutex<()>>,
}

struct Shared {
    config: HttpConfig,
    notifier: Notifier,
    client: reqwest::Client,
    session: Mutex<Session>,
    stats: Mutex<Stats>,
    recorder: Mutex<Option<Recorder>>,
    out_tx: mpsc::Sender<Value>,
}

impl Shared {
    async fn record_message(&self, dir: Direction, message: &Value) {
        let generation = self.session.lock().await.generation;
        if let Some(recorder) = &mut *self.recorder.lock().await {
            recorder.message(dir, generation, message);
        }
    }

    async fn record_event(&self, event: &str, details: Value) {
        let generation = self.session.lock().await.generation;
        if let Some(recorder) = &mut *self.recorder.lock().await {
            recorder.event(event, generation, details);
        }
    }

    async fn write_stats(&self, state: &str) {
        if let Some(path) = &self.config.stats_file {
            let generation = self.session.lock().await.generation;
            let mut stats = self.stats.lock().await;
            if let Err(err) = stats.write_to(path, state, generation) {
                warn!(error = %err, "failed to write stats file");
            }
        }
    }

    async fn send_client(&self, message: Value) {
        self.record_message(Direction::ProxyToClient, &message)
            .await;
        if jsonrpc::is_response(&message) {
            self.stats.lock().await.responses_forwarded += 1;
        }
        let _ = self.out_tx.send(message).await;
    }

    fn request_builder(&self, session: &Session) -> reqwest::RequestBuilder {
        let mut builder = self
            .client
            .post(&self.config.url)
            .header("Accept", "application/json, text/event-stream")
            .header("Content-Type", "application/json");
        if let Some(id) = &session.session_id {
            builder = builder.header("Mcp-Session-Id", id);
        }
        if let Some(version) = &session.protocol_version {
            builder = builder.header("MCP-Protocol-Version", version);
        }
        for (name, value) in &self.config.headers {
            builder = builder.header(name, value);
        }
        builder
    }
}

/// Outcome of one POST attempt.
enum PostOutcome {
    /// Messages received (JSON body or SSE events), in order.
    Messages(Vec<Value>),
    /// 202 Accepted (notification) — nothing to forward.
    Accepted,
    /// Session unknown/terminated (404 with a session id): re-init.
    SessionLost,
    /// Transient failure worth retrying after backoff.
    Retryable(String),
    /// Non-retryable HTTP error; surface to the client.
    Fatal(String),
}

async fn post_once(shared: &Shared, message: &Value) -> PostOutcome {
    let session_snapshot = {
        let session = shared.session.lock().await;
        Session {
            session_id: session.session_id.clone(),
            protocol_version: session.protocol_version.clone(),
            ..Default::default()
        }
    };
    let had_session = session_snapshot.session_id.is_some();
    let response = shared
        .request_builder(&session_snapshot)
        .json(message)
        .send()
        .await;
    let response = match response {
        Ok(response) => response,
        Err(err) => return PostOutcome::Retryable(format!("request failed: {err}")),
    };
    let status = response.status();
    // Capture a freshly assigned session id (initialize response).
    if let Some(id) = response
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
    {
        shared.session.lock().await.session_id = Some(id.to_owned());
    }
    if status.as_u16() == 202 {
        return PostOutcome::Accepted;
    }
    if status.as_u16() == 404 && had_session {
        return PostOutcome::SessionLost;
    }
    if status.is_server_error() || status.as_u16() == 429 {
        return PostOutcome::Retryable(format!("upstream HTTP {status}"));
    }
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return PostOutcome::Fatal(format!("upstream HTTP {status}: {}", body.trim()));
    }
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    if content_type.contains("text/event-stream") {
        let mut parser = SseParser::default();
        let mut messages = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(bytes) => {
                    for data in parser.feed(&String::from_utf8_lossy(&bytes)) {
                        if let Ok(value) = serde_json::from_str::<Value>(&data) {
                            messages.push(value);
                        }
                    }
                }
                Err(err) => {
                    // Stream died mid-response: if we already have
                    // the matching response, keep it; otherwise the
                    // caller retries (at-least-once).
                    if messages.iter().any(jsonrpc::is_response) {
                        return PostOutcome::Messages(messages);
                    }
                    return PostOutcome::Retryable(format!("SSE stream error: {err}"));
                }
            }
        }
        for data in parser.finish() {
            if let Ok(value) = serde_json::from_str::<Value>(&data) {
                messages.push(value);
            }
        }
        PostOutcome::Messages(messages)
    } else {
        match response.text().await {
            Ok(body) if body.trim().is_empty() => PostOutcome::Accepted,
            Ok(body) => match serde_json::from_str::<Value>(&body) {
                Ok(value) => PostOutcome::Messages(vec![value]),
                Err(err) => PostOutcome::Fatal(format!("invalid JSON from upstream: {err}")),
            },
            Err(err) => PostOutcome::Retryable(format!("reading response failed: {err}")),
        }
    }
}

/// Incremental SSE parser: feed text chunks, get complete `data:`
/// payloads (multi-line data joined with `\n`, comments ignored).
#[derive(Default)]
struct SseParser {
    buffer: String,
    data_lines: Vec<String>,
}

impl SseParser {
    fn feed(&mut self, chunk: &str) -> Vec<String> {
        self.buffer.push_str(chunk);
        let mut events = Vec::new();
        while let Some(pos) = self.buffer.find('\n') {
            let line: String = self.buffer.drain(..=pos).collect();
            let line = line.trim_end_matches(['\r', '\n']);
            if line.is_empty() {
                if !self.data_lines.is_empty() {
                    events.push(self.data_lines.join("\n"));
                    self.data_lines.clear();
                }
            } else if let Some(data) = line.strip_prefix("data:") {
                self.data_lines
                    .push(data.strip_prefix(' ').unwrap_or(data).to_owned());
            }
            // `event:`, `id:`, `retry:` and `:` comments are ignored:
            // MCP carries the JSON-RPC message in `data:` alone.
        }
        events
    }

    fn finish(&mut self) -> Vec<String> {
        let rest = std::mem::take(&mut self.buffer);
        let mut events = self.feed(&format!("{rest}\n\n"));
        if !self.data_lines.is_empty() {
            events.push(self.data_lines.join("\n"));
            self.data_lines.clear();
        }
        events
    }
}

/// Re-run the cached handshake to obtain a fresh session. Returns
/// false when there is no cached session or re-init failed.
async fn reinitialize(shared: &Arc<Shared>, stale_session: Option<String>) -> bool {
    let lock = shared.session.lock().await.reinit_lock.clone();
    let _guard = lock.lock().await;
    // Another task may have already refreshed the session.
    {
        let session = shared.session.lock().await;
        if session.session_id.is_some() && session.session_id != stale_session {
            return true;
        }
    }
    let (replay, generation) = {
        let mut session = shared.session.lock().await;
        session.generation += 1;
        let generation = session.generation;
        match session.rehydrator.replay_initialize(generation) {
            Some((replay, _key)) => {
                session.session_id = None;
                (replay, generation)
            }
            None => return false,
        }
    };
    info!(generation, "re-initializing HTTP MCP session");
    shared
        .record_event("restart", serde_json::json!({"url": shared.config.url}))
        .await;
    shared
        .record_message(Direction::ProxyToServer, &replay)
        .await;
    match post_once(shared, &replay).await {
        PostOutcome::Messages(messages) => {
            let ok = messages
                .iter()
                .any(|m| jsonrpc::is_response(m) && m.get("error").is_none());
            if !ok {
                warn!("upstream rejected replayed initialize");
                return false;
            }
            for message in &messages {
                shared
                    .record_message(Direction::ServerToProxy, message)
                    .await;
                capture_protocol_version(shared, message).await;
            }
            let initialized = shared
                .session
                .lock()
                .await
                .rehydrator
                .initialized_notification();
            shared
                .record_message(Direction::ProxyToServer, &initialized)
                .await;
            let _ = post_once(shared, &initialized).await;
            shared.session.lock().await.established = true;
            shared.stats.lock().await.restarts += 1;
            shared
                .record_event("session_rehydrated", serde_json::json!({}))
                .await;
            shared.write_stats("ready").await;
            let restarts = shared.stats.lock().await.restarts;
            shared.notifier.emit(
                NotifyEvent::Restarted,
                restarts,
                Some("HTTP session re-initialized after reconnect"),
            );
            // Tools may differ on the new session.
            shared
                .send_client(Rehydrator::tools_list_changed_notification())
                .await;
            true
        }
        _ => false,
    }
}

async fn capture_protocol_version(shared: &Shared, message: &Value) {
    if let Some(version) = message
        .pointer("/result/protocolVersion")
        .and_then(Value::as_str)
    {
        shared.session.lock().await.protocol_version = Some(version.to_owned());
    }
}

/// Deliver one client message upstream with reconnect/re-init/replay
/// semantics. Responses (and any server messages riding the SSE
/// stream) are forwarded to the client in order.
async fn deliver(shared: Arc<Shared>, message: Value) {
    let is_initialize = jsonrpc::method(&message) == Some("initialize");
    {
        let mut session = shared.session.lock().await;
        session.rehydrator.observe_client_message(&message);
        if session.generation == 0 {
            session.generation = 1;
        }
    }
    if jsonrpc::is_request(&message) {
        shared.stats.lock().await.requests_forwarded += 1;
    }
    let mut backoff = Backoff::new(shared.config.max_retries).with_jitter(shared.config.jitter_ms);
    let unreachable_since = Instant::now();
    let buffer_timeout = Duration::from_millis(shared.config.buffer_timeout_ms);
    let mut first_attempt = true;

    loop {
        let stale_session = shared.session.lock().await.session_id.clone();
        match post_once(&shared, &message).await {
            PostOutcome::Accepted => return,
            PostOutcome::Messages(messages) => {
                for upstream_message in messages {
                    shared
                        .record_message(Direction::ServerToProxy, &upstream_message)
                        .await;
                    if is_initialize {
                        capture_protocol_version(&shared, &upstream_message).await;
                        if jsonrpc::is_response(&upstream_message)
                            && upstream_message.get("error").is_none()
                        {
                            shared.session.lock().await.established = true;
                            info!("MCP HTTP session established");
                            shared.write_stats("ready").await;
                            let restarts = shared.stats.lock().await.restarts;
                            shared.notifier.emit(NotifyEvent::Connected, restarts, None);
                        }
                    }
                    shared.send_client(upstream_message).await;
                }
                return;
            }
            PostOutcome::Fatal(reason) => {
                warn!(reason, "upstream HTTP error (not retrying)");
                if jsonrpc::is_request(&message) {
                    if let Some(id) = jsonrpc::id(&message).cloned() {
                        shared
                            .send_client(jsonrpc::error_response(
                                id,
                                -32000,
                                &format!("mcp-keepalive: {reason}"),
                            ))
                            .await;
                    }
                }
                return;
            }
            outcome @ (PostOutcome::SessionLost | PostOutcome::Retryable(_)) => {
                let reason = match &outcome {
                    PostOutcome::SessionLost => "session lost (404)".to_owned(),
                    PostOutcome::Retryable(reason) => reason.clone(),
                    _ => unreachable!(),
                };
                if jsonrpc::protected_call(&message, &shared.config.replay_tools) {
                    shared
                        .record_event(
                            "replay_suppressed",
                            serde_json::json!({"id":jsonrpc::id(&message)}),
                        )
                        .await;
                    if let Some(id) = jsonrpc::id(&message) {
                        shared
                            .send_client(jsonrpc::uncertain_delivery(id.clone()))
                            .await;
                    }
                    if matches!(outcome, PostOutcome::SessionLost) {
                        reinitialize(&shared, stale_session).await;
                    }
                    return;
                }
                warn!(reason, "upstream HTTP connection lost; will reconnect");
                shared.stats.lock().await.last_death_reason = Some(reason.clone());
                shared
                    .record_event("crash", serde_json::json!({"reason": reason}))
                    .await;
                shared.write_stats("down").await;
                {
                    let restarts = shared.stats.lock().await.restarts;
                    shared
                        .notifier
                        .emit(NotifyEvent::Crashed, restarts, Some(&reason));
                }

                if unreachable_since.elapsed() >= buffer_timeout && !first_attempt {
                    let restarts = shared.stats.lock().await.restarts;
                    shared.notifier.emit(
                        NotifyEvent::GaveUp,
                        restarts,
                        Some("upstream unavailable, buffered request timed out"),
                    );
                    shared.stats.lock().await.buffered_expired += 1;
                    if jsonrpc::is_request(&message) {
                        if let Some(id) = jsonrpc::id(&message).cloned() {
                            shared
                                .send_client(jsonrpc::error_response(
                                    id,
                                    -32001,
                                    "mcp-keepalive: upstream unavailable, buffered request timed out",
                                ))
                                .await;
                        }
                    }
                    return;
                }
                first_attempt = false;
                let Some(delay) = backoff.next_delay() else {
                    let restarts = shared.stats.lock().await.restarts;
                    shared.notifier.emit(
                        NotifyEvent::GaveUp,
                        restarts,
                        Some("max retries exceeded"),
                    );
                    if jsonrpc::is_request(&message) {
                        if let Some(id) = jsonrpc::id(&message).cloned() {
                            shared
                                .send_client(jsonrpc::error_response(
                                    id,
                                    -32000,
                                    "mcp-keepalive: upstream unavailable (max retries exceeded)",
                                ))
                                .await;
                        }
                    }
                    return;
                };
                tokio::time::sleep(delay).await;
                // Re-establish the session before replaying, unless
                // this message *is* the initialize.
                if !is_initialize
                    && shared.session.lock().await.established
                    && reinitialize(&shared, stale_session).await
                {
                    shared.stats.lock().await.requests_replayed += 1;
                    shared
                        .record_event(
                            "request_replay",
                            serde_json::json!({
                                "count": 1,
                                "ids": [jsonrpc::id(&message).cloned()],
                            }),
                        )
                        .await;
                }
            }
        }
    }
}

/// Background GET SSE stream for server-initiated messages.
/// Reconnects with backoff; stops permanently on 405 (server does
/// not offer a stream — allowed by the spec).
async fn get_stream(shared: Arc<Shared>) {
    let mut backoff = Backoff::new(0);
    loop {
        // Wait until a session exists.
        loop {
            if shared.session.lock().await.established {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        let session_snapshot = {
            let session = shared.session.lock().await;
            Session {
                session_id: session.session_id.clone(),
                protocol_version: session.protocol_version.clone(),
                ..Default::default()
            }
        };
        let mut builder = shared
            .client
            .get(&shared.config.url)
            .header("Accept", "text/event-stream");
        if let Some(id) = &session_snapshot.session_id {
            builder = builder.header("Mcp-Session-Id", id);
        }
        if let Some(version) = &session_snapshot.protocol_version {
            builder = builder.header("MCP-Protocol-Version", version);
        }
        for (name, value) in &shared.config.headers {
            builder = builder.header(name, value);
        }
        match builder.send().await {
            Ok(response) if response.status().as_u16() == 405 => {
                info!("upstream does not offer a GET SSE stream; continuing without it");
                return;
            }
            Ok(response) if response.status().is_success() => {
                backoff.reset();
                let mut parser = SseParser::default();
                let mut stream = response.bytes_stream();
                while let Some(Ok(bytes)) = stream.next().await {
                    for data in parser.feed(&String::from_utf8_lossy(&bytes)) {
                        if let Ok(value) = serde_json::from_str::<Value>(&data) {
                            shared
                                .record_message(Direction::ServerToProxy, &value)
                                .await;
                            shared.send_client(value).await;
                        }
                    }
                }
            }
            Ok(response) => {
                warn!(status = %response.status(), "GET SSE stream refused; retrying");
            }
            Err(err) => warn!(error = %err, "GET SSE stream failed; retrying"),
        }
        if let Some(delay) = backoff.next_delay() {
            tokio::time::sleep(delay.max(Duration::from_secs(1))).await;
        }
    }
}

/// Heartbeat: periodic `ping`; a failed ping triggers re-init so
/// the next real request finds a live session.
async fn heartbeat(shared: Arc<Shared>) {
    if shared.config.heartbeat_ms == 0 {
        return;
    }
    let interval = Duration::from_millis(shared.config.heartbeat_ms);
    let mut seq = 0u64;
    loop {
        tokio::time::sleep(interval).await;
        if !shared.session.lock().await.established {
            continue;
        }
        seq += 1;
        let ping = jsonrpc::request(
            serde_json::json!(format!("__mcp_keepalive_ping_{seq}")),
            "ping",
        );
        shared.record_message(Direction::ProxyToServer, &ping).await;
        shared.stats.lock().await.heartbeat_pings += 1;
        match post_once(&shared, &ping).await {
            PostOutcome::Messages(_) | PostOutcome::Accepted => {}
            PostOutcome::Fatal(_) => {
                // Server does not support ping; stop heartbeating.
                info!("upstream does not support ping; disabling heartbeat");
                return;
            }
            _ => {
                warn!("heartbeat ping failed; re-initializing session");
                let stale = shared.session.lock().await.session_id.clone();
                reinitialize(&shared, stale).await;
            }
        }
    }
}

pub async fn run(config: HttpConfig) -> Result<()> {
    anyhow::ensure!(
        config.url.starts_with("http://") || config.url.starts_with("https://"),
        "--http expects an http:// or https:// URL, got {:?}",
        config.url
    );
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(10))
        .build()
        .context("failed to build HTTP client")?;
    let recorder = match &config.record_file {
        Some(path) => Some(Recorder::open(path)?),
        None => None,
    };
    let (out_tx, mut out_rx) = mpsc::channel::<Value>(256);
    let notifier = Notifier::new(config.notify.clone());
    let shared = Arc::new(Shared {
        config,
        notifier,
        client,
        session: Mutex::new(Session::default()),
        stats: Mutex::new(Stats::new()),
        recorder: Mutex::new(recorder),
        out_tx,
    });
    shared
        .record_event(
            "session_start",
            serde_json::json!({"url": shared.config.url, "transport": "streamable-http"}),
        )
        .await;
    info!(url = %shared.config.url, "mcp-keepalive HTTP mode starting");

    // Client stdout writer: the only task touching stdout.
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(message) = out_rx.recv().await {
            let line = jsonrpc::to_line(&message);
            if stdout.write_all(line.as_bytes()).await.is_err() || stdout.flush().await.is_err() {
                return;
            }
        }
    });
    tokio::spawn(get_stream(shared.clone()));
    tokio::spawn(heartbeat(shared.clone()));

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut tasks = Vec::new();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        match jsonrpc::parse_line(&line) {
            Ok(message) => {
                shared
                    .record_message(Direction::ClientToServer, &message)
                    .await;
                tasks.push(tokio::spawn(deliver(shared.clone(), message)));
            }
            Err(err) => {
                warn!(error = %err, "dropping unparseable client message");
                shared
                    .send_client(jsonrpc::error_response(Value::Null, -32700, "parse error"))
                    .await;
            }
        }
    }
    info!("client closed stdin; shutting down");
    // Best-effort session termination (DELETE), per spec.
    let session_id = shared.session.lock().await.session_id.clone();
    if let Some(id) = session_id {
        let mut builder = shared
            .client
            .delete(&shared.config.url)
            .header("Mcp-Session-Id", id);
        for (name, value) in &shared.config.headers {
            builder = builder.header(name, value);
        }
        let _ = tokio::time::timeout(Duration::from_secs(2), builder.send()).await;
    }
    for task in tasks {
        task.abort();
    }
    shared.record_event("shutdown", serde_json::json!({})).await;
    shared.write_stats("down").await;
    drop(shared);
    let _ = writer.await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_parser_handles_split_chunks_and_comments() {
        let mut parser = SseParser::default();
        assert!(parser.feed(": keepalive\n\nda").is_empty());
        let events = parser.feed("ta: {\"jsonrpc\":\"2.0\",\"id\":1}\n\n");
        assert_eq!(events, vec!["{\"jsonrpc\":\"2.0\",\"id\":1}".to_string()]);
        // Multi-line data and CRLF.
        let events = parser.feed("event: message\r\ndata: {\"a\":\r\ndata: 1}\r\n\r\n");
        assert_eq!(events, vec!["{\"a\":\n1}".to_string()]);
        // Unterminated final event flushed by finish().
        assert!(parser.feed("data: {\"id\":2}").is_empty());
        assert_eq!(parser.finish(), vec!["{\"id\":2}".to_string()]);
    }
}
