//! `--replay session.jsonl -- <server command>`: deterministic
//! session replay.
//!
//! Spawns the server fresh, re-sends the recorded client→server
//! traffic in order (no AI client, no LLM tokens), waits for each
//! response by id, and compares it against the recorded response:
//! result-vs-error, error code, `isError`, tool names from
//! `tools/list`, and server name from `initialize`. Prints a report
//! and exits 0 (all matched) or 1 (any mismatch/missing).
//!
//! ⚠️ Replay re-executes real tool calls against the server you point
//! it at. Use a scratch environment for tools with side effects.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use crate::jsonrpc;
use crate::record::{load_recording, Record};
use crate::supervisor;

pub struct ReplayOptions {
    /// Timing factor: recorded gaps are divided by this. 1.0 =
    /// realtime, 10.0 (default) = 10× faster, 0 = no delays.
    /// Each individual gap is capped at 1 s after scaling.
    pub speed: f64,
    /// Per-response wait timeout.
    pub timeout: Duration,
}

#[derive(Debug, Default)]
pub struct ReplayReport {
    pub sent: usize,
    pub matched: usize,
    pub mismatched: usize,
    pub missing: usize,
    pub details: Vec<String>,
    pub recorded_crashes: usize,
    pub elapsed: Duration,
}

impl ReplayReport {
    pub fn passed(&self) -> bool {
        self.mismatched == 0 && self.missing == 0
    }

    pub fn render(&self, recording: &Path, command: &[String]) -> String {
        let mut out = format!(
            "replay {} -> {}\n  sent {} client message(s) in {} ms\n  matched: {}  mismatched: {}  missing: {}",
            recording.display(),
            command.join(" "),
            self.sent,
            self.elapsed.as_millis(),
            self.matched,
            self.mismatched,
            self.missing,
        );
        if self.recorded_crashes > 0 {
            out.push_str(&format!(
                "\n  recorded session had {} upstream crash(es)",
                self.recorded_crashes
            ));
        }
        for detail in &self.details {
            out.push_str(&format!("\n  {detail}"));
        }
        out.push_str(if self.passed() {
            "\n✓ replay matched the recorded session"
        } else {
            "\n✗ replay diverged from the recorded session"
        });
        out
    }
}

/// Expected response per request id, from the recording. Prefers the
/// server's own response; falls back to what the proxy ultimately
/// delivered to the client (e.g. a generated timeout error).
fn expected_responses(records: &[Record]) -> HashMap<String, VecDeque<Value>> {
    let mut from_server: HashMap<String, VecDeque<Value>> = HashMap::new();
    let mut from_proxy: HashMap<String, VecDeque<Value>> = HashMap::new();
    for record in records {
        if record.kind != "message" {
            continue;
        }
        let Some(message) = &record.message else {
            continue;
        };
        if !jsonrpc::is_response(message) {
            continue;
        }
        let Some(key) = jsonrpc::id_key(message) else {
            continue;
        };
        match record.dir.as_deref() {
            Some("server_to_proxy") => from_server
                .entry(key)
                .or_default()
                .push_back(message.clone()),
            Some("proxy_to_client") => from_proxy
                .entry(key)
                .or_default()
                .push_back(message.clone()),
            _ => {}
        }
    }
    for (key, queue) in from_proxy {
        from_server.entry(key).or_insert(queue);
    }
    from_server
}

/// Compare a recorded response with the replayed one. `Ok(())` =
/// match; `Err(reason)` = mismatch. Deliberately structural, not
/// byte-equal: timestamps, counters, and other volatile payloads in
/// tool results must not make every replay "fail".
pub fn compare(expected: &Value, actual: &Value) -> std::result::Result<(), String> {
    let expected_error = expected.get("error");
    let actual_error = actual.get("error");
    match (expected_error, actual_error) {
        (Some(e), Some(a)) => {
            let (ec, ac) = (
                e.get("code").and_then(Value::as_i64),
                a.get("code").and_then(Value::as_i64),
            );
            if ec == ac {
                Ok(())
            } else {
                Err(format!("error code {ec:?} recorded, {ac:?} replayed"))
            }
        }
        (Some(_), None) => Err("recorded an error, replay returned a result".into()),
        (None, Some(a)) => Err(format!(
            "recorded a result, replay returned error {}",
            a.get("code").cloned().unwrap_or(Value::Null)
        )),
        (None, None) => {
            let (e, a) = (
                expected.get("result").cloned().unwrap_or(Value::Null),
                actual.get("result").cloned().unwrap_or(Value::Null),
            );
            let e_err = e.get("isError").and_then(Value::as_bool).unwrap_or(false);
            let a_err = a.get("isError").and_then(Value::as_bool).unwrap_or(false);
            if e_err != a_err {
                return Err(format!("isError {e_err} recorded, {a_err} replayed"));
            }
            if let (Some(et), Some(at)) = (tool_names(&e), tool_names(&a)) {
                if et != at {
                    return Err(format!("tools {et:?} recorded, {at:?} replayed"));
                }
            }
            if let (Some(en), Some(an)) = (server_name(&e), server_name(&a)) {
                if en != an {
                    return Err(format!("server {en:?} recorded, {an:?} replayed"));
                }
            }
            Ok(())
        }
    }
}

