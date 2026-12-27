//! The bidirectional stdio proxy.
//!
//! ```text
//! MCP client ──stdin──▶ ┌──────────────┐ ──stdin──▶ MCP server
//!            ◀─stdout── │ mcp-keepalive│ ◀─stdout── (supervised child)
//!                       └──────────────┘
//! ```
//!
//! A single async loop owns all session state, which keeps ordering
//! guarantees simple: messages are forwarded, buffered, and replayed in
//! exactly the order they arrived. Reader tasks for the client, the
//! upstream's stdout/stderr, and OS signals feed the loop over channels.
//!
//! Stdout carries protocol traffic only. Every diagnostic goes through
//! `tracing` to stderr (or `--log-file`).

use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin};
use tokio::sync::mpsc;
use tokio::time::{interval, MissedTickBehavior};
use tracing::{debug, info, warn};

use crate::buffer::RequestBuffer;
use crate::jsonrpc;
use crate::notify::{Notifier, NotifyConfig, NotifyEvent};
use crate::record::{Direction, Recorder};
use crate::rehydrator::Rehydrator;
use crate::stats::Stats;
use crate::supervisor::{self, Backoff, RestartBudget, WakeDetector};

#[derive(Debug, Clone)]
pub struct ProxyConfig {
    pub command: Vec<String>,
    pub max_retries: u32,
    pub heartbeat_ms: u64,
    pub buffer_timeout_ms: u64,
    /// Extra environment variables for the upstream process.
    pub env: Vec<(String, String)>,
    /// Optional JSON stats file, rewritten on lifecycle events.
    pub stats_file: Option<PathBuf>,
    /// Max restarts per rolling minute (0 = unlimited).
    pub max_restarts_per_minute: u32,
    /// Random extra restart delay, 0..=jitter_ms.
    pub jitter_ms: u64,
    pub replay_tools: Vec<String>,
    /// Optional session recording file (JSONL, append mode).
    pub record_file: Option<PathBuf>,
    /// Opt-in bell/chime/webhook lifecycle notifications.
    pub notify: NotifyConfig,
}

enum ClientEvent {
    Line(String),
    Eof,
}

enum UpstreamEvent {
    Line(u64, String),
    Stderr(u64, String),
    Eof(u64),
}

#[derive(Debug, PartialEq, Eq)]
enum State {
    /// No upstream process; a restart is scheduled (or pending).
    Down,
    /// Upstream restarted; waiting for the replayed `initialize`
    /// response, identified by this internal id key.
    AwaitingRehydrate(String),
    /// Upstream is up and the session is established (or not yet begun).
    Ready,
}

impl State {
    fn as_str(&self) -> &'static str {
        match self {
            State::Down => "down",
            State::AwaitingRehydrate(_) => "rehydrating",
            State::Ready => "ready",
        }
    }
}

struct UpstreamHandle {
    child: Child,
    stdin: ChildStdin,
}

pub async fn run(config: ProxyConfig) -> Result<()> {
    let (client_tx, mut client_rx) = mpsc::channel::<ClientEvent>(256);
    let (upstream_tx, mut upstream_rx) = mpsc::channel::<UpstreamEvent>(256);
    let (signal_tx, mut signal_rx) = mpsc::channel::<()>(1);

    // Client stdin reader.
    tokio::spawn(async move {
        let mut lines = BufReader::new(tokio::io::stdin()).lines();
        loop {
            match lines.next_line().await {
                Ok(Some(line)) => {
                    if client_tx.send(ClientEvent::Line(line)).await.is_err() {
                        return;
                    }
                }
                _ => {
                    let _ = client_tx.send(ClientEvent::Eof).await;
                    return;
                }
            }
        }
    });

    // SIGINT / SIGTERM watcher.
    tokio::spawn(async move {
        wait_for_shutdown_signal().await;
        let _ = signal_tx.send(()).await;
    });

    let recorder = match &config.record_file {
        Some(path) => Some(Recorder::open(path)?),
        None => None,
    };
    let mut proxy = Proxy::new(config, upstream_tx, recorder);
    proxy.record_event(
        "session_start",
        serde_json::json!({"command": proxy.config.command}),
    );
    proxy.start_upstream().await?;

    let mut tick = interval(Duration::from_millis(100));
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            event = client_rx.recv() => {
                match event {
                    Some(ClientEvent::Line(line)) => proxy.on_client_line(&line).await?,
                    Some(ClientEvent::Eof) | None => {
                        info!("client closed stdin; shutting down");
                        proxy.shutdown().await;
                        return Ok(());
                    }
                }
            }
            event = upstream_rx.recv() => {
                if let Some(event) = event {
                    proxy.on_upstream_event(event).await?;
                }
            }
            _ = signal_rx.recv() => {
                info!("received shutdown signal; stopping upstream");
                proxy.shutdown().await;
                return Ok(());
            }
            _ = tick.tick() => {
                proxy.on_tick().await?;
            }
        }
    }
}

