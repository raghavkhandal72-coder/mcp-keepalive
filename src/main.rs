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

mod bench;
mod buffer;
mod check;
mod config;
mod demo;
mod doctor;
mod http;
mod init;
mod jsonrpc;
mod notify;
mod proxy;
mod record;
mod rehydrator;
mod replay;
mod stats;
mod supervisor;
mod tui;

use std::fs::OpenOptions;
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use clap::{Parser, ValueEnum};
use tracing_subscriber::EnvFilter;

use proxy::ProxyConfig;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum LogFormat {
    Text,
    Json,
}

impl LogFormat {
    fn parse(value: &str) -> anyhow::Result<Self> {
        match value {
            "text" => Ok(Self::Text),
            "json" => Ok(Self::Json),
            other => anyhow::bail!("log-format must be \"text\" or \"json\", got {other:?}"),
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "mcp-keepalive",
    version,
    about = "Keep MCP servers alive across crashes, restarts, and sleep/wake",
    long_about = "A transparent stdio proxy between an MCP client (Claude Desktop, Cursor, \
Codex, ...) and any MCP server. If the server crashes or disconnects, mcp-keepalive restarts \
it, replays the initialize handshake, and re-delivers buffered and in-flight requests — the \
client session never notices.\n\n\
Auto-setup (wrap every server in your client config):\n  mcp-keepalive init --client cursor\n\nView a recorded session in a 2-pane TUI:\n  mcp-keepalive tui --replay session.jsonl\n\nExample:\n  mcp-keepalive -- npx -y @modelcontextprotocol/server-filesystem /path/to/dir\n\n\
Validate a server before wiring it up:\n  mcp-keepalive --check -- python my_server.py\n\n\
Diagnose a broken setup step by step (PATH, spawn, handshake, tools, shutdown):\n  mcp-keepalive doctor -- python my_server.py\n\n\
Measure cold-start latency over repeated fresh connections:\n  mcp-keepalive bench --rounds 20 -- python my_server.py\n\n\
Record a session and replay it later without an AI client:\n  \
mcp-keepalive --record session.jsonl -- python my_server.py\n  \
mcp-keepalive --replay session.jsonl -- python my_server.py\n\n\
All logs go to stderr (or --log-file); stdout is reserved for MCP protocol traffic. \
Set RUST_LOG to control verbosity (e.g. RUST_LOG=debug)."
)]
struct Args {
    /// Maximum consecutive upstream restart attempts before giving up.
    /// 0 retries forever with exponential backoff. [default: 0]
    #[arg(long)]
    max_retries: Option<u32>,

    /// Idle heartbeat ping interval in milliseconds. The upstream is
    /// restarted if a ping goes unanswered. 0 disables heartbeat pings
    /// (sleep/wake detection stays on). [default: 30000]
    #[arg(long)]
    heartbeat_ms: Option<u64>,

    /// How long client requests may wait in the buffer while the
    /// upstream restarts before they are answered with a JSON-RPC error.
    /// [default: 30000]
    #[arg(long)]
    buffer_timeout_ms: Option<u64>,

    /// Crash-loop protection: maximum restarts in any rolling
    /// 60-second window before giving up. 0 = unlimited. [default: 0]
    #[arg(long)]
    max_restarts_per_minute: Option<u32>,

    /// Random extra restart delay (0..=N ms) added to backoff, so
    /// many proxies do not restart a shared server in sync.
    /// [default: 0]
    #[arg(long)]
    jitter_ms: Option<u64>,

    /// Permit automatic retries of this exact tool after an uncertain delivery.
    /// Repeat only for tools that can safely execute more than once.
    #[arg(long = "replay-tool", value_name = "NAME")]
    replay_tools: Vec<String>,

    /// Set an environment variable for the upstream server
    /// (KEY=VALUE). Repeatable; overrides the inherited environment
    /// and config-file values.
    #[arg(long = "env", value_name = "KEY=VALUE")]
    env: Vec<String>,

    /// Write a JSON stats snapshot (restarts, requests, uptime,
    /// state) to this file, updated on lifecycle events and shutdown.
    #[arg(long)]
    stats_file: Option<PathBuf>,

    /// Write logs to this file instead of stderr.
    #[arg(long)]
    log_file: Option<PathBuf>,

    /// Log format: human-readable text or structured JSON lines.
    #[arg(long, value_enum)]
    log_format: Option<LogFormat>,

    /// JSON config file with any of the options above (kebab-case
    /// keys) plus "env" and "command". CLI flags override the file.
    #[arg(long)]
    config: Option<PathBuf>,

