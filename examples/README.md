# Examples

Copy-paste configurations for wrapping an MCP server with `mcp-keepalive`.
Every example wraps the same server
(`@modelcontextprotocol/server-filesystem`) — swap in your own command after
the `--`, and change `/path/to/dir` to a real directory. `mcp-keepalive`
must be on your `PATH` (see *Install* in the main README), or use an
absolute path to the binary as the `command`.

| File | Client | Where it goes |
| --- | --- | --- |
| [`claude-desktop.json`](claude-desktop.json) | Claude Desktop | `claude_desktop_config.json` (Settings → Developer → Edit Config) |
| [`cursor.json`](cursor.json) | Cursor | `.cursor/mcp.json` in your project, or `~/.cursor/mcp.json` |
| [`vscode.json`](vscode.json) | VS Code (Copilot agent mode) | `.vscode/mcp.json` in your workspace |
| [`windsurf.json`](windsurf.json) | Windsurf | `~/.codeium/windsurf/mcp_config.json` |
| [`zed.json`](zed.json) | Zed | `settings.json` (`context_servers` key) |

Notes per client:

- **Claude Desktop / Cursor / Windsurf** all use the `mcpServers` shape.
  The only change from a plain setup is `"command": "mcp-keepalive"` with
  your original command moved into `args` after `"--"`.
- **VS Code** uses a `servers` key (not `mcpServers`) and wants an explicit
  `"type": "stdio"`.
- **Zed** nests the command as an object with `path` / `args` / `env` under
  `context_servers`.

Client config formats evolve — if a snippet does not load, check your
client's current MCP docs for the wrapper shape; the `mcp-keepalive --`
prefix itself never changes.

## Crash-test it yourself

[`mock_mcp_server.py`](mock_mcp_server.py) is a tiny stdlib-only MCP server
that deliberately crashes mid-tool-call (on the 2nd call by default):

```sh
mcp-keepalive -- python3 examples/mock_mcp_server.py
```

Then send the JSON-RPC lines from the script's docstring and watch the
orphaned request get replayed after restart. This is the same scenario the
integration test in `tests/crash_recovery.rs` automates.