#[cfg(unix)]
async fn wait_for_shutdown_signal() {
    use tokio::signal::unix::{signal, SignalKind};
    match signal(SignalKind::terminate()) {
        Ok(mut sigterm) => {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = sigterm.recv() => {}
            }
        }
        Err(_) => {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}

#[cfg(not(unix))]
async fn wait_for_shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}

struct Proxy {
    config: ProxyConfig,
    upstream_events: mpsc::Sender<UpstreamEvent>,
    client_stdout: tokio::io::Stdout,

    state: State,
    upstream: Option<UpstreamHandle>,
    generation: u64,
    upstream_started_at: Option<Instant>,
    restart_at: Option<Instant>,
    backoff: Backoff,
    restart_budget: RestartBudget,
    stats: Stats,
    notifier: Notifier,
    recorder: Option<Recorder>,
    wake_detector: WakeDetector,

    rehydrator: Rehydrator,
    buffer: RequestBuffer,
    /// Client requests sent upstream that have not been answered yet,
    /// in send order. On a crash they are replayed after rehydration.
    inflight: VecDeque<Value>,
    /// Id key of the client's original `initialize`, until answered.
    pending_initialize_key: Option<String>,
    /// True once an `initialize` has been answered (by the original
    /// upstream or a replay), i.e. there is a session to rehydrate.
    session_established: bool,

    ping_seq: u64,
    ping_outstanding: Option<(String, Instant)>,
    ping_supported: bool,
    last_upstream_activity: Instant,
}

impl Proxy {
    fn new(
        config: ProxyConfig,
        upstream_events: mpsc::Sender<UpstreamEvent>,
        recorder: Option<Recorder>,
    ) -> Self {
        let buffer = RequestBuffer::new(Duration::from_millis(config.buffer_timeout_ms));
        let backoff = Backoff::new(config.max_retries).with_jitter(config.jitter_ms);
        let restart_budget = RestartBudget::new(config.max_restarts_per_minute);
        let notifier = Notifier::new(config.notify.clone());
        Self {
            config,
            upstream_events,
            client_stdout: tokio::io::stdout(),
            state: State::Down,
            upstream: None,
            generation: 0,
            upstream_started_at: None,
            restart_at: None,
            backoff,
            restart_budget,
            stats: Stats::new(),
            notifier,
            recorder,
            wake_detector: WakeDetector::new(Duration::from_secs(15)),
            rehydrator: Rehydrator::new(),
            buffer,
            inflight: VecDeque::new(),
            pending_initialize_key: None,
            session_established: false,
            ping_seq: 0,
            ping_outstanding: None,
            ping_supported: true,
            last_upstream_activity: Instant::now(),
        }
    }

    async fn shutdown(&mut self) {
        self.record_event("shutdown", serde_json::json!({}));
        if let Some(mut handle) = self.upstream.take() {
            supervisor::shutdown_child(&mut handle.child).await;
        }
        self.state = State::Down;
        self.write_stats();
    }

    fn write_stats(&mut self) {
        if let Some(path) = &self.config.stats_file {
            if let Err(err) = self
                .stats
                .write_to(path, self.state.as_str(), self.generation)
            {
                warn!(error = %err, path = %path.display(), "failed to write stats file");
            }
        }
    }

    fn record_message(&mut self, dir: Direction, message: &Value) {
        if let Some(recorder) = &mut self.recorder {
            recorder.message(dir, self.generation, message);
        }
    }

    fn record_event(&mut self, event: &str, details: Value) {
        if let Some(recorder) = &mut self.recorder {
            recorder.event(event, self.generation, details);
        }
    }

    // -- upstream lifecycle ------------------------------------------------