    /// Health-check mode: spawn the server once, run initialize +
    /// tools/list, print a report, and exit 0 (healthy) or 1.
    #[arg(long)]
    check: bool,

    /// Timeout for --check handshake steps, in milliseconds.
    /// [default: 10000]
    #[arg(long)]
    check_timeout_ms: Option<u64>,

    /// Record the session to this JSONL file (append mode): every
    /// JSON-RPC message in both directions plus spawn/crash/restart/
    /// replay lifecycle events, with monotonic timestamps.
    /// WARNING: recordings contain raw tool arguments and results —
    /// treat them as potentially secret. See docs/RECORDING.md.
    #[arg(long, conflicts_with_all = ["check", "replay"])]
    record: Option<PathBuf>,

    /// Replay a recorded session against a fresh server command:
    /// re-sends the recorded client traffic, compares responses,
    /// prints a report, exits 0 (matched) or 1 (diverged).
    /// WARNING: replay re-executes real tool calls.
    #[arg(long, conflicts_with = "check")]
    replay: Option<PathBuf>,

    /// Replay timing factor: recorded gaps are divided by this
    /// (1 = realtime, 0 = no delays). Each gap is capped at 1 s.
    /// [default: 10]
    #[arg(long)]
    replay_speed: Option<f64>,

    /// Per-response timeout during --replay, in milliseconds.
    /// [default: 10000]
    #[arg(long)]
    replay_timeout_ms: Option<u64>,

    /// Streamable HTTP transport: proxy to a remote MCP server at
    /// this URL instead of spawning a stdio command. Session id is
    /// preserved; on connection loss or session expiry the proxy
    /// re-initializes and replays the failed request.
    /// Example: mcp-keepalive --http https://example.com/mcp
    #[arg(long, value_name = "URL", conflicts_with_all = ["check", "replay"])]
    http: Option<String>,

    /// Ring the terminal bell (stderr) when the upstream crashes,
    /// restarts, or the proxy gives up. Off by default; stdout is
    /// never touched.
    #[arg(long)]
    bell: bool,

    /// Stronger opt-in chime: bells on connect (thank-you chime),
    /// crash, restart, and give-up. Off by default.
    #[arg(long)]
    sound: bool,

    /// POST lifecycle events (connected/crashed/restarted/gave_up)
    /// as JSON to this URL. Best-effort, throttled, and never
    /// includes tool arguments/results or secrets. https:// only
    /// (http:// allowed for localhost).
    #[arg(long, value_name = "URL")]
    notify_webhook: Option<String>,

    /// Suppress the friendly "connected — thank you" stderr line.
    /// Does not affect --bell/--sound/--notify-webhook.
    #[arg(long)]
    quiet: bool,

    /// Extra HTTP header for --http mode ("Name: Value"), e.g.
    /// --http-header "Authorization: Bearer …". Repeatable.
    #[arg(long = "http-header", value_name = "NAME: VALUE")]
    http_headers: Vec<String>,

    /// The upstream MCP server command, after `--`. May be omitted
    /// when the config file provides "command" or --http is used.
    #[arg(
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

fn init_logging(log_file: Option<&PathBuf>, format: LogFormat) -> Result<()> {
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
            let builder = tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_writer(move || writer.clone())
                .with_ansi(false);
            match format {
                LogFormat::Text => builder.init(),
                LogFormat::Json => builder.json().init(),
            }
        }
        None => {
            // NO_COLOR or non-TTY stderr: no ANSI escapes in logs.
            let ansi = std::env::var_os("NO_COLOR").is_none() && io::stderr().is_terminal();
            let builder = tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_ansi(ansi)
                .with_writer(io::stderr);
            match format {
                LogFormat::Text => builder.init(),
                LogFormat::Json => builder.json().init(),
            }
        }
    }
    Ok(())
}

/// `mcp-keepalive init --client <claude|cursor|codex|vscode>` —
/// wrap every MCP server in the client's config with mcp-keepalive.
#[derive(Debug, Parser)]
#[command(
    name = "mcp-keepalive init",
    about = "Wrap all MCP servers in a client config with mcp-keepalive (backs up the config first)"
)]
struct InitArgs {
    /// MCP client whose config to update.
    #[arg(long, value_enum)]
    client: init::Client,
    /// Config file path (default: the client's standard location).
    #[arg(long)]
    config: Option<PathBuf>,
    /// Show what would change without writing anything.
    #[arg(long)]
    dry_run: bool,
}

