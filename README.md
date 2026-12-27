<div align="center">

<img src="assets/logo.svg" alt="mcp-keepalive logo" width="96" height="96">

# 🪲 mcp-keepalive

**Your MCP tools should not vanish mid-session.**

A zero-config proxy that keeps your AI client's MCP connection alive while the
server behind it crashes, restarts, or wakes up stale — replaying the handshake
and eligible in-flight requests.

[![CI](https://github.com/raghavkhandal72-coder/mcp-keepalive/actions/workflows/ci.yml/badge.svg)](https://github.com/raghavkhandal72-coder/mcp-keepalive/actions/workflows/ci.yml)
[![OpenSSF Scorecard](https://api.securityscorecards.dev/projects/github.com/raghavkhandal72-coder/mcp-keepalive/badge)](https://securityscorecards.dev/viewer/?uri=github.com/raghavkhandal72-coder/mcp-keepalive)
[![CodeQL](https://github.com/raghavkhandal72-coder/mcp-keepalive/actions/workflows/codeql.yml/badge.svg)](https://github.com/raghavkhandal72-coder/mcp-keepalive/actions/workflows/codeql.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-1.75%2B-orange.svg)](https://www.rust-lang.org/)
[![PRs welcome](https://img.shields.io/badge/PRs-welcome-brightgreen.svg)](CONTRIBUTING.md)

[Install](#-install) · [Quickstart](#-30-second-quickstart) · [Demo](#-see-it-recover) · [How it works](#-how-it-works) · [Examples](examples/) · [Architecture](docs/ARCHITECTURE.md) · [FAQ](#-faq) · [Ecosystem](#-the-ecosystem)

</div>

---


<div align="center">

<img src="assets/demo.gif" alt="mcp-keepalive demo — real output" width="860">

</div>

## 😖 The problem

You're three hours into a Claude Desktop / Cursor / Codex session. The MCP
server behind your tools crashes, times out, or your laptop slept and woke up
with a dead socket. The tools silently vanish — and the only fix is restarting
the whole client session and losing your context.

The server is usually fine after a restart. It's the *session* that dies.

## ✨ The fix

Wrap your existing MCP command with `mcp-keepalive`. That's the whole setup:

```sh
mcp-keepalive -- npx -y @modelcontextprotocol/server-filesystem /path/to/dir
```

`mcp-keepalive` sits transparently between client and server. When the server
dies, it restarts it in the background, replays the MCP `initialize`
handshake, re-delivers buffered and eligible in-flight requests, and tells the client
the tool list may have changed. **The client connection never drops.**

| | |
| --- | --- |
| 🔌 **Zero config** | Prefix your existing command with `mcp-keepalive --`. No config file, no code changes, any stdio MCP server (Node, Python, Go, Rust…). |
| ♻️ **Crash recovery** | Detects EOF, failed writes, and unanswered heartbeat pings; restarts with exponential backoff (100 ms → 5 s cap). |
| 🤝 **Session rehydration** | Caches `initialize` + `notifications/initialized` and replays them to the new process under an internal id — no duplicate responses. |
| 📥 **Request replay** | Eligible in-flight requests orphaned by a crash, plus anything sent while the server was down, are flushed in original order after restart. |
| 🌙 **Sleep/wake aware** | Wall-clock vs monotonic-clock divergence detects OS sleep and proactively restarts a possibly-stale upstream. |
| 🔔 **Hot-reload friendly** | Emits `notifications/tools/list_changed` after recovery, so edited servers' new tools show up without a client restart. |
| 🧼 **Protocol-clean** | Stdout carries MCP traffic only. All logs go to stderr or `--log-file`; upstream stderr is forwarded into the log stream. |
| 🩺 **Health check** | `--check` spawns the server once, runs a real `initialize` + `tools/list`, prints a report, exits 0/1 — prove a command speaks MCP before wiring it into a client. |
| 🔍 **Doctor** | `mcp-keepalive doctor -- <command>` diagnoses step by step — command on PATH, spawn, handshake latency, `tools/list`, `ping`, clean shutdown — PASS/WARN/FAIL with a fix hint per failure, `--json` for CI, `--http` for remote endpoints. |
| ⏱️ **Bench** | `mcp-keepalive bench --rounds 20 -- <command>` measures cold start over fresh connections — `initialize`/`tools/list`/`ping` min/median/p95/max + success rate + verdict, `--json` for CI latency gates, `--http` for remote endpoints. |
| 📊 **Stats file** | `--stats-file` mirrors restarts, requests, replays, uptime, and state to JSON (atomic writes) for dashboards and shell prompts. |
| 🛑 **Crash-loop budget** | `--max-restarts-per-minute` caps restarts in a rolling window; `--jitter-ms` spreads restart timing. |
| ⚙️ **Config + env** | Optional JSON `--config` file (command, env, every flag) and repeatable `--env KEY=VALUE` upstream overrides. CLI always wins. |
| 🪵 **Structured logs** | `--log-format json` for log pipelines; text by default. |
| 🎬 **Record & replay** | `--record session.jsonl` captures every message + crash/restart event; `--replay` re-runs it against a fresh server with no AI client and diffs the responses. [Format](docs/RECORDING.md) |
| 🖥️ **Session TUI** | `mcp-keepalive tui --replay session.jsonl` opens a 2-pane terminal viewer: session timeline (crash/restart/rehydration) on the left, event JSON + stats on the right. Human-only subcommand — proxy stdout stays 100% raw JSON-RPC. |
| 🦀 **Single Rust binary** | No runtime dependencies. Clean shutdown on client disconnect, SIGINT, and SIGTERM; no orphaned servers (`kill_on_drop`). |

## Protecting tool actions after a disconnect

**Behavior change for stdio and HTTP.** A server can commit an action and
crash before returning its result. The proxy now suppresses automatic retries
of attempted `tools/call` requests by default. On recovery, JSON-RPC error
`-32004` means the outcome is unknown. Check the server before repeating
the action. Unsent queued calls are still delivered. HTTP redirects are
disabled, so configure the final endpoint directly.

Opt in only for tools that can safely run twice. Names are exact and
case-sensitive. The demo explicitly opts in its mock counter.

```sh
mcp-keepalive --replay-tool lookup --replay-tool search -- my-server
```

This guards automatic transport recovery, not new requests sent by a
client or explicit playback using `--replay`. For end-to-end deduplication
use server-side idempotency keys.

## 📦 Install

**Homebrew (macOS/Linux):**

```sh
brew tap raghavkhandal72-coder/tap
brew install mcp-keepalive
```

**From source with Cargo** (MSRV: Rust 1.75):

```sh
cargo install --git https://github.com/raghavkhandal72-coder/mcp-keepalive
```

**From a clone:**

```sh
git clone https://github.com/raghavkhandal72-coder/mcp-keepalive
cd mcp-keepalive
cargo install --path .
```

**Prebuilt binaries:** every `v*` tag publishes Linux x86_64, macOS
arm64/x86_64, and Windows x86_64 archives (with `SHA256SUMS`) on the
[Releases page](https://github.com/raghavkhandal72-coder/mcp-keepalive/releases)
— download, verify the checksum, put the binary on your `PATH`.

## Verify a release

Release artifacts ship with SHA-256 checksums (`SHA256SUMS`) and a
GitHub Artifact Attestation (SLSA build provenance) generated by the
release workflow. Verify a downloaded artifact before running it:

```sh
gh attestation verify <artifact.tar.gz> --repo raghavkhandal72-coder/mcp-keepalive
sha256sum --check SHA256SUMS
```

More: [examples/](examples/) (Claude Desktop, Cursor, VS Code, Windsurf,
Zed configs + a crash-test mock server) ·
[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) ·
[CHANGELOG.md](CHANGELOG.md)

## 🚀 30-second quickstart

**1-command auto-setup** — wrap every MCP server already in your
client config (backs the config up first, idempotent, `--dry-run` to preview):

```sh
mcp-keepalive init --client cursor   # or claude | codex | vscode
```

Or wrap any MCP server command manually:

```sh
mcp-keepalive -- npx -y @modelcontextprotocol/server-filesystem /path/to/dir
mcp-keepalive -- uvx mcp-server-git --repository /path/to/repo
mcp-keepalive -- python my_server.py
mcp-keepalive -- ./my-swift-mcp-server   # language-agnostic: Swift MCP servers work too
```

### Claude Desktop

In `claude_desktop_config.json`, prefix your existing server command:

```json
{
  "mcpServers": {
    "filesystem": {
      "command": "mcp-keepalive",
      "args": ["--", "npx", "-y", "@modelcontextprotocol/server-filesystem", "/path/to/dir"]
    }
  }
}
```

### Cursor

In `.cursor/mcp.json` (or `~/.cursor/mcp.json`):

```json
{
  "mcpServers": {
    "filesystem": {
      "command": "mcp-keepalive",
      "args": ["--", "npx", "-y", "@modelcontextprotocol/server-filesystem", "/path/to/dir"]
    }
  }
}
```

That's it. If the filesystem server dies at 2 a.m. during a long session, it
comes back on its own and the next tool call just works.

## 🎬 See it recover

Real output from driving the binary against a mock MCP server that
deliberately crashes — without responding — on its 2nd tool call
(the same scenario as [`tests/crash_recovery.rs`](tests/crash_recovery.rs)):

```text
client -> tools/call id=2
client <- {"id": 2, "result": {"content": [{"text": "call 1: ok"}]}}
client -> tools/call id=3
client <- {"method": "notifications/tools/list_changed"}
client <- {"id": 3, "result": {"content": [{"text": "call 3: ok"}]}}
client -> tools/call id=4
client <- {"id": 4, "result": {"content": [{"text": "call 4: ok"}]}}

log: upstream lost; will restart reason="upstream closed stdout (crashed or exited)"
log: re-queueing in-flight requests for replay after restart count=1
log: replaying initialize handshake generation=2
log: session rehydrated
log: flushing buffered requests count=1
```

The client sent one request (`id=3`), the server died holding it, and the
client still got exactly one response. No reconnect, no lost session.

## 🧠 How it works

```mermaid
sequenceDiagram
    participant C as MCP client
    participant K as mcp-keepalive
    participant S as MCP server (supervised)
    C->>K: initialize
    K->>S: initialize (cached for replay)
    S-->>C: initialize result
    C->>K: tools/call (explicitly allowed)
    K->>S: tools/call
    S--xK: 💥 crash (EOF)
    Note over K: request re-queued,<br/>client connection held open
    K->>S: restart (backoff) + replay initialize
    S-->>K: initialize result (swallowed)
    K->>S: notifications/initialized + replay tools/call
    S-->>C: tools/call result
    K-->>C: notifications/tools/list_changed
```

1. **Transparent proxying.** Client ⇄ server JSON-RPC messages are forwarded
   verbatim over stdio, in order, by a single async loop that owns all
   session state.
2. **Handshake caching.** `initialize` and `notifications/initialized` are
   cached as they pass through.
3. **Crash detection.** Upstream EOF, a failed write, an unanswered
   heartbeat `ping`, or a sleep/wake gap all mark the upstream as lost.
4. **Restart with backoff.** Respawn after 100 ms, doubling per consecutive
   failure up to 5 s. A healthy session (or 30 s+ uptime) resets the budget.
5. **Rehydration + replay.** The handshake is replayed under an internal id,
   eligible buffered/in-flight requests flush in original order, and the client gets
   `notifications/tools/list_changed`.

## ⚖️ How it compares

| Approach | Server restarts? | Client session survives? | In-flight request survives? |
| --- | --- | --- | --- |
| Restart the AI client manually | ✅ | ❌ context lost | ❌ |
| Process manager (pm2, systemd, launchd) | ✅ | ❌ handshake is gone | ❌ |
| Shell loop (`while true; do server; done`) | ✅ | ❌ | ❌ |
| **mcp-keepalive** | ✅ | ✅ | ✅ replayed |

Process managers are great at keeping a process alive; they know nothing
about the MCP session layered on top of it. That session layer is the whole
job here.

## 🛠️ CLI reference

```text
mcp-keepalive [OPTIONS] [-- <COMMAND>...]

Options:
      --max-retries <N>             Consecutive restart attempts before
                                    giving up. 0 retries forever. [default: 0]
      --heartbeat-ms <MS>           Idle heartbeat ping interval; unanswered
                                    ping restarts upstream. 0 disables.
                                    [default: 30000]
      --buffer-timeout-ms <MS>      How long requests may wait during a
                                    restart before a JSON-RPC error.
                                    [default: 30000]
      --max-restarts-per-minute <N> Crash-loop protection: max restarts in
                                    any rolling 60s window. 0 = unlimited.
      --jitter-ms <MS>              Random extra restart delay (0..=N ms).
      --env <KEY=VALUE>             Set env var for upstream. Repeatable.
      --stats-file <PATH>           JSON stats snapshot, updated on events.
      --log-file <PATH>             Write logs to this file instead of stderr.
      --log-format <text|json>      Structured JSON logs for pipelines.
      --config <PATH>               JSON config file (kebab-case keys +
                                    "env" + "command"). CLI overrides file.
      --check                       Health-check: initialize + tools/list,
                                    print report, exit 0/1.
      --check-timeout-ms <MS>       --check step timeout. [default: 10000]
      --record <PATH>               Record session to JSONL (append):
                                    all messages + lifecycle events.
      --replay <PATH>               Replay a recording against the
                                    server command; exit 0/1.
      --replay-speed <FACTOR>       Recorded-gap divisor (1=realtime,
                                    0=no delays). [default: 10]
      --replay-timeout-ms <MS>      Per-response replay timeout.
                                    [default: 10000]
      --http <URL>                  Streamable HTTP transport: proxy to
                                    a remote MCP server (no command).
      --http-header <NAME: VALUE>   Extra header for --http (auth).
                                    Repeatable.
      --bell                        Ring terminal bell (stderr) on
                                    crash/restart/give-up. Opt-in.
      --sound                       Stronger chime, incl. connect
                                    chime. Opt-in.
      --notify-webhook <URL>        POST lifecycle events as JSON
                                    (https, or http on localhost).
      --quiet                       Hide the friendly connected line.
  -h, --help                        Print help.

Subcommands:
  init --client <CLIENT>            Wrap every server in a client
                                    config with mcp-keepalive.
  doctor [--http URL] [--json]      Step-by-step diagnosis with
         [--timeout-ms MS]          PASS/WARN/FAIL + fix hints.
         [--env KEY=VALUE] -- <COMMAND>
  bench [--rounds N] [--http URL]   Cold-start latency over fresh
         [--json] -- <COMMAND>      connections: min/median/p95/max
                                    per phase + success rate.
  tui --replay <FILE>               2-pane recorded-session viewer.
  demo                              Self-contained crash-recovery demo.
  completions <SHELL>               Shell completions.
  -V, --version                     Print version.
```

Set `RUST_LOG=debug` for verbose diagnostics.

Heartbeat details: pings fire only when the upstream is idle and quiet, and
only idle time counts against the deadline — a long tool call on a
single-threaded server won't get it killed. If a server errors on `ping`,
heartbeat pings disable themselves for the session.

## 🌐 Streamable HTTP transport

Remote MCP server hai? Command ki jagah URL do — client side wahi
stdio JSON-RPC rehta hai, upstream side Streamable HTTP:

```console
$ mcp-keepalive --http https://example.com/mcp \
    --http-header "Authorization: Bearer $TOKEN"
```

- `Mcp-Session-Id` preserve hota hai; responses JSON ya SSE dono
  parse hote hain, server-initiated messages GET SSE stream se
  forward hote hain (server 405 de toh bina stream ke chalta hai).
- Connection loss, 5xx, ya session expiry (404) par exponential
  backoff ke baad cached `initialize` handshake replay karke fresh
  session banta hai, phir eligible failed request replay hoti hai
  (at-least-once, stdio mode jaisa hi). Client ko
  `notifications/tools/list_changed` milta hai.
- Heartbeat `ping` failed ho toh session proactively re-initialize
  hota hai. `--record`, `--stats-file`, `--max-retries`,
  `--buffer-timeout-ms`, `--jitter-ms` sab HTTP mode mein bhi kaam
  karte hain. Shutdown par session `DELETE` bheja jata hai.
- Honest limits: remote server ko restart nahi kar sakte — sirf
  reconnect + re-init. OAuth flow built-in nahi hai; token
  `--http-header` se do. Legacy HTTP+SSE (2024-11-05 two-endpoint)
  transport supported nahi hai, sirf Streamable HTTP.

## 🧰 Operator features

**Validate a server before wiring it up** (real output against the
bundled mock server):

```console
$ mcp-keepalive --check -- python3 examples/mock_mcp_server.py
✓ MCP server OK: mock-mcp-server v0.1.0 (protocol 2024-11-05, 1 tool(s))
  command: python3 examples/mock_mcp_server.py
  handshake+tools/list in 46 ms
```

Exit code is 0 when healthy, 1 when the command cannot spawn, does not
answer `initialize` within `--check-timeout-ms`, or rejects it — so it
drops straight into CI.

**When it is not healthy, ask the doctor** — every stage separately,
with the fix for the stage that broke (real output, same mock server):

```console
$ mcp-keepalive doctor -- python3 examples/mock_mcp_server.py
🩺 mcp-keepalive doctor
   target: python3 examples/mock_mcp_server.py

  ✓ [PASS] command on PATH        /usr/bin/python3
  ✓ [PASS] spawn                  pid 23883 (0 ms)
  ✓ [PASS] initialize             mock-mcp-server v0.1.0 (protocol 2024-11-05) (101 ms)
  ✓ [PASS] tools/list             1 tool(s): counter (0 ms)
  ✓ [PASS] ping                   pong (0 ms)
  ✓ [PASS] clean shutdown         exited on stdin close (exit status: 0) (9 ms)

  6 passed, 0 warning(s), 0 failed
  ✓ healthy — thank you for connecting 🙏 wrap it with: mcp-keepalive -- <command>
```

Doctor also catches the classic silent killers: command not on PATH,
banners polluting stdout (WARN — strict clients break), a server that
rejects `ping` (heartbeat would restart it; hint says
`--heartbeat-ms 0`), and servers that ignore stdin-close instead of
exiting. On failure it prints the server's last stderr lines.
`doctor --http <url> [--http-header …]` does the same for Streamable
HTTP endpoints (including session-DELETE shutdown), and `--json`
emits the report machine-readably. Exit 0 = no FAIL (warnings
allowed), 1 = at least one FAIL.

**Measure cold start with bench** — every round is a fresh process
(or fresh HTTP session), so these are the latencies a client — or a
keepalive restart — actually pays (real output, same mock server):

```console
$ mcp-keepalive bench --rounds 5 -- python3 examples/mock_mcp_server.py
⏱  mcp-keepalive bench
   target: python3 examples/mock_mcp_server.py
   rounds: 5 (fresh connection each round)

  phase                min    median       p95       max  success
  initialize        38.9ms    39.9ms    48.6ms    48.6ms  100% (5/5)
  tools/list         0.2ms     0.2ms     0.3ms     0.3ms  100% (5/5)
  ping               0.1ms     0.1ms     0.1ms     0.1ms  100% (5/5)
  total             46.0ms    48.6ms    56.3ms    56.3ms  100% (5/5)

  5/5 rounds fully succeeded (100%)
  verdict: excellent — snappy cold start, safe to wrap
```

`initialize` includes process spawn. `--rounds` defaults to 10
(1–1000), `--env` / `--http` / `--http-header` work like doctor,
and `--json` emits per-phase samples/failures/success-rate and
min/median/p95/max for CI. Exit 0 only when every round fully
succeeded, 1 otherwise; failures list the first few errors.

**Watch it work** with `--stats-file`. After the crash-recovery demo
above, the snapshot reads (real output, trimmed):

```json
{
  "state": "down", "generation": 2, "uptime_secs": 1,
  "restarts": 1, "requests_forwarded": 3, "responses_forwarded": 3,
  "requests_replayed": 1, "buffered_expired": 0, "heartbeat_pings": 0,
  "last_death_reason": "upstream closed stdout (crashed or exited)"
}
```

**Long commands** belong in a config file instead of client JSON:

```json
{
  "max-restarts-per-minute": 6,
  "jitter-ms": 250,
  "log-format": "json",
  "stats-file": "/tmp/mcp-keepalive-stats.json",
  "env": { "API_KEY": "..." },
  "command": ["npx", "-y", "@modelcontextprotocol/server-filesystem", "/path"]
}
```

```sh
mcp-keepalive --config keepalive.json            # command from file
mcp-keepalive --config keepalive.json --env DEBUG=1 -- other-server
```

**Record a session, replay the bug.** Agents are non-deterministic;
when a tool call crashes two hours in, `--record` gives you the exact
traffic to reproduce it — no AI client, no LLM tokens:

```sh
mcp-keepalive --record session.jsonl -- python my_server.py
# ...session runs, server crashes, proxy recovers...
mcp-keepalive --replay session.jsonl -- python my_server.py
```

Real output replaying a recorded crash session (bundled mock server,
crash on 2nd tool call) against the fixed server:

```console
$ mcp-keepalive --replay session.jsonl -- python3 examples/mock_mcp_server.py
replay session.jsonl -> python3 examples/mock_mcp_server.py
  sent 5 client message(s) in 51 ms
  matched: 4  mismatched: 0  missing: 0
  recorded session had 1 upstream crash(es)
✓ replay matched the recorded session
```

Exit 0 = matched, 1 = diverged, so a recorded failure becomes a CI
regression test. Comparison is structural (result/error, error code,
`isError`, tool names, server name), not byte-equal.
Format and semantics: [docs/RECORDING.md](docs/RECORDING.md).

> ⚠️ **Privacy:** recordings contain raw tool arguments and results —
> treat them as potentially secret; review/redact before sharing.
> Replay re-executes real tool calls; use a scratch environment for
> tools with side effects.

## 🔔 Stay in the loop

Problem ho toh ring karke bata de — literally, if you opt in:

```sh
mcp-keepalive --bell --notify-webhook https://hooks.example.com/mcp -- npx -y my-server
mcp-keepalive --sound -- npx -y my-server   # connect par chime bhi 🎵
```

- On a successful handshake you get one friendly stderr line —
  `mcp-keepalive: connected — thank you for connecting 🙏`
  (`--quiet` hides it).
- `--bell` rings the terminal bell on **crash**, **restart**, and
  **give-up** (three rings). `--sound` is the stronger chime and
  also chimes on connect. Both are **off by default** — a proxy
  should never make noise you didn't ask for.
- `--notify-webhook <URL>` POSTs `connected` / `crashed` /
  `restarted` / `gave_up` events as JSON (`event`, `timestamp_unix`,
  `restart_count`, sanitized `reason`). Delivery is best-effort,
  throttled (same event at most once per 10 s, so crash loops don't
  spam), 5 s timeout, and **never includes tool arguments, tool
  results, headers, or secrets**. HTTPS only, except `http://` on
  localhost for local dashboards.
- Everything here writes to **stderr or the webhook only** —
  stdout stays 100% raw JSON-RPC, bell or no bell. Works in both
  stdio and `--http` modes; config-file keys: `bell`, `sound`,
  `quiet`, `notify-webhook`.
- Honest limit: the bell is a terminal bell — whether you hear it
  depends on your terminal settings, and headless/CI runs hear
  nothing (use the webhook there). There is no song playback; a
  proxy that plays music by default would be a bug, not a feature.

## 🛡️ Threat model & non-goals

**What this protects against**

- **Availability loss from a crashing/hanging MCP server** — the
  client session, handshake, and in-flight requests survive restarts
  and sleep/wake instead of dying with the process.
- **Crash loops burning CPU** — exponential backoff, optional
  `--max-restarts-per-minute` budget, and jitter.
- **Unreproducible agent failures** — `--record`/`--replay` turn a
  one-off crash into a deterministic, token-free reproduction.
- **Protocol corruption by diagnostics** — stdout is protocol-only;
  logs, upstream stderr, stats, and recordings go to files/stderr.

**What this does NOT protect against (non-goals)**

- **A malicious or compromised MCP server.** mcp-keepalive forwards
  traffic transparently; it does not inspect tool descriptions,
  validate arguments, or sandbox the server. (That's
  [mcp-lock](https://github.com/raghavkhandal72-coder/agent-security-suite)'s
  job in the ecosystem.)
- **Prompt injection** via tool results — content passes through
  untouched, by design.
- **Exactly-once execution.** Delivery is at-least-once (see below);
  non-idempotent tools can run twice across a crash.
- **Secret leakage through recordings/logs.** `--record` captures raw
  arguments/results; `--log-file` and `--stats-file` are operator
  files. Protect them like any sensitive log.
- **Multi-server routing** — one upstream (stdio command or
  `--http` URL), by design.

## ⚠️ Honest limitations

- **At-least-once delivery.** If a server processed a request and crashed
  *before* its response reached the proxy, that request is delivered again
  after restart. Invisible for read-only tools; keep it in mind for
  non-idempotent ones (writes, sends, payments). This is the standard
  trade-off of every retry layer.
- **HTTP mode limits.** Streamable HTTP only (no legacy two-endpoint
  HTTP+SSE), no built-in OAuth (use `--http-header`), and a remote
  server cannot be restarted — only reconnected and re-initialized.
- **Stateful servers** lose their in-memory state on restart — the session
  is rehydrated, the server's memory is not. Tools that keep state should
  persist it or rebuild it on `initialize`.
- Buffered requests that outlive `--buffer-timeout-ms` are answered with a
  JSON-RPC error (`-32001`) instead of hanging forever — by design.

## ❓ FAQ

**Does it work with any MCP server?**
Anything that speaks newline-delimited JSON-RPC over stdio — which is the
standard local transport. If you can run it as a command, you can wrap it.

**Will my client see duplicate `initialize` responses?**
No. The replay uses an internal id and its response is swallowed; the client
only ever sees the original.

**What if the server crashes in a loop?**
Backoff caps restart attempts at one per 5 s. With `--max-retries N` the
proxy eventually answers buffered requests with an error and exits instead
of retrying forever. `--max-restarts-per-minute N` adds a rolling-window
budget on top, so even the retry-forever default stops a tight crash loop.

**Can I use it for hot-reload while developing a server?**
Yes — kill/restart your server (or let it crash) and the client session
survives; `tools/list_changed` makes the client re-fetch your tool list.

**Where do logs go?**
Stderr by default, `--log-file` if you prefer. Never stdout — that's the
protocol stream.

## 🗺️ Roadmap

- [x] Prebuilt release binaries for Linux/macOS/Windows (signed v0.2.0 release with SLSA attestation is live)
- [ ] Optional replay policy per tool (e.g. never replay non-idempotent
      tools, fail fast instead)
- [x] Structured restart events (`--stats-file` JSON + `--log-format json`)
- [x] Deterministic session record/replay (`--record` / `--replay`)
- [x] HTTP transport support (`--http <url>`, Streamable HTTP)

Ideas and votes welcome in [issues](https://github.com/raghavkhandal72-coder/mcp-keepalive/issues).

## 🧩 The ecosystem

`mcp-keepalive` is the **runtime-survival** layer of a four-repo
ecosystem for people running AI agents locally. The pieces connect:
**cybersec-agent-skills** audits your setup, **agent-security-suite**
guards it at runtime (`mcp-lock` pins tool schemas so they can't
rug-pull, `pii-shield` redacts before requests leave),
**pqc-ast** deep-scans your code for quantum-vulnerable crypto, and
**mcp-keepalive** (this repo) keeps the MCP session itself alive
through crashes and sleep/wake. Use one, or wire all four together —
thank you for connecting 🙏

| Project | What it does |
| --- | --- |
| **[mcp-keepalive](https://github.com/raghavkhandal72-coder/mcp-keepalive)** | Keep MCP sessions alive across crashes and sleep/wake (this repo) |
| [agent-security-suite](https://github.com/raghavkhandal72-coder/agent-security-suite) | `mcp-lock` rug-pull blocker, `pii-shield`, `env-ghost`, `slop-guard` |
| [pqc-ast](https://github.com/raghavkhandal72-coder/pqc-ast) | Tree-sitter scanner for quantum-vulnerable crypto, with CBOM/SARIF output |
| [cybersec-agent-skills](https://github.com/raghavkhandal72-coder/cybersec-agent-skills) | Agent skills with executable scripts for PQC, MCP security, and more |

## 🤝 Contributing

Issues and PRs welcome — see [CONTRIBUTING.md](CONTRIBUTING.md). The short
version: add a test, keep `cargo fmt`, `cargo clippy --all-targets --
-D warnings`, and `cargo test` green, and never write anything but protocol
traffic to stdout.

Security issues: please use private reporting — see [SECURITY.md](SECURITY.md).

## 📄 License

MIT — see [LICENSE](LICENSE).

---

<div align="center">

If this saved you a session restart, a ⭐ helps other MCP users find it.

</div>

`mcp-keepalive demo` shows crash/restart/replay against a bundled mock server (needs python3). Install also via `cargo binstall mcp-keepalive`, Docker, or Nix — definitions in-repo, verify locally. See docs/TROUBLESHOOTING.md.
