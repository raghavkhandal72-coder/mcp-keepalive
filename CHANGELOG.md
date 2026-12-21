# Changelog

All notable changes to `mcp-keepalive` are documented here.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- `bench` subcommand: cold-start latency benchmark over repeated
  fresh connections (`bench [--rounds N] -- <command>`, default 10
  rounds; `bench --http <url>` for Streamable HTTP, fresh session
  per round). Each round runs `initialize` (spawn included for
  stdio) → `tools/list` → `ping`; reports min/median/p95/max per
  phase, per-phase and overall success rates, first failure
  reasons, and a plain-language verdict. `--json` for CI latency
  gates, `--env` / `--http-header` / `--timeout-ms` like doctor.
  Exit 0 only when every round fully succeeded, 1 otherwise.

- `doctor` subcommand: step-by-step MCP server diagnosis —
  command-on-PATH resolution, spawn, `initialize` handshake with
  latency, `tools/list` count/names, `ping`, stdout-purity warning,
  and clean-shutdown check (stdin close / session DELETE) — each
  PASS/WARN/FAIL with a concrete fix hint and the server's stderr
  tail on failure. Works for stdio commands
  (`doctor -- <command>`, `--env` supported) and Streamable HTTP
  (`doctor --http <url> [--http-header …]`); `--json` for CI,
  `--timeout-ms` / `--shutdown-timeout-ms` to tune. Exit 0 when
  nothing FAILs (warnings allowed), 1 otherwise.
- Stay-in-the-loop notifications (all opt-in, stdout untouched):
  friendly stderr `connected — thank you for connecting` line after
  the handshake (`--quiet` hides it), `--bell` terminal ring on
  crash/restart/give-up, `--sound` stronger chime including a
  connect chime, and `--notify-webhook <URL>` best-effort throttled
  JSON lifecycle events (connected/crashed/restarted/gave_up) with
  no tool arguments/results/secrets, HTTPS-only except localhost.
  Works in stdio and `--http` modes; config keys `bell`, `sound`,
  `quiet`, `notify-webhook`.

- `--http <url> [--http-header "Name: Value"]...`: Streamable HTTP
  transport mode. Client side stays stdio JSON-RPC; upstream POSTs
  with `Mcp-Session-Id` preservation, JSON + SSE response parsing,
  GET SSE stream forwarding for server-initiated messages (405 =
  no stream, fine), heartbeat ping, and on connection loss/5xx/
  session expiry (404): backoff, cached-handshake re-initialize,
  then at-least-once replay of the failed request. `--record`,
  `--stats-file`, `--max-retries`, `--buffer-timeout-ms` and
  `--jitter-ms` apply in HTTP mode too; shutdown sends session
  `DELETE`. Limits: Streamable HTTP only (no legacy two-endpoint
  HTTP+SSE), no built-in OAuth.

- `tui --replay <session.jsonl> [--stats-file <path>]`: Codex-style
  2-pane terminal viewer (ratatui) — session timeline with
  crash/restart events, selected-event JSON, stats table,
  `/` filter, Tab pane switch. Explicit human-only subcommand;
  proxy mode stdout untouched. Non-TTY gives a clear error.

- `init --client claude|cursor|codex|vscode [--config PATH] [--dry-run]`:
  1-command auto-setup that locates the client config, backs it up
  (`<file>.bak-<timestamp>`), and wraps every MCP server command with
  `mcp-keepalive --`. Idempotent (already-wrapped and remote servers
  skipped), preserves all other fields, prints a diff summary.

- `--record session.jsonl`: deterministic session recording — every
  JSON-RPC message in both directions plus spawn/crash/restart/
  request-replay lifecycle events, monotonic ms timestamps,
  append-safe and flushed per record. Format: `docs/RECORDING.md`.
  Recordings contain raw tool arguments/results (privacy warning in
  README/docs).
- `--replay session.jsonl -- <command>`: re-sends recorded client
  traffic to a fresh server (no AI client), waits per request id,
  structurally compares responses (result/error, error code,
  `isError`, tool names, server name), prints matched/mismatched/
  missing, exits 0/1. `--replay-speed` (default 10×, gaps capped at
  1 s) and `--replay-timeout-ms` control timing.
- Threat Model & Non-Goals section in the README.
- `--check` health-check mode: spawns the upstream once, runs a real
  `initialize` + `tools/list`, prints server name/version/protocol/tool
  count, exits 0/1 for CI use (`--check-timeout-ms`).
- `--stats-file <PATH>`: atomic JSON snapshot of state, generation,
  uptime, restarts, requests/responses forwarded, requests replayed,
  buffered expiries, heartbeat pings, and last death reason.
- Crash-loop protection: `--max-restarts-per-minute` rolling-window
  restart budget and `--jitter-ms` randomized backoff spreading.
- Optional JSON `--config` file (kebab-case keys, `env`, `command`;
  unknown keys rejected) and repeatable `--env KEY=VALUE` upstream
  environment overrides. CLI flags override config values.
- `--log-format json` structured logging alongside the text default.
- Fixed: giving up (max retries / restart budget) now exits promptly
  even while the client stdin pipe is still open.
- Repository polish: release/scorecard/CodeQL workflows, architecture docs,
  examples, logo, `CITATION.cff`, and community health files.

## [0.1.0] - 2026-12-19

Initial release.

### Added

- Transparent stdio proxy for any MCP server command — prefix your existing command with `mcp-keepalive --`, no config file and no code changes.
- Crash recovery with exponential backoff (100 ms → 5 s cap) on upstream EOF, failed writes, and unanswered heartbeat pings.
- Session rehydration: the `initialize` handshake is cached and replayed to the restarted process under an internal id, so the client never sees a duplicate response.
- Buffered + in-flight request replay in original order after restart (at-least-once delivery; see README limitations).
- `notifications/tools/list_changed` emitted after recovery so hot-reloaded servers expose new tools without a client restart.
- Idle-only heartbeat pings (`--heartbeat-ms`, default 30 s) and OS sleep/wake detection via wall-clock vs monotonic-clock divergence.
- Protocol-clean stdout: all logs go to stderr or `--log-file`; upstream stderr is forwarded into the log stream.
- Clean shutdown on client disconnect, SIGINT, and SIGTERM; `kill_on_drop` prevents orphaned upstream servers.
- CLI flags: `--max-retries`, `--heartbeat-ms`, `--buffer-timeout-ms`, `--log-file`.
- Integration test with a mock MCP server that crashes mid-tool-call (`tests/crash_recovery.rs`); CI on Linux/macOS/Windows with fmt + clippy gates.

[Unreleased]: https://github.com/raghavkhandal72-coder/mcp-keepalive/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/raghavkhandal72-coder/mcp-keepalive/releases/tag/v0.1.0

- cargo-binstall/Docker/Nix/demo/troubleshooting/NO_COLOR.
