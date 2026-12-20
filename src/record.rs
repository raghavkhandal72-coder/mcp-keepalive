//! `--record session.jsonl`: deterministic session recording.
//!
//! Every JSON-RPC message crossing the proxy, plus lifecycle events
//! (spawn, crash/exit, restart, request replay), is appended as one
//! JSON object per line with a monotonic millisecond timestamp. The
//! file is append-safe and flushed after every record, so a recording
//! survives the proxy (or the machine) dying mid-session — which is
//! exactly when you want it.
//!
//! Format is documented in `docs/RECORDING.md`. Short version:
//!
//! ```json
//! {"v":1,"seq":1,"t_ms":0,"kind":"event","event":"spawn","generation":1}
//! {"v":1,"seq":2,"t_ms":3,"kind":"message","dir":"client_to_server","message":{...}}
//! {"v":1,"seq":3,"t_ms":9,"kind":"message","dir":"server_to_proxy","message":{...}}
//! ```
//!
//! ⚠️ Recordings contain raw tool arguments and results. Treat them
//! like logs that may contain secrets: do not commit or share them
//! without reviewing/redacting first.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::time::Instant;

use anyhow::{Context, Result};
use serde_json::{json, Value};

/// Direction of a recorded message, from the proxy's point of view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// Received from the MCP client (forwarded or buffered).
    ClientToServer,
    /// Received from the upstream server (forwarded or swallowed,
    /// e.g. the rehydration handshake response).
    ServerToProxy,
    /// Written to the client (forwarded responses plus
    /// proxy-generated errors/notifications).
    ProxyToClient,
    /// Written to the upstream by the proxy itself (replayed
    /// `initialize`, `notifications/initialized`, heartbeat `ping`).
    ProxyToServer,
}

impl Direction {
    pub fn as_str(&self) -> &'static str {
        match self {
            Direction::ClientToServer => "client_to_server",
            Direction::ServerToProxy => "server_to_proxy",
            Direction::ProxyToClient => "proxy_to_client",
            Direction::ProxyToServer => "proxy_to_server",
        }
    }
}

pub struct Recorder {
    file: std::fs::File,
    started: Instant,
    seq: u64,
}

impl Recorder {
    /// Open (creating if needed) in append mode. Fails fast: if the
    /// user asked for a recording, silently not recording would be
    /// worse than not starting.
    pub fn open(path: &Path) -> Result<Self> {
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .with_context(|| format!("failed to open record file {}", path.display()))?;
        Ok(Self {
            file,
            started: Instant::now(),
            seq: 0,
        })
    }

    fn write_record(&mut self, mut record: Value) {
        self.seq += 1;
        if let Some(obj) = record.as_object_mut() {
            obj.insert("v".into(), json!(1));
            obj.insert("seq".into(), json!(self.seq));
            obj.insert(
                "t_ms".into(),
                json!(self.started.elapsed().as_millis() as u64),
            );
        }
        // Recording must never break the protocol stream: log and
        // carry on if the disk fills up mid-session.
        if let Err(err) = writeln!(self.file, "{record}").and_then(|()| self.file.flush()) {
            tracing::warn!(error = %err, "failed to write session recording");
        }
    }

    pub fn message(&mut self, dir: Direction, generation: u64, message: &Value) {
        self.write_record(json!({
            "kind": "message",
            "dir": dir.as_str(),
            "generation": generation,
            "message": message,
        }));
    }

    pub fn event(&mut self, event: &str, generation: u64, details: Value) {
        let mut record = json!({
            "kind": "event",
            "event": event,
            "generation": generation,
        });
        if let (Some(obj), Some(extra)) = (record.as_object_mut(), details.as_object()) {
            for (key, value) in extra {
                obj.insert(key.clone(), value.clone());
            }
        }
        self.write_record(record);
    }
}

/// One parsed line of a recording file.
#[derive(Debug, Clone)]
pub struct Record {
    pub t_ms: u64,
    pub kind: String,
    pub dir: Option<String>,
    pub event: Option<String>,
    pub message: Option<Value>,
}

/// Parse a whole recording. Blank lines are skipped; malformed lines
/// are an error with the line number (a truncated final line from a
/// crash is tolerated and ignored).
pub fn load_recording(path: &Path) -> Result<Vec<Record>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read recording {}", path.display()))?;
    parse_recording(&text)
}

pub fn parse_recording(text: &str) -> Result<Vec<Record>> {
    let lines: Vec<&str> = text.lines().collect();
    let mut records = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let value: Value = match serde_json::from_str(line) {
            Ok(value) => value,
            Err(err) => {
                // Tolerate a torn final write (proxy/machine died
                // mid-append); anything earlier is real corruption.
                if index + 1 == lines.len() {
                    tracing::warn!("ignoring truncated final recording line");
                    break;
                }
                anyhow::bail!("invalid recording at line {}: {err}", index + 1);
            }
        };
        records.push(Record {
            t_ms: value.get("t_ms").and_then(Value::as_u64).unwrap_or(0),
            kind: value
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            dir: value.get("dir").and_then(Value::as_str).map(str::to_string),
            event: value
                .get("event")
                .and_then(Value::as_str)
                .map(str::to_string),
            message: value.get("message").cloned(),
        });
    }
    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_are_jsonl_with_monotonic_timestamps() {
        let dir = std::env::temp_dir().join(format!("mcp-keepalive-record-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session.jsonl");
        let _ = std::fs::remove_file(&path);

        let mut recorder = Recorder::open(&path).unwrap();
        recorder.event("spawn", 1, json!({"command": ["python3", "s.py"]}));
        recorder.message(
            Direction::ClientToServer,
            1,
            &json!({"jsonrpc":"2.0","id":1,"method":"initialize"}),
        );
        recorder.event("crash", 1, json!({"reason": "EOF"}));
        drop(recorder);

        // Append-safe: reopening continues the file instead of truncating.
        let mut recorder = Recorder::open(&path).unwrap();
        recorder.event("spawn", 2, json!({}));
        drop(recorder);

        let records = load_recording(&path).unwrap();
        assert_eq!(records.len(), 4);
        assert_eq!(records[0].event.as_deref(), Some("spawn"));
        assert_eq!(records[1].dir.as_deref(), Some("client_to_server"));
        assert_eq!(records[2].event.as_deref(), Some("crash"));
        assert!(records.windows(2).all(|w| w[0].t_ms <= w[1].t_ms));
    }

    #[test]
    fn truncated_final_line_is_tolerated() {
        let text = "{\"v\":1,\"seq\":1,\"t_ms\":0,\"kind\":\"event\",\"event\":\"spawn\"}\n{\"v\":1,\"seq\":2,\"t_ms\":";
        let records = parse_recording(text).unwrap();
        assert_eq!(records.len(), 1);
    }

    #[test]
    fn corrupt_middle_line_is_an_error() {
        let text = "{\"kind\":\"event\"}\nnot json\n{\"kind\":\"event\"}\n";
        assert!(parse_recording(text).is_err());
    }
}
