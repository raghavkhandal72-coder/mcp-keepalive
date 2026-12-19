#!/usr/bin/env python3
"""A tiny mock MCP server you can crash-test mcp-keepalive with.

It speaks just enough MCP over stdio (newline-delimited JSON-RPC):
initialize, notifications/initialized, ping, tools/list, tools/call.

It deliberately crashes *without responding* on the Nth tool call overall
(default: the 2nd), using a counter file so the crash happens once even
across restarts -- exactly the failure mcp-keepalive recovers from.

Try it:

    # Terminal 1: run it behind the proxy and talk to it by hand
    mcp-keepalive -- python3 examples/mock_mcp_server.py
    {"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"manual","version":"0"}}}
    {"jsonrpc":"2.0","method":"notifications/initialized"}
    {"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"counter","arguments":{}}}
    {"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"counter","arguments":{}}}

The second call kills the server mid-request; mcp-keepalive restarts it,
replays the handshake and the orphaned call, and you still get a response
for id=3. Delete the counter file to re-arm the crash.

Environment:
    MOCK_CRASH_ON_CALL   call number to crash on (default 2; 0 = never)
    MOCK_COUNTER_FILE    counter path (default: $TMPDIR/mock_mcp_counter)
"""
import json
import os
import sys
import tempfile

CRASH_ON = int(os.environ.get("MOCK_CRASH_ON_CALL", "2"))
COUNTER_FILE = os.environ.get(
    "MOCK_COUNTER_FILE", os.path.join(tempfile.gettempdir(), "mock_mcp_counter")
)


def next_call_number() -> int:
    try:
        with open(COUNTER_FILE) as fh:
            n = int(fh.read().strip() or "0")
    except (OSError, ValueError):
        n = 0
    n += 1
    with open(COUNTER_FILE, "w") as fh:
        fh.write(str(n))
    return n


def send(obj) -> None:
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()


def main() -> None:
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        msg = json.loads(line)
        method, mid = msg.get("method"), msg.get("id")
        if method == "initialize":
            send({"jsonrpc": "2.0", "id": mid, "result": {
                "protocolVersion": "2024-11-05",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "mock-mcp-server", "version": "0.1.0"},
            }})
        elif method == "ping":
            send({"jsonrpc": "2.0", "id": mid, "result": {}})
        elif method == "tools/list":
            send({"jsonrpc": "2.0", "id": mid, "result": {"tools": [{
                "name": "counter",
                "description": "Returns how many tool calls this server has seen.",
                "inputSchema": {"type": "object", "properties": {}},
            }]}})
        elif method == "tools/call":
            n = next_call_number()
            if CRASH_ON and n == CRASH_ON:
                print(f"mock: crashing on call {n} without responding",
                      file=sys.stderr, flush=True)
                os._exit(1)
            send({"jsonrpc": "2.0", "id": mid, "result": {
                "content": [{"type": "text", "text": f"call {n}: ok"}],
            }})
        elif mid is not None:
            send({"jsonrpc": "2.0", "id": mid,
                  "error": {"code": -32601, "message": f"unknown method {method}"}})


if __name__ == "__main__":
    main()
