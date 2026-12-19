<div align="center">

<img src="assets/logo.svg" alt="mcp-keepalive logo" width="96" height="96">

# 🪲 mcp-keepalive

**Your MCP tools should not vanish mid-session.**

A zero-config proxy that keeps your AI client's MCP connection alive while the
server behind it crashes, restarts, or wakes up stale — replaying the handshake
and your in-flight requests so the session never notices.

[![CI](https://github.com/raghavkhandal72-coder/mcp-keepalive/actions/workflows/ci.yml/badge.svg)](https://github.com/raghavkhandal72-coder/mcp-keepalive/actions/workflows/ci.yml)
[![OpenSSF Scorecard](https://api.securityscorecards.dev/projects/github.com/raghavkhandal72-coder/mcp-keepalive/badge)](https://securityscorecards.dev/viewer/?uri=github.com/raghavkhandal72-coder/mcp-keepalive)
[![CodeQL](https://github.com/raghavkhandal72-coder/mcp-keepalive/actions/workflows/codeql.yml/badge.svg)](https://github.com/raghavkhandal72-coder/mcp-keepalive/actions/workflows/codeql.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-1.75%2B-orange.svg)](https://www.rust-lang.org/)
[![PRs welcome](https://img.shields.io/badge/PRs-welcome-brightgreen.svg)](CONTRIBUTING.md)

[Install](#-install) · [Quickstart](#-30-second-quickstart) · [Demo](#-see-it-recover) · [How it works](#-how-it-works) · [Examples](examples/) · [Architecture](docs/ARCHITECTURE.md) · [FAQ](#-faq) · [Ecosystem](#-the-ecosystem)

</div>

---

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
handshake, re-delivers buffered and in-flight requests, and tells the client
the tool list may have changed. **The client connection never drops.**

| | |
| --- | --- |
| 🔌 **Zero config** | Prefix your existing command with `mcp-keepalive --`. No config file, no code changes, any stdio MCP server (Node, Python, Go, Rust…). |
| ♻️ **Crash recovery** | Detects EOF, failed writes, and unanswered heartbeat pings; restarts with exponential backoff (100 ms → 5 s cap). |
| 🤝 **Session rehydration** | Caches `initialize` + `notifications/initialized` and replays them to the new process under an internal id — no duplicate responses. |
| 📥 **Request replay** | In-flight requests orphaned by a crash, plus anything sent while the server was down, are flushed in original order after restart. |
| 🌙 **Sleep/wake aware** | Wall-clock vs monotonic-clock divergence detects OS sleep and proactively restarts a possibly-stale upstream. |
| 🔔 **Hot-reload friendly** | Emits `notifications/tools/list_changed` after recovery, so edited servers' new tools show up without a client restart. |
| 🧼 **Protocol-clean** | Stdout carries MCP traffic only. All logs go to stderr or `--log-file`; upstream stderr is forwarded into the log stream. |
| 🦀 **Single Rust binary** | No runtime dependencies. Clean shutdown on client disconnect, SIGINT, and SIGTERM; no orphaned servers (`kill_on_drop`). |

## 📦 Install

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

More: [examples/](examples/) (Claude Desktop, Cursor, VS Code, Windsurf,
Zed configs + a crash-test mock server) ·
[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) ·
[CHANGELOG.md](CHANGELOG.md)

## 🚀 30-second quickstart

```sh
git clone https://github.com/raghavkhandal72-coder/mcp-keepalive
cd mcp-keepalive
cargo install --path .
```

Then wrap any MCP server command:

```sh
mcp-keepalive -- npx -y @modelcontextprotocol/server-filesystem /path/to/dir
mcp-keepalive -- uvx mcp-server-git --repository /path/to/repo
mcp-keepalive -- python my_server.py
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
    C->>K: tools/call (in-flight)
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
   buffered/in-flight requests flush in original order, and the client gets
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
mcp-keepalive [OPTIONS] -- <COMMAND>...

Options:
      --max-retries <N>         Maximum consecutive restart attempts before
                                giving up. 0 retries forever. [default: 0]
      --heartbeat-ms <MS>       Idle heartbeat ping interval. The upstream
                                is restarted if a ping goes unanswered.
                                0 disables pings. [default: 30000]
      --buffer-timeout-ms <MS>  How long client requests may wait while the
                                upstream restarts before they are answered
                                with a JSON-RPC error. [default: 30000]
      --log-file <PATH>         Write logs to this file instead of stderr.
  -h, --help                    Print help.
  -V, --version                 Print version.
```

Set `RUST_LOG=debug` for verbose diagnostics.

Heartbeat details: pings fire only when the upstream is idle and quiet, and
only idle time counts against the deadline — a long tool call on a
single-threaded server won't get it killed. If a server errors on `ping`,
heartbeat pings disable themselves for the session.

## ⚠️ Honest limitations

- **At-least-once delivery.** If a server processed a request and crashed
  *before* its response reached the proxy, that request is delivered again
  after restart. Invisible for read-only tools; keep it in mind for
  non-idempotent ones (writes, sends, payments). This is the standard
  trade-off of every retry layer.
- **Stdio transport only.** HTTP/SSE MCP servers are out of scope for now.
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
of retrying forever.

**Can I use it for hot-reload while developing a server?**
Yes — kill/restart your server (or let it crash) and the client session
survives; `tools/list_changed` makes the client re-fetch your tool list.

**Where do logs go?**
Stderr by default, `--log-file` if you prefer. Never stdout — that's the
protocol stream.

## 🗺️ Roadmap

- [ ] Prebuilt release binaries for Linux/macOS/Windows (CI already builds
      them on version tags)
- [ ] Optional replay policy per tool (e.g. never replay non-idempotent
      tools, fail fast instead)
- [ ] Metrics endpoint / structured restart events
- [ ] HTTP transport support

Ideas and votes welcome in [issues](https://github.com/raghavkhandal72-coder/mcp-keepalive/issues).

## 🧩 The ecosystem

`mcp-keepalive` is one of four companion projects for people running AI
agents locally:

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
