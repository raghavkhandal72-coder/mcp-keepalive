//! Opt-in lifecycle notifications: friendly stderr line, terminal
//! bell/chime, and a best-effort webhook.
//!
//! Hard rules:
//! * **Stdout is never touched** — it carries raw JSON-RPC only.
//!   The friendly line and bell go to stderr.
//! * Bell (`--bell`), chime (`--sound`) and webhook
//!   (`--notify-webhook`) are all **off by default**.
//! * Webhook payloads contain only the event name, a timestamp, the
//!   restart count and a sanitized internal reason — never tool
//!   arguments, tool results, headers, or environment values.
//! * Webhook delivery is best-effort and non-blocking: a slow or
//!   dead webhook can never stall or break proxy traffic.

use std::collections::HashMap;
use std::io::Write;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tracing::warn;

/// Minimum gap between repeated notifications of the same event, so
/// a crash loop rings once in a while instead of spamming.
const THROTTLE: Duration = Duration::from_secs(10);
/// Webhook requests give up after this long.
const WEBHOOK_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NotifyEvent {
    Connected,
    Crashed,
    Restarted,
    GaveUp,
}

impl NotifyEvent {
    pub fn as_str(&self) -> &'static str {
        match self {
            NotifyEvent::Connected => "connected",
            NotifyEvent::Crashed => "crashed",
            NotifyEvent::Restarted => "restarted",
            NotifyEvent::GaveUp => "gave_up",
        }
    }

    /// Number of terminal bells for this event under `--bell`.
    /// A successful first connection is silent under `--bell`
    /// (alerts are for problems); `--sound` chimes there instead.
    fn bells(&self) -> usize {
        match self {
            NotifyEvent::Connected => 0,
            NotifyEvent::Crashed => 1,
            NotifyEvent::Restarted => 1,
            NotifyEvent::GaveUp => 3,
        }
    }

    /// Number of terminal bells for this event under `--sound`
    /// (the stronger, opt-in chime).
    fn chimes(&self) -> usize {
        match self {
            NotifyEvent::Connected => 2,
            NotifyEvent::Crashed => 3,
            NotifyEvent::Restarted => 2,
            NotifyEvent::GaveUp => 5,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct NotifyConfig {
    /// Ring the terminal bell on crash/restart/give-up.
    pub bell: bool,
    /// Stronger opt-in chime, including a connect chime.
    pub sound: bool,
    /// POST lifecycle events as JSON to this URL.
    pub webhook: Option<String>,
    /// Suppress the friendly stderr line (bell/webhook unaffected).
    pub quiet: bool,
}

impl NotifyConfig {
    pub fn validate(&self) -> anyhow::Result<()> {
        if let Some(url) = &self.webhook {
            validate_webhook_url(url)?;
        }
        Ok(())
    }
}

/// Webhooks must be HTTPS, except plain HTTP to a loopback host
/// (local dashboards/tests). This keeps event metadata off the
/// wire in cleartext by accident.
pub fn validate_webhook_url(url: &str) -> anyhow::Result<()> {
    if url.starts_with("https://") && url.len() > "https://".len() {
        return Ok(());
    }
    for prefix in ["http://localhost", "http://127.0.0.1", "http://[::1]"] {
        if let Some(rest) = url.strip_prefix(prefix) {
            if rest.is_empty() || rest.starts_with([':', '/', '?', '#']) {
                return Ok(());
            }
        }
    }
    anyhow::bail!(
        "--notify-webhook must be an https:// URL (http:// is allowed only for localhost), got {url:?}"
    )
}

/// Strip control characters, redact obvious credential material and
/// cap the length. Reasons are internal strings, but belt-and-braces:
/// a reason must never become a secret leak.
fn sanitize_reason(reason: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut redact_next = false;
    for word in reason.split_whitespace() {
        let lower = word.to_ascii_lowercase();
        if redact_next {
            out.push("<redacted>".to_string());
            redact_next = false;
            continue;
        }
        if ["bearer", "token", "password", "secret", "api_key", "apikey"]
            .iter()
            .any(|k| lower.trim_end_matches([':', '=']) == *k)
        {
            out.push(word.to_string());
            redact_next = true;
            continue;
        }
        if lower.contains("token=")
            || lower.contains("password=")
            || lower.contains("secret=")
            || lower.contains("api_key=")
        {
            let key = word.split('=').next().unwrap_or("value");
            out.push(format!("{key}=<redacted>"));
            continue;
        }
        out.push(word.chars().filter(|c| !c.is_control()).collect::<String>());
    }
    let mut text = out.join(" ");
    if text.len() > 200 {
        text.truncate(200);
        text.push('…');
    }
    text
}

pub fn payload(event: NotifyEvent, restart_count: u64, reason: Option<&str>) -> Value {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    json!({
        "source": "mcp-keepalive",
        "version": env!("CARGO_PKG_VERSION"),
        "event": event.as_str(),
        "timestamp_unix": timestamp,
        "restart_count": restart_count,
        "reason": reason.map(sanitize_reason),
    })
}

pub struct Notifier {
    config: NotifyConfig,
    client: Option<reqwest::Client>,
    last_sent: Mutex<HashMap<NotifyEvent, Instant>>,
}

impl Notifier {
    pub fn new(config: NotifyConfig) -> Self {
        let client = config.webhook.as_ref().and_then(|_| {
            reqwest::Client::builder()
                .timeout(WEBHOOK_TIMEOUT)
                .connect_timeout(Duration::from_secs(3))
                .build()
                .ok()
        });
        Self {
            config,
            client,
            last_sent: Mutex::new(HashMap::new()),
        }
    }

    fn throttled(&self, event: NotifyEvent) -> bool {
        // Giving up is terminal: always ring, exactly once matters.
        if event == NotifyEvent::GaveUp {
            return false;
        }
        let mut last = self.last_sent.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if let Some(previous) = last.get(&event) {
            if now.duration_since(*previous) < THROTTLE {
                return true;
            }
        }
        last.insert(event, now);
        false
    }

    /// Emit one lifecycle event. Never blocks on the webhook and
    /// never writes to stdout.
    pub fn emit(&self, event: NotifyEvent, restart_count: u64, reason: Option<&str>) {
        if event == NotifyEvent::Connected && !self.config.quiet {
            eprintln!("mcp-keepalive: connected — thank you for connecting 🙏");
        }
        if self.throttled(event) {
            return;
        }
        let bells = if self.config.sound {
            event.chimes()
        } else if self.config.bell {
            event.bells()
        } else {
            0
        };
        if bells > 0 {
            let mut stderr = std::io::stderr().lock();
            let _ = stderr.write_all("\x07".repeat(bells).as_bytes());
            let _ = stderr.flush();
        }
        if let (Some(url), Some(client)) = (&self.config.webhook, &self.client) {
            let url = url.clone();
            let client = client.clone();
            let body = payload(event, restart_count, reason);
            // Fire-and-forget: proxy traffic never waits on this.
            tokio::spawn(async move {
                match client.post(&url).json(&body).send().await {
                    Ok(response) if !response.status().is_success() => {
                        warn!(status = %response.status(), "notify webhook refused event");
                    }
                    Ok(_) => {}
                    Err(err) => {
                        warn!(error = %err, "notify webhook delivery failed (ignored)");
                    }
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webhook_url_must_be_https_or_loopback() {
        assert!(validate_webhook_url("https://hooks.example.com/x").is_ok());
        assert!(validate_webhook_url("http://localhost:9999/hook").is_ok());
        assert!(validate_webhook_url("http://127.0.0.1/hook").is_ok());
        assert!(validate_webhook_url("http://[::1]:8080/").is_ok());
        assert!(validate_webhook_url("http://hooks.example.com/x").is_err());
        assert!(validate_webhook_url("http://localhost.evil.com/x").is_err());
        assert!(validate_webhook_url("ftp://example.com").is_err());
        assert!(validate_webhook_url("https://").is_err());
    }

    #[test]
    fn payload_has_no_tool_data_and_redacts_reasons() {
        let body = payload(
            NotifyEvent::Crashed,
            3,
            Some("upstream died token=supersecret Bearer abc123"),
        );
        let text = body.to_string();
        assert_eq!(body["event"], "crashed");
        assert_eq!(body["restart_count"], 3);
        assert!(!text.contains("supersecret"), "{text}");
        assert!(!text.contains("abc123"), "{text}");
        assert!(body.get("arguments").is_none());
        assert!(body.get("result").is_none());
    }

    #[test]
    fn bell_counts_are_opt_in_shaped() {
        // --bell: problems ring, connect stays silent.
        assert_eq!(NotifyEvent::Connected.bells(), 0);
        assert_eq!(NotifyEvent::Crashed.bells(), 1);
        assert_eq!(NotifyEvent::GaveUp.bells(), 3);
        // --sound: connect chimes too, give-up rings hardest.
        assert!(NotifyEvent::Connected.chimes() > 0);
        assert!(NotifyEvent::GaveUp.chimes() > NotifyEvent::Crashed.chimes());
    }

    #[test]
    fn repeated_events_are_throttled_but_give_up_is_not() {
        let notifier = Notifier::new(NotifyConfig {
            quiet: true,
            ..Default::default()
        });
        assert!(!notifier.throttled(NotifyEvent::Crashed));
        assert!(notifier.throttled(NotifyEvent::Crashed));
        assert!(!notifier.throttled(NotifyEvent::GaveUp));
        assert!(!notifier.throttled(NotifyEvent::GaveUp));
    }

    #[test]
    fn reason_is_sanitized_and_capped() {
        let long = "x".repeat(500);
        assert!(sanitize_reason(&long).len() <= 205);
        assert_eq!(sanitize_reason("a\x07b\nc"), "ab c");
    }
}
