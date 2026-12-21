//! Optional JSON config file (`--config`). CLI flags override file
//! values; the wrapped command may also live in the file, which is
//! handy for long server commands with many environment variables.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct FileConfig {
    pub max_retries: Option<u32>,
    pub heartbeat_ms: Option<u64>,
    pub buffer_timeout_ms: Option<u64>,
    pub max_restarts_per_minute: Option<u32>,
    pub jitter_ms: Option<u64>,
    pub log_file: Option<String>,
    pub log_format: Option<String>,
    pub stats_file: Option<String>,
    /// Session recording file (JSONL), as with `--record`.
    pub record: Option<String>,
    /// Ring the terminal bell on crash/restart/give-up (`--bell`).
    pub bell: Option<bool>,
    /// Stronger opt-in chime (`--sound`).
    pub sound: Option<bool>,
    /// Suppress the friendly connected line (`--quiet`).
    pub quiet: Option<bool>,
    /// Lifecycle webhook URL (`--notify-webhook`).
    pub notify_webhook: Option<String>,
    /// Environment variables set (or overridden) for the upstream.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Upstream command as an argv array, e.g. `["npx", "-y", "server"]`.
    #[serde(default)]
    pub command: Vec<String>,
}

impl FileConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read config file {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("invalid config file {}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Self> {
        Ok(serde_json::from_str(text)?)
    }
}

/// Parse a `--env KEY=VALUE` pair. The value may contain `=`; the key
/// must be a valid environment variable name.
pub fn parse_env_pair(pair: &str) -> Result<(String, String)> {
    let (key, value) = pair
        .split_once('=')
        .with_context(|| format!("--env expects KEY=VALUE, got {pair:?}"))?;
    anyhow::ensure!(
        !key.is_empty()
            && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            && !key.chars().next().is_some_and(|c| c.is_ascii_digit()),
        "--env key {key:?} is not a valid environment variable name"
    );
    Ok((key.to_string(), value.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_full_config() {
        let cfg = FileConfig::parse(
            r#"{
              "max-retries": 5,
              "heartbeat-ms": 10000,
              "max-restarts-per-minute": 6,
              "env": {"API_KEY": "secret", "DEBUG": "1"},
              "command": ["python3", "server.py"]
            }"#,
        )
        .unwrap();
        assert_eq!(cfg.max_retries, Some(5));
        assert_eq!(cfg.heartbeat_ms, Some(10_000));
        assert_eq!(cfg.max_restarts_per_minute, Some(6));
        assert_eq!(cfg.env.get("API_KEY").map(String::as_str), Some("secret"));
        assert_eq!(cfg.command, vec!["python3", "server.py"]);
    }

    #[test]
    fn rejects_unknown_keys_and_bad_json() {
        assert!(FileConfig::parse(r#"{"nope": 1}"#).is_err());
        assert!(FileConfig::parse("{not json").is_err());
    }

    #[test]
    fn env_pairs_parse_and_validate() {
        assert_eq!(
            parse_env_pair("KEY=a=b=c").unwrap(),
            ("KEY".into(), "a=b=c".into())
        );
        assert!(parse_env_pair("NOEQUALS").is_err());
        assert!(parse_env_pair("1BAD=x").is_err());
        assert!(parse_env_pair("=x").is_err());
    }
}
