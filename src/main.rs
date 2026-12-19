//! mcp-keepalive — a zero-config hot-reload and session rehydration
//! proxy for Model Context Protocol (MCP) servers.
//!
//! Wrap any existing MCP server command:
//!
//! ```text
//! mcp-keepalive -- npx -y @modelcontextprotocol/server-filesystem /path
//! ```
//!
//! The proxy keeps the client connection alive while the upstream server
//! crashes, restarts, or goes stale across OS sleep/wake: it replays the
//! MCP handshake to the new process and re-delivers buffered and
//! in-flight requests, so tools never vanish mid-session.

mod buffer;
mod jsonrpc;
mod proxy;
mod rehydrator;
mod supervisor;

use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use clap::Parser;
use tracing_subscriber::EnvFilter;

use proxy::ProxyConfig;

#[derive(Debug, Parser)]
#[command(
    name = "mcp-keepalive",
    version,
    about = "Keep MCP servers alive across crashes, restarts, and sleep/wake",
    long_about = "A transparent stdio proxy between an MCP client (Claude Desktop, Cursor, \
Codex, ...) and any MCP server. If the server crashes or disconnects, mcp-keepalive restarts \
it, replays the initialize handshake, and re-delivers buffered and in-flight requests — the \
client session never notices.\n\n\
Example:\n  mcp-keepalive -- npx -y @modelcontextprotocol/server-filesystem /path/to/dir\n\n\
All logs go to stderr (or --log-file); stdout is reserved for MCP protocol traffic. \
Set RUST_LOG to control verbosity (e.g. RUST_LOG=debug)."
)]
struct Args {
    /// Maximum consecutive upstream restart attempts before giving up.
    /// 0 (the default) retries forever with exponential backoff.
    #[arg(long, default_value_t = 0)]
    max_retries: u32,

    /// Idle heartbeat ping interval in milliseconds. The upstream is
    /// restarted if a ping goes unanswered. 0 disables heartbeat pings
    /// (sleep/wake detection stays on).
    #[arg(long, default_value_t = 30_000)]
    heartbeat_ms: u64,

    /// How long client requests may wait in the buffer while the
    /// upstream restarts before they are answered with a JSON-RPC error.
    #[arg(long, default_value_t = 30_000)]
    buffer_timeout_ms: u64,

    /// Write logs to this file instead of stderr.
    #[arg(long)]
    log_file: Option<PathBuf>,

    /// The upstream MCP server command, after `--`.
    #[arg(
        required = true,
        trailing_var_arg = true,
        allow_hyphen_values = true,
        value_name = "COMMAND"
    )]
    command: Vec<String>,
}

/// A cloneable, thread-safe file writer for `tracing-subscriber`.
#[derive(Clone)]
struct SharedFile(Arc<Mutex<std::fs::File>>);

impl Write for SharedFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .map_err(|_| io::Error::other("log file lock poisoned"))?
            .write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0
            .lock()
            .map_err(|_| io::Error::other("log file lock poisoned"))?
            .flush()
    }
}

fn init_logging(log_file: Option<&PathBuf>) -> Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    // Stdout is the MCP protocol stream and must never carry logs.
    match log_file {
        Some(path) => {
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .with_context(|| format!("failed to open log file {}", path.display()))?;
            let writer = SharedFile(Arc::new(Mutex::new(file)));
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_writer(move || writer.clone())
                .with_ansi(false)
                .init();
        }
        None => {
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_writer(io::stderr)
                .init();
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    init_logging(args.log_file.as_ref())?;

    tracing::info!(
        command = %args.command.join(" "),
        max_retries = args.max_retries,
        heartbeat_ms = args.heartbeat_ms,
        buffer_timeout_ms = args.buffer_timeout_ms,
        "mcp-keepalive starting"
    );

    proxy::run(ProxyConfig {
        command: args.command,
        max_retries: args.max_retries,
        heartbeat_ms: args.heartbeat_ms,
        buffer_timeout_ms: args.buffer_timeout_ms,
    })
    .await
}