/// `mcp-keepalive tui --replay <session.jsonl> [--stats-file <path>]`
/// — 2-pane terminal viewer for a recorded session.
#[derive(Debug, Parser)]
#[command(
    name = "mcp-keepalive tui",
    about = "View a recorded session (timeline + event JSON + stats) in a 2-pane TUI"
)]
struct TuiArgs {
    /// Recorded session file from `--record`.
    #[arg(long)]
    replay: Option<PathBuf>,
    /// Stats JSON file from `--stats-file` to show live state.
    #[arg(long)]
    stats_file: Option<PathBuf>,
}

/// `mcp-keepalive doctor [--http URL] [--json] -- <server command...>`
/// — step-by-step diagnosis with PASS/WARN/FAIL and fix hints.
#[derive(Debug, Parser)]
#[command(
    name = "mcp-keepalive doctor",
    about = "Diagnose an MCP server step by step: command on PATH, spawn, initialize latency, tools/list, ping, clean shutdown — with fix hints"
)]
struct DoctorArgs {
    /// Diagnose a Streamable HTTP endpoint instead of a stdio command.
    #[arg(long, value_name = "URL")]
    http: Option<String>,
    /// Extra HTTP header for --http ("Name: Value"). Repeatable.
    #[arg(long = "http-header", value_name = "NAME: VALUE")]
    http_headers: Vec<String>,
    /// Set an environment variable for the server (KEY=VALUE). Repeatable.
    #[arg(long = "env", value_name = "KEY=VALUE")]
    env: Vec<String>,
    /// Per-step timeout in milliseconds. [default: 10000]
    #[arg(long)]
    timeout_ms: Option<u64>,
    /// How long to wait for clean shutdown after stdin closes. [default: 3000]
    #[arg(long)]
    shutdown_timeout_ms: Option<u64>,
    /// Emit the report as JSON (for CI) instead of text.
    #[arg(long)]
    json: bool,
    /// The MCP server command to diagnose, after `--`.
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        value_name = "COMMAND"
    )]
    command: Vec<String>,
}

/// `mcp-keepalive bench [--rounds N] [--http URL] [--json] -- <server command...>`
/// — repeated cold-start latency (initialize/tools/list/ping).
#[derive(Debug, Parser)]
#[command(
    name = "mcp-keepalive bench",
    about = "Benchmark MCP cold start: N fresh connections, initialize/tools/list/ping latency min/median/p95/max + success rate"
)]
struct BenchArgs {
    /// Number of fresh-connection rounds. [default: 10]
    #[arg(long)]
    rounds: Option<usize>,
    /// Bench a Streamable HTTP endpoint instead of a stdio command.
    #[arg(long, value_name = "URL")]
    http: Option<String>,
    /// Extra HTTP header for --http ("Name: Value"). Repeatable.
    #[arg(long = "http-header", value_name = "NAME: VALUE")]
    http_headers: Vec<String>,
    /// Set an environment variable for the server (KEY=VALUE). Repeatable.
    #[arg(long = "env", value_name = "KEY=VALUE")]
    env: Vec<String>,
    /// Per-phase timeout in milliseconds. [default: 10000]
    #[arg(long)]
    timeout_ms: Option<u64>,
    /// Emit the report as JSON (for CI) instead of text.
    #[arg(long)]
    json: bool,
    /// The MCP server command to bench, after `--`.
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        value_name = "COMMAND"
    )]
    command: Vec<String>,
}

