//! `bench` subcommand: repeated cold-start latency measurement for
//! an MCP server.
//!
//! ```text
//! mcp-keepalive bench --rounds 20 -- npx -y @modelcontextprotocol/server-filesystem /path
//! mcp-keepalive bench --http https://example.com/mcp --json
//! ```
//!
//! Each round is a fresh connection (new process for stdio, new
//! session for HTTP) running `initialize` → `tools/list` → `ping`,
//! so the numbers are honest cold-start latencies, not warm-cache
//! repeats. Reports min / median / p95 / max per phase plus success
//! rates and a plain-language verdict. Exit 0 only when every round
//! fully succeeded, 1 otherwise — usable as a CI latency gate.
//!
//! Bench is a human/CI diagnostic, not proxy mode: the report goes
//! to stdout and no client is attached.

use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

use crate::doctor;
use crate::supervisor;

#[derive(Debug, Clone, Default)]
pub struct PhaseStats {
    pub samples_ms: Vec<f64>,
    pub failures: usize,
}

impl PhaseStats {
    fn record(&mut self, started: Instant) {
        self.samples_ms
            .push(started.elapsed().as_secs_f64() * 1000.0);
    }
    fn sorted(&self) -> Vec<f64> {
        let mut v = self.samples_ms.clone();
        v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        v
    }
    pub fn min(&self) -> Option<f64> {
        self.sorted().first().copied()
    }
    pub fn max(&self) -> Option<f64> {
        self.sorted().last().copied()
    }
    pub fn median(&self) -> Option<f64> {
        let v = self.sorted();
        if v.is_empty() {
            return None;
        }
        let mid = v.len() / 2;
        Some(if v.len() % 2 == 1 {
            v[mid]
        } else {
            (v[mid - 1] + v[mid]) / 2.0
        })
    }
    /// Nearest-rank p95.
    pub fn p95(&self) -> Option<f64> {
        let v = self.sorted();
        if v.is_empty() {
            return None;
        }
        let rank = ((0.95 * v.len() as f64).ceil() as usize).clamp(1, v.len());
        Some(v[rank - 1])
    }
    fn success_rate(&self, rounds: usize) -> f64 {
        if rounds == 0 {
            0.0
        } else {
            self.samples_ms.len() as f64 / rounds as f64 * 100.0
        }
    }
    fn to_json(&self, rounds: usize) -> Value {
        json!({
            "samples": self.samples_ms.len(),
            "failures": self.failures,
            "success_rate_percent": round2(self.success_rate(rounds)),
            "min_ms": self.min().map(round2),
            "median_ms": self.median().map(round2),
            "p95_ms": self.p95().map(round2),
            "max_ms": self.max().map(round2),
        })
    }
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

#[derive(Debug, Default)]
pub struct BenchReport {
    pub target: String,
    pub rounds: usize,
    pub initialize: PhaseStats,
    pub tools_list: PhaseStats,
    pub ping: PhaseStats,
    pub total: PhaseStats,
    pub successful_rounds: usize,
    /// First few failure descriptions, for context.
    pub errors: Vec<String>,
}

impl BenchReport {
    pub fn failed(&self) -> bool {
        self.successful_rounds < self.rounds
    }
    fn success_rate(&self) -> f64 {
        if self.rounds == 0 {
            0.0
        } else {
            self.successful_rounds as f64 / self.rounds as f64 * 100.0
        }
    }
    /// Plain-language verdict from success rate + total p95.
    pub fn verdict(&self) -> &'static str {
        if self.successful_rounds == 0 {
            return "broken — no round completed; run `mcp-keepalive doctor` to find where it breaks";
        }
        if self.failed() {
            return "unreliable — some rounds failed; run `mcp-keepalive doctor` and check server logs";
        }
        match self.total.p95().unwrap_or(f64::MAX) {
            p if p < 250.0 => "excellent — snappy cold start, safe to wrap",
            p if p < 1000.0 => "good — comfortable cold start",
            p if p < 3000.0 => "slow — noticeable startup; keepalive restarts will be felt",
            _ => "very slow — startup dominates; check for heavy imports or network calls at boot",
        }
    }
    pub fn render(&self) -> String {
        let mut out = String::new();
        out.push_str("⏱  mcp-keepalive bench\n");
        out.push_str(&format!(
            "   target: {}\n   rounds: {} (fresh connection each round)\n\n",
            self.target, self.rounds
        ));
        out.push_str(&format!(
            "  {:<14} {:>9} {:>9} {:>9} {:>9}  {}\n",
            "phase", "min", "median", "p95", "max", "success"
        ));
        for (name, phase) in [
            ("initialize", &self.initialize),
            ("tools/list", &self.tools_list),
            ("ping", &self.ping),
            ("total", &self.total),
        ] {
            let fmt = |v: Option<f64>| {
                v.map(|ms| format!("{ms:.1}ms"))
                    .unwrap_or_else(|| "—".into())
            };
            out.push_str(&format!(
                "  {:<14} {:>9} {:>9} {:>9} {:>9}  {:.0}% ({}/{})\n",
                name,
                fmt(phase.min()),
                fmt(phase.median()),
                fmt(phase.p95()),
                fmt(phase.max()),
                phase.success_rate(self.rounds),
                phase.samples_ms.len(),
                self.rounds
            ));
        }
        if !self.errors.is_empty() {
            out.push_str("\n  failures (first few):\n");
            for err in &self.errors {
                out.push_str(&format!("    | {err}\n"));
            }
        }
        out.push_str(&format!(
            "\n  {}/{} rounds fully succeeded ({:.0}%)\n  verdict: {}\n",
            self.successful_rounds,
            self.rounds,
            self.success_rate(),
            self.verdict()
        ));
        out
    }
    pub fn to_json(&self) -> Value {
        json!({
            "target": self.target,
            "rounds": self.rounds,
            "successful_rounds": self.successful_rounds,
            "success_rate_percent": round2(self.success_rate()),
            "verdict": self.verdict(),
            "phases": {
                "initialize": self.initialize.to_json(self.rounds),
                "tools_list": self.tools_list.to_json(self.rounds),
                "ping": self.ping.to_json(self.rounds),
                "total": self.total.to_json(self.rounds),
            },
            "errors": self.errors,
        })
    }
    fn note_error(&mut self, err: String) {
        if self.errors.len() < 5 {
            self.errors.push(err);
        }
    }
}