    async fn start_upstream(&mut self) -> Result<()> {
        self.generation += 1;
        let generation = self.generation;

        let process = match supervisor::spawn_upstream(&self.config.command, &self.config.env) {
            Ok(process) => process,
            Err(err) => {
                warn!(error = %err, "failed to spawn upstream");
                self.record_event(
                    "spawn_failed",
                    serde_json::json!({"error": err.to_string()}),
                );
                self.state = State::Down;
                self.notifier.emit(
                    NotifyEvent::Crashed,
                    self.stats.restarts,
                    Some("failed to spawn upstream"),
                );
                return self.schedule_restart_or_give_up().await;
            }
        };

        info!(
            generation,
            command = %self.config.command.join(" "),
            "upstream MCP server started"
        );
        self.record_event(
            if generation > 1 { "restart" } else { "spawn" },
            serde_json::json!({"command": self.config.command}),
        );

        // Reader tasks tag every event with the generation so output
        // from a previous, already-replaced process is ignored.
        let stdout_tx = self.upstream_events.clone();
        let mut stdout_lines = BufReader::new(process.stdout).lines();
        tokio::spawn(async move {
            loop {
                match stdout_lines.next_line().await {
                    Ok(Some(line)) => {
                        if stdout_tx
                            .send(UpstreamEvent::Line(generation, line))
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                    _ => {
                        let _ = stdout_tx.send(UpstreamEvent::Eof(generation)).await;
                        return;
                    }
                }
            }
        });

        let stderr_tx = self.upstream_events.clone();
        let mut stderr_lines = BufReader::new(process.stderr).lines();
        tokio::spawn(async move {
            while let Ok(Some(line)) = stderr_lines.next_line().await {
                if stderr_tx
                    .send(UpstreamEvent::Stderr(generation, line))
                    .await
                    .is_err()
                {
                    return;
                }
            }
        });

        self.upstream = Some(UpstreamHandle {
            child: process.child,
            stdin: process.stdin,
        });
        if generation > 1 {
            self.stats.restarts += 1;
        }
        self.upstream_started_at = Some(Instant::now());
        self.last_upstream_activity = Instant::now();
        self.restart_at = None;

        // A restarted upstream with an established session must be
        // rehydrated before it sees any real traffic. If the session was
        // never established, the client's own `initialize` is either
        // still to come or sitting in the buffer, so just flush.
        if self.session_established && self.rehydrator.has_session() {
            if let Some((replay, key)) = self.rehydrator.replay_initialize(generation) {
                self.state = State::AwaitingRehydrate(key);
                info!(generation, "replaying initialize handshake");
                self.record_message(Direction::ProxyToServer, &replay);
                if self.write_upstream(&replay).await.is_err() {
                    return self
                        .handle_upstream_death("write to restarted upstream failed")
                        .await;
                }
                return Ok(());
            }
        }

        self.state = State::Ready;
        self.flush_buffer().await
    }

    /// The upstream died (crash, EOF, failed write, dead heartbeat, or a
    /// sleep/wake gap). Orphaned in-flight requests go back to the front
    /// of the buffer; a restart is scheduled with exponential backoff.
    /// The client connection is never touched.
    async fn handle_upstream_death(&mut self, reason: &str) -> Result<()> {
        if self.state == State::Down && self.upstream.is_none() {
            return Ok(()); // Duplicate EOF/write-error for the same death.
        }
        warn!(
            reason,
            generation = self.generation,
            "upstream lost; will restart"
        );
        self.stats.last_death_reason = Some(reason.to_string());
        self.record_event("crash", serde_json::json!({"reason": reason}));
        self.notifier
            .emit(NotifyEvent::Crashed, self.stats.restarts, Some(reason));

        if let Some(mut handle) = self.upstream.take() {
            supervisor::shutdown_child(&mut handle.child).await;
        }
        self.state = State::Down;
        self.ping_outstanding = None;

        // A server that stayed up a long time earns a fresh retry budget.
        if self
            .upstream_started_at
            .is_some_and(|started| started.elapsed() > Duration::from_secs(30))
        {
            self.backoff.reset();
        }
        self.upstream_started_at = None;

        let mut orphaned = Vec::new();
        while let Some(message) = self.inflight.pop_front() {
            if !self.suppress_replay(&message).await {
                orphaned.push(message);
            }
        }
        if !orphaned.is_empty() {
            info!(
                count = orphaned.len(),
                "re-queueing in-flight requests for replay after restart"
            );
            self.stats.requests_replayed += orphaned.len() as u64;
            self.record_event(
                "request_replay",
                serde_json::json!({
                    "count": orphaned.len(),
                    "ids": orphaned.iter().filter_map(|m| jsonrpc::id(m).cloned()).collect::<Vec<_>>(),
                }),
            );
            self.buffer.push_front_many(orphaned);
        }
        self.write_stats();
        self.schedule_restart_or_give_up().await
    }

    async fn schedule_restart_or_give_up(&mut self) -> Result<()> {
        if !self.restart_budget.try_acquire(Instant::now()) {
            warn!(
                max_restarts_per_minute = self.config.max_restarts_per_minute,
                "restart budget exhausted (crash loop?); giving up"
            );
            return self
                .give_up("restart budget exceeded (too many restarts per minute)")
                .await;
        }
        match self.backoff.next_delay() {
            Some(delay) => {
                info!(
                    attempt = self.backoff.attempt(),
                    delay_ms = delay.as_millis() as u64,
                    "scheduling upstream restart"
                );
                self.record_event(
                    "restart_scheduled",
                    serde_json::json!({
                        "attempt": self.backoff.attempt(),
                        "delay_ms": delay.as_millis() as u64,
                    }),
                );
                self.restart_at = Some(Instant::now() + delay);
                Ok(())
            }
            None => self.give_up("max retries exceeded").await,
        }
    }

    /// Answer everything buffered so the client is not left hanging,
    /// write final stats, then exit with an error.
    async fn give_up(&mut self, why: &str) -> Result<()> {
        self.record_event("give_up", serde_json::json!({"reason": why}));
        self.notifier
            .emit(NotifyEvent::GaveUp, self.stats.restarts, Some(why));
        for message in self.buffer.drain() {
            if jsonrpc::is_request(&message) {
                if let Some(id) = jsonrpc::id(&message).cloned() {
                    self.write_client(&jsonrpc::error_response(
                        id,
                        -32000,
                        &format!("mcp-keepalive: upstream MCP server unavailable ({why})"),
                    ))
                    .await;
                }
            }
        }
        self.state = State::Down;
        self.write_stats();
        bail!("upstream MCP server unavailable ({why}); giving up")
    }

    /// Transition to Ready: flush buffered traffic in order, then (after
    /// a rehydration) tell the client the tool list may have changed.
    async fn become_ready(&mut self, notify_tools_changed: bool) -> Result<()> {
        self.state = State::Ready;
        self.write_stats();
        self.backoff.reset();
        self.last_upstream_activity = Instant::now();
        self.flush_buffer().await?;
        if notify_tools_changed && self.state == State::Ready {
            self.write_client(&Rehydrator::tools_list_changed_notification())
                .await;
        }
        Ok(())
    }

    async fn suppress_replay(&mut self, message: &Value) -> bool {
        if !jsonrpc::protected_call(message, &self.config.replay_tools) {
            return false;
        }
        self.record_event(
            "replay_suppressed",
            serde_json::json!({"id": jsonrpc::id(message)}),
        );
        if let Some(id) = jsonrpc::id(message) {
            self.write_client(&jsonrpc::uncertain_delivery(id.clone()))
                .await;
        }
        true
    }

    async fn flush_buffer(&mut self) -> Result<()> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        let messages = self.buffer.drain();
        info!(count = messages.len(), "flushing buffered requests");
        for (index, message) in messages.iter().enumerate() {
            if self.write_upstream(message).await.is_ok() {
                self.track_inflight(message);
            } else {
                // A failed write may have reached the server. Later messages
                // are still unsent and can always be queued.
                let start = index + usize::from(self.suppress_replay(message).await);
                // handle_upstream_death prepends the in-flight ones, so
                // overall order is preserved.
                self.buffer.push_front_many(messages[start..].to_vec());
                return self
                    .handle_upstream_death("write to upstream failed during flush")
                    .await;
            }
        }
        Ok(())
    }

