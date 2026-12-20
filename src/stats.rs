//! Runtime statistics, optionally mirrored to a JSON file
//! (`--stats-file`) so dashboards, health checks, and shell prompts
//! can see restart counts and traffic without scraping logs.
//!
//! The file is rewritten atomically (temp file + rename) on lifecycle
//! events, at most once per second from the proxy tick, and once more
//! on shutdown — readers never see a torn write.

use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;

#[derive(Debug)]
pub struct Stats {
    started_at: Instant,
    pub restarts: u64,
    pub requests_forwarded: u64,
    pub responses_forwarded: u64,
    pub requests_replayed: u64,
    pub buffered_expired: u64,
    pub heartbeat_pings: u64,
    pub last_death_reason: Option<String>,
    last_write: Option<Instant>,
}

impl Default for Stats {
    fn default() -> Self {
        Self::new()
    }
}

impl Stats {
    pub fn new() -> Self {
        Self {
            started_at: Instant::now(),
            restarts: 0,
            requests_forwarded: 0,
            responses_forwarded: 0,
            requests_replayed: 0,
            buffered_expired: 0,
            heartbeat_pings: 0,
            last_death_reason: None,
            last_write: None,
        }
    }

    pub fn uptime(&self) -> Duration {
        self.started_at.elapsed()
    }

    /// JSON snapshot. `state` is "ready" | "down" | "rehydrating".
    pub fn snapshot_json(&self, state: &str, generation: u64) -> String {
        #[derive(Serialize)]
        struct Snapshot<'a> {
            version: &'a str,
            pid: u32,
            state: &'a str,
            generation: u64,
            uptime_secs: u64,
            restarts: u64,
            requests_forwarded: u64,
            responses_forwarded: u64,
            requests_replayed: u64,
            buffered_expired: u64,
            heartbeat_pings: u64,
            last_death_reason: Option<&'a str>,
            updated_at_unix: u64,
        }
        let snapshot = Snapshot {
            version: env!("CARGO_PKG_VERSION"),
            pid: std::process::id(),
            state,
            generation,
            uptime_secs: self.uptime().as_secs(),
            restarts: self.restarts,
            requests_forwarded: self.requests_forwarded,
            responses_forwarded: self.responses_forwarded,
            requests_replayed: self.requests_replayed,
            buffered_expired: self.buffered_expired,
            heartbeat_pings: self.heartbeat_pings,
            last_death_reason: self.last_death_reason.as_deref(),
            updated_at_unix: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
        };
        serde_json::to_string_pretty(&snapshot).unwrap_or_else(|_| "{}".to_string())
    }

    /// Write the snapshot atomically. Errors are returned for the
    /// caller to log; a stats failure must never kill the proxy.
    pub fn write_to(&mut self, path: &Path, state: &str, generation: u64) -> std::io::Result<()> {
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, self.snapshot_json(state, generation))?;
        std::fs::rename(&tmp, path)?;
        self.last_write = Some(Instant::now());
        Ok(())
    }

    /// True when the periodic (tick-driven) write is due.
    pub fn write_due(&self) -> bool {
        self.last_write
            .map_or(true, |at| at.elapsed() >= Duration::from_secs(1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_is_valid_json_with_counters() {
        let mut stats = Stats::new();
        stats.restarts = 2;
        stats.requests_forwarded = 10;
        stats.last_death_reason = Some("crashed".into());
        let value: serde_json::Value =
            serde_json::from_str(&stats.snapshot_json("ready", 3)).unwrap();
        assert_eq!(value["state"], "ready");
        assert_eq!(value["generation"], 3);
        assert_eq!(value["restarts"], 2);
        assert_eq!(value["requests_forwarded"], 10);
        assert_eq!(value["last_death_reason"], "crashed");
        assert!(value["pid"].as_u64().unwrap() > 0);
    }

    #[test]
    fn write_to_is_atomic_and_readable() {
        let dir = std::env::temp_dir().join(format!("mcp-keepalive-stats-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("stats.json");
        let mut stats = Stats::new();
        stats.write_to(&path, "down", 1).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["state"], "down");
        assert!(!dir.join("stats.json.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