pub struct BenchOptions {
    pub rounds: usize,
    pub timeout: Duration,
}

fn request(id: &str, method: &str) -> Value {
    if method == "initialize" {
        doctor::initialize_request(id)
    } else {
        json!({"jsonrpc": "2.0", "id": id, "method": method})
    }
}

fn check_response(response: &Value, phase: &str) -> Result<(), String> {
    if let Some(error) = response.get("error") {
        return Err(format!("{phase} rejected: {error}"));
    }
    if phase == "tools/list"
        && response
            .pointer("/result/tools")
            .and_then(Value::as_array)
            .is_none()
    {
        return Err("tools/list: no tools array in reply".to_string());
    }
    Ok(())
}

/// Bench a stdio server command: fresh process per round.
pub async fn run_bench_stdio(
    command: &[String],
    env: &[(String, String)],
    opts: &BenchOptions,
) -> BenchReport {
    let mut report = BenchReport {
        target: command.join(" "),
        rounds: opts.rounds,
        ..Default::default()
    };
    let Some(program) = command.first() else {
        report.note_error("no command given".into());
        report.initialize.failures = opts.rounds;
        return report;
    };
    if doctor::resolve_program(program).is_none() {
        report.note_error(format!(
            "`{program}` not found or not executable — run `mcp-keepalive doctor -- {}`",
            command.join(" ")
        ));
        report.initialize.failures = opts.rounds;
        report.tools_list.failures = opts.rounds;
        report.ping.failures = opts.rounds;
        report.total.failures = opts.rounds;
        return report;
    }

    for round in 1..=opts.rounds {
        let round_started = Instant::now();
        match bench_stdio_round(command, env, opts, &mut report).await {
            Ok(()) => {
                report.total.record(round_started);
                report.successful_rounds += 1;
            }
            Err(err) => {
                report.total.failures += 1;
                report.note_error(format!("round {round}: {err}"));
            }
        }
    }
    report
}