    // -- message handling --------------------------------------------------

    async fn on_client_line(&mut self, line: &str) -> Result<()> {
        if line.trim().is_empty() {
            return Ok(());
        }
        let message = match jsonrpc::parse_line(line) {
            Ok(message) => message,
            Err(err) => {
                warn!(error = %err, "dropping unparseable client message");
                self.write_client(&jsonrpc::error_response(Value::Null, -32700, "parse error"))
                    .await;
                return Ok(());
            }
        };

        self.record_message(Direction::ClientToServer, &message);
        if jsonrpc::is_request(&message) {
            self.stats.requests_forwarded += 1;
        }
        self.rehydrator.observe_client_message(&message);
        if jsonrpc::method(&message) == Some("initialize") && jsonrpc::is_request(&message) {
            self.pending_initialize_key = jsonrpc::id_key(&message);
        }

        if self.state == State::Ready {
            if self.write_upstream(&message).await.is_ok() {
                self.track_inflight(&message);
            } else {
                if !self.suppress_replay(&message).await {
                    self.buffer.push(message);
                }
                self.handle_upstream_death("write to upstream failed")
                    .await?;
            }
        } else {
            debug!(
                method = jsonrpc::method(&message).unwrap_or("<response>"),
                buffered = self.buffer.len() + 1,
                "buffering client message while upstream is down"
            );
            self.buffer.push(message);
        }
        Ok(())
    }

