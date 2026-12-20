# Architecture

`mcp-keepalive` is a single Rust binary (~2,050 lines) that proxies MCP
stdio traffic between a client (Claude Desktop, Cursor, …) and an upstream
MCP server process, and keeps the client session alive across upstream
crashes, restarts, and OS sleep/wake.

```
client ──stdin/stdout──▶ mcp-keepalive ──stdin/stdout──▶ upstream MCP server
                              │
                              ├─ supervisor   spawn / restart / backoff
                              ├─ rehydrator   handshake cache + replay
                              ├─ buffer       in-flight + queued requests
                              └─ proxy        bidirectional forwarding loop
```

## Module map

| Module | Responsibility |
| --- | --- |
| `src/main.rs` | CLI parsing (clap), tracing setup (stderr or `--log-file` only), signal handling, wiring. |
| `src/proxy.rs` | The bidirectional forwarding loop: client→upstream and upstream→client pumps, heartbeat scheduling, crash detection, recovery orchestration. |
| `src/supervisor.rs` | Spawning the upstream process (with env overrides), exponential-backoff restarts (100 ms → 5 s cap, optional jitter), rolling-window restart budget, `kill_on_drop`, sleep/wake gap detection. |
| `src/rehydrator.rs` | Caches the `initialize` request + `notifications/initialized` from the live session and replays them to a fresh upstream under an internal id. |
| `src/buffer.rs` | Tracks in-flight client requests (sent, unanswered) and requests that arrive while the upstream is down; flushes them in original order after recovery. |
| `src/check.rs` | `--check` health-check: one-shot spawn, real `initialize` + `tools/list`, report + exit code. |
| `src/config.rs` | Optional JSON config file parsing (unknown keys rejected) and `--env KEY=VALUE` validation. |
| `src/stats.rs` | Runtime counters + atomic JSON stats snapshot (`--stats-file`). |
| `src/record.rs` | `--record` JSONL session recorder (messages + lifecycle events, append/flush per record) and recording parser. Format: [RECORDING.md](RECORDING.md). |
| `src/replay.rs` | `--replay` deterministic replay: re-send recorded client traffic, compare responses structurally, exit 0/1. |
| `src/jsonrpc.rs` | Minimal JSON-RPC 2.0 helpers for newline-delimited MCP stdio framing. Never rewrites payloads it does not need to touch. |

## Data flow (happy path)

1. Client sends `initialize`; the proxy forwards it verbatim and the
   rehydrator caches a copy. `notifications/initialized` is cached too.
2. Requests flow through untouched. The buffer records each request id so
   it knows what is in-flight; responses retire ids.
3. When the connection is idle, the proxy sends MCP `ping` heartbeats
   (`--heartbeat-ms`). Only idle time counts against the deadline, so a
   long-running tool call is never mistaken for a dead server. A ping
   *error* response disables further pings (some servers do not implement
   it) instead of causing a restart loop.

## Failure modes and recovery

| Failure | Detection | Recovery |
| --- | --- | --- |
| Upstream crashes / exits | EOF on upstream stdout | Restart with backoff → replay handshake → emit `notifications/tools/list_changed` → flush buffer |
| Upstream hangs | Heartbeat ping unanswered past deadline | Kill + same recovery path |
| Write to upstream fails | Broken pipe on stdin | Same recovery path; the failed message is re-queued |
| Laptop sleeps, socket/process stale | Wall-clock vs monotonic-clock divergence | Proactive restart before the next request fails |
| Client disconnects | EOF on client stdin | Upstream killed (`kill_on_drop`), proxy exits 0 |
| SIGINT / SIGTERM | Signal handler | Upstream killed, proxy exits cleanly |

Recovery sequence in detail:

1. In-flight requests are re-queued (they may or may not have executed —
   see *at-least-once* below).
2. Supervisor respawns the upstream command after backoff.
3. Rehydrator replays `initialize` under an **internal id** and swallows
   the response, so the client never sees a duplicate; then replays
   `notifications/initialized`.
4. Proxy emits `notifications/tools/list_changed` so the client re-lists
   tools (this is also what makes hot-reload of an edited server work).
5. Buffered requests flush in original order. Anything buffered longer
   than `--buffer-timeout-ms` gets a JSON-RPC error instead of hanging
   forever.

## Design decisions and trade-offs

- **At-least-once delivery.** A request orphaned by a crash is replayed,
  so a non-idempotent tool could execute twice if it ran just before the
  crash. The alternative (fail the request) loses work silently; replay
  is the documented, opt-out-able default (don't wrap servers whose tools
  must never repeat).
- **Stdio only.** MCP's stdio transport is where local servers crash;
  HTTP/SSE transports already have reconnect semantics in most clients.
- **Transparent forwarding.** Messages are forwarded as raw lines except
  where the proxy must inspect ids/methods. Unknown methods, extensions,
  and future protocol revisions pass through untouched.
- **Stdout is protocol-only.** All logging goes to stderr or `--log-file`;
  upstream stderr is forwarded into the log stream. A single stray log
  line on stdout would corrupt the client's parser.
- **Config file is optional.** The wrapped command *is* the default
  configuration; `--config` JSON exists for long commands/env sets, and
  CLI flags always override file values.
- **Stateful servers stay stateful.** Rehydration restores the MCP
  session, not server-internal state (open files, in-memory caches).
  Servers that keep critical state only in memory will still lose it.

## Testing

`tests/crash_recovery.rs` drives the real binary against a mock MCP server
that crashes without responding on its 2nd tool call and asserts the
client receives exactly one response per request across the restart.
`tests/features.rs` covers `--check` (healthy + non-MCP), `--config` +
`--env` precedence + `--stats-file` contents + JSON log validity, and
the restart budget stopping a crash loop. `tests/record_replay.rs`
records a real session against the mock server, replays it against
the same mock (matched, exit 0), a broken server (missing, exit 1),
and a drifted server (tool/server-name mismatch, exit 1). Unit tests cover framing,
buffering, backoff/jitter, restart budget, config parsing, stats
snapshots, and handshake replay.