#[tokio::main]
async fn main() -> Result<()> {
    if std::env::args().nth(1).as_deref() == Some("completions") {
        use clap::CommandFactory;
        let shell: clap_complete::Shell = std::env::args()
            .nth(2)
            .as_deref()
            .unwrap_or("bash")
            .parse()
            .unwrap_or(clap_complete::Shell::Bash);
        clap_complete::generate(
            shell,
            &mut Args::command(),
            "mcp-keepalive",
            &mut std::io::stdout(),
        );
        return Ok(());
    }
    // `init` is a subcommand; everything else is the proxy CLI above
    // (whose trailing server command would swallow a clap subcommand).
    if std::env::args().nth(1).as_deref() == Some("init") {
        let init_args = InitArgs::parse_from(
            std::iter::once("mcp-keepalive init".to_string()).chain(std::env::args().skip(2)),
        );
        let opts = init::InitOptions {
            client: init_args.client,
            config: init_args.config,
            dry_run: init_args.dry_run,
            wrap_prefix: Vec::new(),
        };
        let report = init::run_init("mcp-keepalive", &opts)?;
        print!("{}", init::render_report("mcp-keepalive", &opts, &report));
        return Ok(());
    }
    if std::env::args().nth(1).as_deref() == Some("demo") {
        return demo::run();
    }
    // `doctor` is a diagnostic subcommand, intercepted like `init`
    // so the trailing server command is parsed as doctor's own.
    if std::env::args().nth(1).as_deref() == Some("doctor") {
        let doctor_args = DoctorArgs::parse_from(
            std::iter::once("mcp-keepalive doctor".to_string()).chain(std::env::args().skip(2)),
        );
        anyhow::ensure!(
            doctor_args.http.is_some() != !doctor_args.command.is_empty(),
            "usage: mcp-keepalive doctor -- <server command...>  OR  \
             mcp-keepalive doctor --http <url>"
        );
        let opts = doctor::DoctorOptions {
            timeout: std::time::Duration::from_millis(doctor_args.timeout_ms.unwrap_or(10_000)),
            shutdown_timeout: std::time::Duration::from_millis(
                doctor_args.shutdown_timeout_ms.unwrap_or(3_000),
            ),
        };
        let report = if let Some(url) = &doctor_args.http {
            let mut headers = Vec::new();
            for raw in &doctor_args.http_headers {
                let (name, value) = raw.split_once(':').ok_or_else(|| {
                    anyhow::anyhow!("--http-header must be \"Name: Value\", got {raw:?}")
                })?;
                headers.push((name.trim().to_owned(), value.trim().to_owned()));
            }
            doctor::run_doctor_http(url, &headers, &opts).await
        } else {
            let mut env = Vec::new();
            for pair in &doctor_args.env {
                env.push(config::parse_env_pair(pair)?);
            }
            doctor::run_doctor_stdio(&doctor_args.command, &env, &opts).await
        };
        if doctor_args.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&report.to_json()).unwrap()
            );
        } else {
            print!("{}", report.render());
        }
        if report.failed() {
            std::process::exit(1);
        }
        return Ok(());
    }
    // `bench` is a diagnostic subcommand, intercepted like `doctor`.
    if std::env::args().nth(1).as_deref() == Some("bench") {
        let bench_args = BenchArgs::parse_from(
            std::iter::once("mcp-keepalive bench".to_string()).chain(std::env::args().skip(2)),
        );
        anyhow::ensure!(
            bench_args.http.is_some() != !bench_args.command.is_empty(),
            "usage: mcp-keepalive bench -- <server command...>  OR  \
             mcp-keepalive bench --http <url>"
        );
        let rounds = bench_args.rounds.unwrap_or(10);
        anyhow::ensure!(
            (1..=1000).contains(&rounds),
            "--rounds must be between 1 and 1000, got {rounds}"
        );
        let opts = bench::BenchOptions {
            rounds,
            timeout: std::time::Duration::from_millis(bench_args.timeout_ms.unwrap_or(10_000)),
        };
        let report = if let Some(url) = &bench_args.http {
            let mut headers = Vec::new();
            for raw in &bench_args.http_headers {
                let (name, value) = raw.split_once(':').ok_or_else(|| {
                    anyhow::anyhow!("--http-header must be \"Name: Value\", got {raw:?}")
                })?;
                headers.push((name.trim().to_owned(), value.trim().to_owned()));
            }
            bench::run_bench_http(url, &headers, &opts).await
        } else {
            let mut env = Vec::new();
            for pair in &bench_args.env {
                env.push(config::parse_env_pair(pair)?);
            }
            bench::run_bench_stdio(&bench_args.command, &env, &opts).await
        };
        if bench_args.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&report.to_json()).unwrap()
            );
        } else {
            print!("{}", report.render());
        }
        if report.failed() {
            std::process::exit(1);
        }
        return Ok(());
    }
    // `tui` is a human-only viewer subcommand, intercepted like
    // `init` so proxy mode (and its stdout) is never touched.
    if std::env::args().nth(1).as_deref() == Some("tui") {
        let tui_args = TuiArgs::parse_from(
            std::iter::once("mcp-keepalive tui".to_string()).chain(std::env::args().skip(2)),
        );
        if tui_args.replay.is_none() && tui_args.stats_file.is_none() {
            anyhow::bail!("tui needs --replay <session.jsonl> and/or --stats-file <path>");
        }
        return tui::run(tui_args.replay.as_deref(), tui_args.stats_file.as_deref());
    }
    let args = Args::parse();
    let file = match &args.config {
        Some(path) => config::FileConfig::load(path)?,
        None => config::FileConfig::default(),
    };

    // CLI flags override config-file values, which override defaults.
    let max_retries = args.max_retries.or(file.max_retries).unwrap_or(0);
    let heartbeat_ms = args.heartbeat_ms.or(file.heartbeat_ms).unwrap_or(30_000);
    let buffer_timeout_ms = args
        .buffer_timeout_ms
        .or(file.buffer_timeout_ms)
        .unwrap_or(30_000);
    let max_restarts_per_minute = args
        .max_restarts_per_minute
        .or(file.max_restarts_per_minute)
        .unwrap_or(0);
    let jitter_ms = args.jitter_ms.or(file.jitter_ms).unwrap_or(0);
    let log_file = args
        .log_file
        .clone()
        .or_else(|| file.log_file.as_ref().map(PathBuf::from));
    let stats_file = args
        .stats_file
        .clone()
        .or_else(|| file.stats_file.as_ref().map(PathBuf::from));
    let record_file = args
        .record
        .clone()
        .or_else(|| file.record.as_ref().map(PathBuf::from));
    let log_format = match args.log_format {
        Some(format) => format,
        None => match &file.log_format {
            Some(value) => LogFormat::parse(value)?,
            None => LogFormat::Text,
        },
    };
    let command = if args.command.is_empty() {
        file.command.clone()
    } else {
        args.command.clone()
    };
    anyhow::ensure!(
        !command.is_empty() || args.http.is_some(),
        "no upstream command given (expected `mcp-keepalive -- <command>...`, \
         `mcp-keepalive --http <url>`, or a \"command\" array in --config)"
    );
    anyhow::ensure!(
        args.http.is_none() || command.is_empty(),
        "--http takes no server command (got both a URL and `{}`)",
        command.join(" ")
    );

    // Config env first, then --env overrides on top.
    let mut env: Vec<(String, String)> = file.env.clone().into_iter().collect();
    for pair in &args.env {
        let (key, value) = config::parse_env_pair(pair)?;
        env.retain(|(existing, _)| existing != &key);
        env.push((key, value));
    }

    let notify = notify::NotifyConfig {
        bell: args.bell || file.bell.unwrap_or(false),
        sound: args.sound || file.sound.unwrap_or(false),
        webhook: args
            .notify_webhook
            .clone()
            .or_else(|| file.notify_webhook.clone()),
        quiet: args.quiet || file.quiet.unwrap_or(false),
    };
    notify.validate()?;

    init_logging(log_file.as_ref(), log_format)?;

    if let Some(url) = &args.http {
        let mut headers = Vec::new();
        for raw in &args.http_headers {
            let (name, value) = raw.split_once(':').ok_or_else(|| {
                anyhow::anyhow!("--http-header must be \"Name: Value\", got {raw:?}")
            })?;
            headers.push((name.trim().to_owned(), value.trim().to_owned()));
        }
        let result = http::run(http::HttpConfig {
            replay_tools: args.replay_tools,
            url: url.clone(),
            headers,
            max_retries,
            heartbeat_ms,
            buffer_timeout_ms,
            jitter_ms,
            stats_file,
            record_file,
            notify,
        })
        .await;
        if let Err(err) = result {
            eprintln!("Error: {err:#}");
            std::process::exit(1);
        }
        return Ok(());
    }

    if let Some(recording) = &args.replay {
        let speed = args.replay_speed.unwrap_or(10.0);
        anyhow::ensure!(speed >= 0.0, "--replay-speed must be >= 0");
        let report = replay::run_replay(
            recording,
            &command,
            &env,
            replay::ReplayOptions {
                speed,
                timeout: std::time::Duration::from_millis(args.replay_timeout_ms.unwrap_or(10_000)),
            },
        )
        .await?;
        println!("{}", report.render(recording, &command));
        if !report.passed() {
            std::process::exit(1);
        }
        return Ok(());
    }

    if args.check {
        let timeout = std::time::Duration::from_millis(args.check_timeout_ms.unwrap_or(10_000));
        let report = check::run_check(&command, &env, timeout).await?;
        println!("{}", report.render(&command));
        return Ok(());
    }

    tracing::info!(
        command = %command.join(" "),
        max_retries,
        heartbeat_ms,
        buffer_timeout_ms,
        max_restarts_per_minute,
        jitter_ms,
        "mcp-keepalive starting"
    );

    let result = proxy::run(ProxyConfig {
        replay_tools: args.replay_tools,
        command,
        max_retries,
        heartbeat_ms,
        buffer_timeout_ms,
        env,
        stats_file,
        max_restarts_per_minute,
        jitter_ms,
        record_file,
        notify,
    })
    .await;
    if let Err(err) = result {
        // Exit explicitly: the client-stdin reader task may still be
        // blocked on a live client pipe, and dropping the Tokio
        // runtime would hang instead of reporting the failure.
        eprintln!("Error: {err:#}");
        std::process::exit(1);
    }
    Ok(())
}