    async fn on_upstream_event(&mut self, event: UpstreamEvent) -> Result<()> {
        match event {
            UpstreamEvent::Stderr(generation, line) => {
                if generation == self.generation {
                    info!(target: "mcp_keepalive::upstream", "{line}");
                }
                Ok(())
            }
            UpstreamEvent::Eof(generation) => {
                if generation == self.generation && self.upstream.is_some() {
                    self.handle_upstream_death("upstream closed stdout (crashed or exited)")
                        .await
                } else {
                    Ok(())
                }
            }
            UpstreamEvent::Line(generation, line) => {
                if generation != self.generation || self.upstream.is_none() {
                    return Ok(()); // Stale output from a replaced process.
                }
                if line.trim().is_empty() {
                    return Ok(());
                }
                let message = match jsonrpc::parse_line(&line) {
                    Ok(message) => message,
                    Err(err) => {
                        warn!(error = %err, line = %line, "dropping unparseable upstream output");
                        return Ok(());
                    }
                };
                self.last_upstream_activity = Instant::now();
                self.on_upstream_message(message).await
            }
        }
    }

    async fn on_upstream_message(&mut self, message: Value) -> Result<()> {
        self.record_message(Direction::ServerToProxy, &message);
        if jsonrpc::is_response(&message) {
            let key = jsonrpc::id_key(&message);

            // Swallow the replayed initialize response: the client
            // already has the original.
            if let State::AwaitingRehydrate(expected) = &self.state {
                if key.as_deref() == Some(expected.as_str()) {
                    if message.get("error").is_some() {
                        warn!("upstream rejected replayed initialize; restarting again");
                        return self
                            .handle_upstream_death("rehydration initialize rejected")
                            .await;
                    }
                    info!("session rehydrated");
                    self.record_event("session_rehydrated", serde_json::json!({}));
                    self.session_established = true;
                    let initialized = self.rehydrator.initialized_notification();
                    self.record_message(Direction::ProxyToServer, &initialized);
                    if self.write_upstream(&initialized).await.is_err() {
                        return self
                            .handle_upstream_death("write of notifications/initialized failed")
                            .await;
                    }
                    self.notifier.emit(
                        NotifyEvent::Restarted,
                        self.stats.restarts,
                        Some("session rehydrated after restart"),
                    );
                    return self.become_ready(true).await;
                }
            }

            // Swallow heartbeat ping responses.
            if let Some((ping_key, _)) = &self.ping_outstanding {
                if key.as_deref() == Some(ping_key.as_str()) {
                    if message.get("error").is_some() {
                        info!("upstream does not support ping; disabling heartbeat pings");
                        self.ping_supported = false;
                    }
                    self.ping_outstanding = None;
                    return Ok(());
                }
            }

            if let Some(key) = &key {
                self.remove_inflight(key);
                if self.pending_initialize_key.as_deref() == Some(key.as_str()) {
                    self.pending_initialize_key = None;
                    if message.get("error").is_none() {
                        self.session_established = true;
                        self.backoff.reset();
                        info!("MCP session established");
                        self.notifier
                            .emit(NotifyEvent::Connected, self.stats.restarts, None);
                    }
                }
            }
        }

        if jsonrpc::is_response(&message) {
            self.stats.responses_forwarded += 1;
        }
        // Everything else — responses, server-initiated requests, and
        // notifications — goes straight to the client.
        self.write_client(&message).await;
        Ok(())
    }