fn tool_names(result: &Value) -> Option<Vec<String>> {
    let tools = result.get("tools")?.as_array()?;
    let mut names: Vec<String> = tools
        .iter()
        .filter_map(|t| t.get("name").and_then(Value::as_str).map(str::to_string))
        .collect();
    names.sort();
    Some(names)
}

fn server_name(result: &Value) -> Option<String> {
    result
        .pointer("/serverInfo/name")
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// Sleep for the recorded gap between two client messages, scaled by
/// speed and capped so a session with coffee breaks replays fast.
fn scaled_gap(prev_t_ms: u64, t_ms: u64, speed: f64) -> Duration {
    if speed <= 0.0 {
        return Duration::ZERO;
    }
    let gap = t_ms.saturating_sub(prev_t_ms) as f64 / speed;
    Duration::from_millis(gap.min(1_000.0) as u64)
}

pub async fn run_replay(
    recording: &Path,
    command: &[String],
    env: &[(String, String)],
    options: ReplayOptions,
) -> Result<ReplayReport> {
    let records = load_recording(recording)?;
    let client_messages: Vec<&Record> = records
        .iter()
        .filter(|r| r.kind == "message" && r.dir.as_deref() == Some("client_to_server"))
        .collect();
    anyhow::ensure!(
        !client_messages.is_empty(),
        "recording {} contains no client_to_server messages to replay",
        recording.display()
    );
    let mut expected = expected_responses(&records);
    let recorded_crashes = records
        .iter()
        .filter(|r| r.event.as_deref() == Some("crash"))
        .count();

    let started = Instant::now();
    let mut process = supervisor::spawn_upstream(command, env)
        .context("replay failed: could not spawn server command")?;

    let mut stderr_lines = BufReader::new(process.stderr).lines();
    tokio::spawn(async move {
        while let Ok(Some(line)) = stderr_lines.next_line().await {
            tracing::info!(target: "mcp_keepalive::upstream", "{line}");
        }
    });

    // Reader task: every server line lands on the channel; the main
    // loop picks responses out by id and stashes early arrivals.
    let (tx, mut rx) = mpsc::channel::<Option<Value>>(256);
    let mut stdout_lines = BufReader::new(process.stdout).lines();
    tokio::spawn(async move {
        loop {
            match stdout_lines.next_line().await {
                Ok(Some(line)) => {
                    if line.trim().is_empty() {
                        continue;
                    }
                    if let Ok(message) = serde_json::from_str::<Value>(&line) {
                        if tx.send(Some(message)).await.is_err() {
                            return;
                        }
                    }
                }
                _ => {
                    let _ = tx.send(None).await;
                    return;
                }
            }
        }
    });

    let mut report = ReplayReport {
        recorded_crashes,
        ..ReplayReport::default()
    };
    let mut early: HashMap<String, VecDeque<Value>> = HashMap::new();
    let mut server_gone = false;
    let mut prev_t_ms: Option<u64> = None;

    for record in client_messages {
        let Some(message) = &record.message else {
            continue;
        };
        if let Some(prev) = prev_t_ms {
            let gap = scaled_gap(prev, record.t_ms, options.speed);
            if !gap.is_zero() {
                tokio::time::sleep(gap).await;
            }
        }
        prev_t_ms = Some(record.t_ms);
        report.sent += 1;

        let line = jsonrpc::to_line(message);
        if process.stdin.write_all(line.as_bytes()).await.is_err()
            || process.stdin.flush().await.is_err()
        {
            server_gone = true;
        }

        if !jsonrpc::is_request(message) {
            continue; // Notifications expect no response.
        }
        let method = jsonrpc::method(message).unwrap_or("?").to_string();
        let id_label = jsonrpc::id(message).cloned().unwrap_or(Value::Null);
        let Some(key) = jsonrpc::id_key(message) else {
            continue;
        };
        let want = expected.get_mut(&key).and_then(VecDeque::pop_front);

        let actual = if server_gone {
            None
        } else {
            wait_response(
                &mut rx,
                &mut early,
                &key,
                options.timeout,
                &mut process.stdin,
            )
            .await
        };

        match (want, actual) {
            (Some(want), Some(actual)) => match compare(&want, &actual) {
                Ok(()) => report.matched += 1,
                Err(reason) => {
                    report.mismatched += 1;
                    report
                        .details
                        .push(format!("✗ id={id_label} {method}: {reason}"));
                }
            },
            (Some(_), None) => {
                report.missing += 1;
                report.details.push(format!(
                    "✗ id={id_label} {method}: no response within {} ms (recorded session had one)",
                    options.timeout.as_millis()
                ));
            }
            (None, Some(_)) => {
                report.mismatched += 1;
                report.details.push(format!(
                    "✗ id={id_label} {method}: replay answered, recorded session never got a response"
                ));
            }
            (None, None) => {
                // Reproduced the recorded hang/crash faithfully.
                report.matched += 1;
                report.details.push(format!(
                    "✓ id={id_label} {method}: no response, exactly as recorded"
                ));
            }
        }
    }

    supervisor::shutdown_child(&mut process.child).await;
    report.elapsed = started.elapsed();
    Ok(report)
}

/// Wait for the response with `key`, stashing other responses and
/// auto-rejecting server-initiated requests (sampling/elicitation
/// need a real client; an error keeps the server from hanging).
async fn wait_response(
    rx: &mut mpsc::Receiver<Option<Value>>,
    early: &mut HashMap<String, VecDeque<Value>>,
    key: &str,
    timeout: Duration,
    stdin: &mut tokio::process::ChildStdin,
) -> Option<Value> {
    if let Some(queue) = early.get_mut(key) {
        if let Some(message) = queue.pop_front() {
            return Some(message);
        }
    }
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Some(Some(message))) => {
                if jsonrpc::is_response(&message) {
                    if jsonrpc::id_key(&message).as_deref() == Some(key) {
                        return Some(message);
                    }
                    if let Some(other) = jsonrpc::id_key(&message) {
                        early.entry(other).or_default().push_back(message);
                    }
                } else if jsonrpc::is_request(&message) {
                    if let Some(id) = jsonrpc::id(&message).cloned() {
                        let rejection = jsonrpc::error_response(
                            id,
                            -32601,
                            "mcp-keepalive replay: no client attached",
                        );
                        let _ = stdin
                            .write_all(jsonrpc::to_line(&rejection).as_bytes())
                            .await;
                        let _ = stdin.flush().await;
                    }
                }
                // Notifications: observed, not compared.
            }
            // Server closed stdout, or the wait timed out.
            _ => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn compare_matches_structurally() {
        let a =
            json!({"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"text","text":"call 1"}]}});
        let b =
            json!({"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"text","text":"call 9"}]}});
        assert!(compare(&a, &b).is_ok(), "volatile payloads must not fail");
    }

    #[test]
    fn compare_catches_error_and_tool_drift() {
        let ok = json!({"id":1,"result":{"tools":[{"name":"counter"}]}});
        let drifted = json!({"id":1,"result":{"tools":[{"name":"other"}]}});
        assert!(compare(&ok, &drifted).is_err());
        let err = json!({"id":1,"error":{"code":-32601,"message":"no"}});
        assert!(compare(&ok, &err).is_err());
        assert!(compare(&err, &err).is_ok());
        let err2 = json!({"id":1,"error":{"code":-32000,"message":"no"}});
        assert!(compare(&err, &err2).is_err());
    }

    #[test]
    fn scaled_gap_caps_and_scales() {
        assert_eq!(scaled_gap(0, 100, 10.0), Duration::from_millis(10));
        assert_eq!(scaled_gap(0, 60_000, 1.0), Duration::from_millis(1_000));
        assert_eq!(scaled_gap(0, 60_000, 0.0), Duration::ZERO);
        assert_eq!(scaled_gap(500, 100, 1.0), Duration::ZERO);
    }
}
