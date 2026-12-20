# Troubleshooting & exit codes — mcp-keepalive

## Exit codes
| Code | Meaning |
|---|---|
| 0 | Clean shutdown / init / tui / demo success |
| 1 | Proxy/demo failure (upstream never came up, demo assertion failed) |
| 2 | Usage error (bad flags, missing `--replay` for tui, config parse error) |

## Common issues
- **Tools vanish after crash**: check `--stats-file`; raise `--buffer-timeout-ms` for slow servers.
- **stdout must stay pure JSON-RPC** in proxy mode — logs go to stderr/`--log-file`; never wrap with a shell that echoes.
- **HTTP session lost**: proxy re-initializes automatically; OAuth is not built in, pass `--http-header "Authorization: Bearer …"`.
- **demo needs python3** on PATH for the bundled mock server.
- **Colors**: logs are ANSI-free; TUI respects `NO_COLOR=1`.
