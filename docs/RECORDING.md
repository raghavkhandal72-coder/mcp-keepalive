# Session recording & replay

`--record` captures a whole MCP session — every JSON-RPC message in
both directions plus the proxy's lifecycle events — to a JSONL file.
`--replay` later re-runs the recorded client traffic against a fresh
server process and checks the responses still match. No AI client,
no LLM tokens: this is how you turn "the agent crashed two hours in"
into a deterministic, CI-runnable reproduction.

```sh
# Record (wrap your server as usual)
mcp-keepalive --record session.jsonl -- python my_server.py

# Replay against the same (or a fixed) server
mcp-keepalive --replay session.jsonl -- python my_server.py
echo $?   # 0 = matched, 1 = diverged
```

> ⚠️ **Privacy:** recordings contain **raw tool arguments and
> results**, which may include secrets, file contents, and personal
> data. Treat a recording like a sensitive log: review/redact before
> sharing, never commit one to a public repo unreviewed.
>
> ⚠️ **Side effects:** replay **re-executes real tool calls**
> against whatever server command you give it. Point it at a scratch
> environment for tools that write, send, or spend.

## File format

One JSON object per line (JSONL), append mode, flushed after every
record — a recording survives the proxy or machine dying mid-session.
A torn final line (crash mid-append) is tolerated by `--replay`.

Every record has:

| Field | Meaning |
| --- | --- |
| `v` | Format version (currently `1`) |
| `seq` | Sequence number within this recording run, from 1 |
| `t_ms` | Milliseconds since recording start (monotonic clock) |
| `kind` | `"message"` or `"event"` |
| `generation` | Upstream process generation (1 = first spawn, +1 per restart) |

Message records add `dir` and the raw `message`:

| `dir` | Meaning |
| --- | --- |
| `client_to_server` | Received from the MCP client (forwarded or buffered) |
| `server_to_proxy` | Received from the upstream (forwarded or swallowed, e.g. rehydration) |
| `proxy_to_client` | Written to the client (forwarded + proxy-generated errors/notifications) |
| `proxy_to_server` | Written by the proxy itself (replayed `initialize`, `notifications/initialized`, heartbeat `ping`) |

Event records add `event` plus event-specific fields:

| `event` | Extra fields | When |
| --- | --- | --- |
| `session_start` | `command` | Proxy starts |
| `spawn` / `restart` | `command` | Upstream process started (generation 1 / >1) |
| `spawn_failed` | `error` | Upstream command could not start |
| `crash` | `reason` | Upstream lost (EOF, failed write, heartbeat timeout, sleep/wake) |
| `restart_scheduled` | `attempt`, `delay_ms` | Backoff wait before respawn |
| `request_replay` | `count`, `ids` | In-flight requests re-queued after a crash |
| `session_rehydrated` | — | Handshake replay accepted by new upstream |
| `give_up` | `reason` | Retries/budget exhausted; proxy exits |
| `shutdown` | — | Client disconnected or signal received |

Example (real recording of the bundled mock server crashing on its
2nd tool call; message bodies trimmed):

```json
{"v":1,"seq":1,"t_ms":0,"kind":"event","event":"session_start","generation":0,"command":["python3","examples/mock_mcp_server.py"]}
{"v":1,"seq":2,"t_ms":0,"kind":"event","event":"spawn","generation":1,"command":["python3","examples/mock_mcp_server.py"]}
{"v":1,"seq":3,"t_ms":0,"kind":"message","dir":"client_to_server","generation":1,"message":{"jsonrpc":"2.0","id":1,"method":"initialize","params":{...}}}
{"v":1,"seq":11,"t_ms":59,"kind":"message","dir":"server_to_proxy","generation":1,"message":{"jsonrpc":"2.0","id":3,"result":{...}}}
{"v":1,"seq":14,"t_ms":60,"kind":"event","event":"crash","generation":1,"reason":"upstream closed stdout (crashed or exited)"}
{"v":1,"seq":15,"t_ms":60,"kind":"event","event":"request_replay","generation":1,"count":1,"ids":[4]}
{"v":1,"seq":17,"t_ms":202,"kind":"event","event":"restart","generation":2,"command":["python3","examples/mock_mcp_server.py"]}
{"v":1,"seq":23,"t_ms":250,"kind":"message","dir":"server_to_proxy","generation":2,"message":{"jsonrpc":"2.0","id":4,"result":{...}}}
```

## Replay semantics

- Only `client_to_server` messages are re-sent, **in recorded
  order**. Notifications are sent without waiting; for each request,
  replay waits for the response with the matching id
  (`--replay-timeout-ms`, default 10 s).
- Timing: recorded gaps between client messages are divided by
  `--replay-speed` (default `10`, i.e. 10× faster; `1` = realtime;
  `0` = no delays) and each gap is capped at 1 s, so coffee breaks
  don't stall the replay but ordering/relative timing is preserved.
- Server-initiated requests (sampling, elicitation) are answered
  with a JSON-RPC error — there is no client attached. Server
  notifications are observed but not compared.
- Comparison is **structural, not byte-equal**, so volatile payloads
  (timestamps, counters) don't fail every replay. For each request:
  - result vs error must agree; error codes must match;
  - `result.isError` must match;
  - `tools/list` tool **names** must match;
  - `initialize` `serverInfo.name` must match.
- A request that never got a response in the recording (the crash
  case) counts as **matched** if replay also gets no response —
  the bug reproduced faithfully — and **mismatched** if the fixed
  server now answers.
- Exit code: `0` when everything matched, `1` on any
  mismatch/missing response, so it drops into CI as a regression
  test: record the failing session once, replay it on every commit.

Real output — the crash recording above, replayed against the mock
server with the crash disabled (the "fix"), then re-armed:

```console
$ mcp-keepalive --replay session.jsonl -- python3 examples/mock_mcp_server.py
replay session.jsonl -> python3 examples/mock_mcp_server.py
  sent 5 client message(s) in 51 ms
  matched: 4  mismatched: 0  missing: 0
  recorded session had 1 upstream crash(es)
✓ replay matched the recorded session
```

## Limitations

- Replay is single-server and stdio-only, like the proxy.
- Stateful servers may behave differently on replay if their state
  came from outside the recorded traffic (files, network, clock).
  Structural comparison absorbs small drift, not semantic change.
- Recordings grow with traffic; there is no rotation or redaction
  built in (see the privacy warning above).