    // -- periodic work -----------------------------------------------------

    async fn on_tick(&mut self) -> Result<()> {
        if self.config.stats_file.is_some() && self.stats.write_due() {
            self.write_stats();
        }
        // Sleep/wake: proactively restart a possibly-stale upstream.
        if let Some(gap) = self.wake_detector.check() {
            if self.upstream.is_some() {
                warn!(
                    gap_secs = gap.as_secs(),
                    "detected sleep/wake gap; restarting upstream"
                );
                return self.handle_upstream_death("sleep/wake gap detected").await;
            }
        }

        // Due restart?
        if self.state == State::Down && self.restart_at.is_some_and(|at| Instant::now() >= at) {
            self.restart_at = None;
            self.start_upstream().await?;
        }

        // Expire buffered messages that waited too long.
        for message in self.buffer.expire(Instant::now()) {
            self.stats.buffered_expired += 1;
            if jsonrpc::is_request(&message) {
                warn!(
                    method = jsonrpc::method(&message).unwrap_or("?"),
                    "buffered request timed out"
                );
                if let Some(id) = jsonrpc::id(&message).cloned() {
                    self.write_client(&jsonrpc::error_response(
                        id,
                        -32001,
                        "mcp-keepalive: upstream unavailable, buffered request timed out",
                    ))
                    .await;
                }
            } else if jsonrpc::is_notification(&message) {
                warn!(
                    method = jsonrpc::method(&message).unwrap_or("?"),
                    "dropping expired buffered notification"
                );
            }
        }

        self.heartbeat().await
    }

    async fn heartbeat(&mut self) -> Result<()> {
        if self.config.heartbeat_ms == 0
            || !self.ping_supported
            || self.state != State::Ready
            || !self.session_established
        {
            return Ok(());
        }
        let heartbeat = Duration::from_millis(self.config.heartbeat_ms);

        if let Some((_, sent_at)) = &mut self.ping_outstanding {
            if !self.inflight.is_empty() {
                // A busy (possibly single-threaded) server may not
                // answer ping until the current tool call finishes.
                // Only count idle time against the ping deadline.
                *sent_at = Instant::now();
                return Ok(());
            }
            let timeout = (heartbeat * 2).max(Duration::from_secs(5));
            if sent_at.elapsed() > timeout {
                return self.handle_upstream_death("heartbeat ping timed out").await;
            }
            return Ok(());
        }

        // Only ping an idle, quiet upstream.
        if self.inflight.is_empty() && self.last_upstream_activity.elapsed() >= heartbeat {
            self.ping_seq += 1;
            let ping = jsonrpc::request(
                json!(format!("__mcp_keepalive_ping_{}", self.ping_seq)),
                "ping",
            );
            self.record_message(Direction::ProxyToServer, &ping);
            match self.write_upstream(&ping).await {
                Ok(()) => {
                    self.stats.heartbeat_pings += 1;
                    self.ping_outstanding = jsonrpc::id_key(&ping).map(|key| (key, Instant::now()));
                }
                Err(_) => {
                    return self
                        .handle_upstream_death("heartbeat ping write failed")
                        .await;
                }
            }
        }
        Ok(())
    }

    // -- io helpers --------------------------------------------------------

    async fn write_client(&mut self, message: &Value) {
        self.record_message(Direction::ProxyToClient, message);
        let line = jsonrpc::to_line(message);
        if let Err(err) = self.client_stdout.write_all(line.as_bytes()).await {
            warn!(error = %err, "failed to write to client stdout");
            return;
        }
        if let Err(err) = self.client_stdout.flush().await {
            warn!(error = %err, "failed to flush client stdout");
        }
    }

    async fn write_upstream(&mut self, message: &Value) -> Result<()> {
        let handle = self
            .upstream
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("upstream is not running"))?;
        let line = jsonrpc::to_line(message);
        handle.stdin.write_all(line.as_bytes()).await?;
        handle.stdin.flush().await?;
        Ok(())
    }

    fn track_inflight(&mut self, message: &Value) {
        if jsonrpc::is_request(message) {
            self.inflight.push_back(message.clone());
        }
    }

    fn remove_inflight(&mut self, id_key: &str) {
        if let Some(position) = self
            .inflight
            .iter()
            .position(|m| jsonrpc::id_key(m).as_deref() == Some(id_key))
        {
            self.inflight.remove(position);
        }
    }
}