async fn bench_stdio_round(
    command: &[String],
    env: &[(String, String)],
    opts: &BenchOptions,
    report: &mut BenchReport,
) -> Result<(), String> {
    // initialize phase includes spawn: that is the cold start a
    // client (or a keepalive restart) actually pays.
    let started = Instant::now();
    let mut process =
        supervisor::spawn_upstream(command, env).map_err(|err| format!("spawn failed: {err:#}"))?;
    // Drain stderr so a chatty server cannot block on a full pipe.
    let mut stderr = process.stderr;
    tokio::spawn(async move {
        let mut sink = Vec::new();
        let _ = stderr.read_to_end(&mut sink).await;
    });
    let mut lines = BufReader::new(&mut process.stdout).lines();
    let mut noise = 0usize;

    let result = async {
        doctor::write_line(&mut process.stdin, &request("__bench_init__", "initialize"))
            .await
            .map_err(|e| format!("initialize write failed: {e:#}"))?;
        let response =
            doctor::read_response(&mut lines, "__bench_init__", opts.timeout, &mut noise)
                .await
                .map_err(|e| format!("initialize: {e:#}"))?;
        check_response(&response, "initialize")?;
        report.initialize.record(started);
        let _ = doctor::write_line(
            &mut process.stdin,
            &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        )
        .await;

        for (phase, id, method) in [
            ("tools/list", "__bench_tools__", "tools/list"),
            ("ping", "__bench_ping__", "ping"),
        ] {
            let started = Instant::now();
            let outcome = async {
                doctor::write_line(&mut process.stdin, &request(id, method))
                    .await
                    .map_err(|e| format!("{phase} write failed: {e:#}"))?;
                let response = doctor::read_response(&mut lines, id, opts.timeout, &mut noise)
                    .await
                    .map_err(|e| format!("{phase}: {e:#}"))?;
                check_response(&response, phase)
            }
            .await;
            match outcome {
                Ok(()) => {
                    if phase == "tools/list" {
                        report.tools_list.record(started);
                    } else {
                        report.ping.record(started);
                    }
                }
                Err(err) => {
                    if phase == "tools/list" {
                        report.tools_list.failures += 1;
                    } else {
                        report.ping.failures += 1;
                    }
                    return Err(err);
                }
            }
        }
        Ok(())
    }
    .await;

    if result.is_err()
        && report.initialize.samples_ms.len() + report.initialize.failures
            < report.successful_rounds + report.total.failures + 1
    {
        // initialize never recorded a sample this round.
        report.initialize.failures += 1;
    }
    drop(lines);
    drop(process.stdin);
    if tokio::time::timeout(Duration::from_secs(2), process.child.wait())
        .await
        .is_err()
    {
        supervisor::shutdown_child(&mut process.child).await;
    }
    result
}

/// Bench a Streamable HTTP endpoint: fresh session per round.
pub async fn run_bench_http(
    url: &str,
    headers: &[(String, String)],
    opts: &BenchOptions,
) -> BenchReport {
    let mut report = BenchReport {
        target: url.to_string(),
        rounds: opts.rounds,
        ..Default::default()
    };
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        report.note_error("not an http(s) URL".into());
        report.initialize.failures = opts.rounds;
        report.tools_list.failures = opts.rounds;
        report.ping.failures = opts.rounds;
        report.total.failures = opts.rounds;
        return report;
    }
    let client = match reqwest::Client::builder().timeout(opts.timeout).build() {
        Ok(client) => client,
        Err(err) => {
            report.note_error(format!("http client: {err}"));
            report.initialize.failures = opts.rounds;
            return report;
        }
    };

    for round in 1..=opts.rounds {
        let round_started = Instant::now();
        match bench_http_round(&client, url, headers, &mut report).await {
            Ok(()) => {
                report.total.record(round_started);
                report.successful_rounds += 1;
            }
            Err(err) => {
                report.total.failures += 1;
                report.note_error(format!("round {round}: {err}"));
            }
        }
    }
    report
}

