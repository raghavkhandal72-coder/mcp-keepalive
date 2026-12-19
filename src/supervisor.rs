//! Upstream process supervision: spawning, exponential-backoff restarts,
//! and OS sleep/wake gap detection.

use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};

/// A freshly spawned upstream server with piped stdio.
pub struct UpstreamProcess {
    pub child: Child,
    pub stdin: ChildStdin,
    pub stdout: ChildStdout,
    pub stderr: ChildStderr,
}

/// Spawn the upstream MCP server command. Stdout/stderr/stdin are all
/// piped: stdout is the protocol stream, stderr is forwarded to our own
/// stderr/log, and `kill_on_drop` guarantees no orphaned servers.
pub fn spawn_upstream(command: &[String]) -> Result<UpstreamProcess> {
    let (program, args) = command
        .split_first()
        .context("no upstream command given (expected `mcp-keepalive -- <command>...`)")?;

    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("failed to spawn upstream MCP server: {}", command.join(" ")))?;

    let stdin = child.stdin.take().context("upstream stdin unavailable")?;
    let stdout = child.stdout.take().context("upstream stdout unavailable")?;
    let stderr = child.stderr.take().context("upstream stderr unavailable")?;

    Ok(UpstreamProcess {
        child,
        stdin,
        stdout,
        stderr,
    })
}

/// Terminate an upstream child and reap it, without hanging forever on a
/// process that ignores termination.
pub async fn shutdown_child(child: &mut Child) {
    if let Ok(Some(_)) = child.try_wait() {
        return; // Already exited.
    }
    let _ = child.kill().await;
    let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
}

/// Exponential backoff for restarts: 100ms, 200ms, 400ms, … capped at 5s.
/// `max_retries == 0` means retry forever (the keepalive default).
#[derive(Debug)]
pub struct Backoff {
    attempt: u32,
    max_retries: u32,
}

impl Backoff {
    pub fn new(max_retries: u32) -> Self {
        Self {
            attempt: 0,
            max_retries,
        }
    }

    /// Record a restart attempt and return how long to wait before it,
    /// or `None` if the retry budget is exhausted.
    pub fn next_delay(&mut self) -> Option<Duration> {
        self.attempt += 1;
        if self.max_retries > 0 && self.attempt > self.max_retries {
            return None;
        }
        let shift = (self.attempt - 1).min(6); // 100ms << 6 = 6.4s, capped below.
        let millis = (100u64 << shift).min(5_000);
        Some(Duration::from_millis(millis))
    }

    /// A healthy session (successful rehydration, or a long uptime)
    /// earns a fresh retry budget.
    pub fn reset(&mut self) {
        self.attempt = 0;
    }

    pub fn attempt(&self) -> u32 {
        self.attempt
    }
}

/// Detects OS sleep/wake (or a large wall-clock jump) by comparing wall
/// time against monotonic time between ticks. On Linux and macOS the
/// monotonic clock pauses during suspend while wall time advances, so a
/// large divergence means the machine slept — exactly when MCP servers
/// tend to come back with dead sockets and stale state. The proxy
/// proactively restarts the upstream when this fires.
#[derive(Debug)]
pub struct WakeDetector {
    last_wall: SystemTime,
    last_mono: Instant,
    threshold: Duration,
}

impl WakeDetector {
    pub fn new(threshold: Duration) -> Self {
        Self {
            last_wall: SystemTime::now(),
            last_mono: Instant::now(),
            threshold,
        }
    }

    /// Call on a regular tick. Returns the approximate sleep duration if
    /// a wake gap was detected since the previous call.
    pub fn check(&mut self) -> Option<Duration> {
        let wall_now = SystemTime::now();
        let mono_now = Instant::now();
        let wall_elapsed = wall_now
            .duration_since(self.last_wall)
            .unwrap_or(Duration::ZERO);
        let mono_elapsed = mono_now.duration_since(self.last_mono);
        self.last_wall = wall_now;
        self.last_mono = mono_now;

        let gap = wall_elapsed.checked_sub(mono_elapsed)?;
        if gap >= self.threshold {
            Some(gap)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_and_caps() {
        let mut backoff = Backoff::new(0);
        assert_eq!(backoff.next_delay(), Some(Duration::from_millis(100)));
        assert_eq!(backoff.next_delay(), Some(Duration::from_millis(200)));
        assert_eq!(backoff.next_delay(), Some(Duration::from_millis(400)));
        for _ in 0..10 {
            let delay = backoff.next_delay().unwrap();
            assert!(delay <= Duration::from_millis(5_000));
        }
    }

    #[test]
    fn backoff_respects_max_retries_and_reset() {
        let mut backoff = Backoff::new(2);
        assert!(backoff.next_delay().is_some());
        assert!(backoff.next_delay().is_some());
        assert!(backoff.next_delay().is_none());
        backoff.reset();
        assert_eq!(backoff.attempt(), 0);
        assert!(backoff.next_delay().is_some());
    }

    #[test]
    fn wake_detector_is_quiet_without_a_gap() {
        let mut detector = WakeDetector::new(Duration::from_secs(15));
        assert!(detector.check().is_none());
    }
}