async fn bench_http_round(
    client: &reqwest::Client,
    url: &str,
    headers: &[(String, String)],
    report: &mut BenchReport,
) -> Result<(), String> {
    let post = |message: Value, session: Option<String>, protocol: Option<String>| {
        let client = client.clone();
        let url = url.to_string();
        let headers = headers.to_vec();
        async move {
            let mut builder = client
                .post(&url)
                .header("Accept", "application/json, text/event-stream")
                .header("Content-Type", "application/json");
            if let Some(id) = &session {
                builder = builder.header("Mcp-Session-Id", id);
            }
            if let Some(version) = &protocol {
                builder = builder.header("MCP-Protocol-Version", version);
            }
            for (name, value) in &headers {
                builder = builder.header(name, value);
            }
            let response = builder
                .json(&message)
                .send()
                .await
                .map_err(|e| format!("request failed: {e}"))?;
            let status = response.status();
            let new_session = response
                .headers()
                .get("mcp-session-id")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            let body = response.text().await.unwrap_or_default();
            Ok::<_, String>((status, new_session, body))
        }
    };

    // initialize
    let started = Instant::now();
    let init = async {
        let (status, session, body) =
            post(request("__bench_init__", "initialize"), None, None).await?;
        let response = doctor::parse_http_message(&body, "__bench_init__").ok_or_else(|| {
            format!(
                "initialize: HTTP {} with no JSON-RPC reply",
                status.as_u16()
            )
        })?;
        check_response(&response, "initialize")?;
        let protocol = response
            .pointer("/result/protocolVersion")
            .and_then(Value::as_str)
            .map(str::to_owned);
        Ok::<_, String>((session, protocol))
    }
    .await;
    let (session, protocol) = match init {
        Ok(pair) => {
            report.initialize.record(started);
            pair
        }
        Err(err) => {
            report.initialize.failures += 1;
            return Err(err);
        }
    };
    let _ = post(
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        session.clone(),
        protocol.clone(),
    )
    .await;

    let mut result = Ok(());
    for (phase, id, method) in [
        ("tools/list", "__bench_tools__", "tools/list"),
        ("ping", "__bench_ping__", "ping"),
    ] {
        let started = Instant::now();
        let outcome = async {
            let (status, _, body) =
                post(request(id, method), session.clone(), protocol.clone()).await?;
            let response = doctor::parse_http_message(&body, id).ok_or_else(|| {
                format!("{phase}: HTTP {} with no JSON-RPC reply", status.as_u16())
            })?;
            check_response(&response, phase)
        }
        .await;
        match outcome {
            Ok(()) => {
                if phase == "tools/list" {
                    report.tools_list.record(started);
                } else {
                    report.ping.record(started);
                }
            }
            Err(err) => {
                if phase == "tools/list" {
                    report.tools_list.failures += 1;
                } else {
                    report.ping.failures += 1;
                }
                result = Err(err);
                break;
            }
        }
    }

    // Best-effort session cleanup, not timed.
    if let Some(id) = &session {
        let mut builder = client.delete(url).header("Mcp-Session-Id", id);
        for (name, value) in headers {
            builder = builder.header(name, value);
        }
        let _ = builder.send().await;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stats(samples: &[f64]) -> PhaseStats {
        PhaseStats {
            samples_ms: samples.to_vec(),
            failures: 0,
        }
    }

    #[test]
    fn percentiles_min_median_p95_max() {
        let s = stats(&[10.0, 20.0, 30.0, 40.0, 100.0]);
        assert_eq!(s.min(), Some(10.0));
        assert_eq!(s.median(), Some(30.0));
        assert_eq!(s.p95(), Some(100.0));
        assert_eq!(s.max(), Some(100.0));
        let even = stats(&[10.0, 20.0, 30.0, 40.0]);
        assert_eq!(even.median(), Some(25.0));
        assert_eq!(even.p95(), Some(40.0));
        assert_eq!(stats(&[]).median(), None);
        assert_eq!(stats(&[7.0]).p95(), Some(7.0));
    }

    #[test]
    fn verdict_and_json_reflect_success_and_latency() {
        let mut report = BenchReport {
            target: "python3 server.py".into(),
            rounds: 4,
            successful_rounds: 4,
            ..Default::default()
        };
        report.total = stats(&[50.0, 60.0, 70.0, 80.0]);
        assert!(!report.failed());
        assert!(report.verdict().starts_with("excellent"));
        let text = report.render();
        assert!(text.contains("4/4 rounds fully succeeded (100%)"), "{text}");
        let json = report.to_json();
        assert_eq!(json["success_rate_percent"], 100.0);
        assert_eq!(json["phases"]["total"]["p95_ms"], 80.0);

        report.successful_rounds = 3;
        assert!(report.failed());
        assert!(report.verdict().starts_with("unreliable"));

        report.successful_rounds = 0;
        assert!(report.verdict().starts_with("broken"));
    }
}
