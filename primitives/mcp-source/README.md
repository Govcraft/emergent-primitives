# mcp-source

Subscribe to one event on a trusted [SEP-3415](https://github.com/modelcontextprotocol/modelcontextprotocol/blob/main/seps/3415-events-extension.md)
server. The source keeps the MCP session open and publishes updates to
Emergent. Use [mcp-handler](../mcp-handler/) to discover or invoke tools.
Neither primitive accepts a server address or command from event data.

## Subscribe

Inspect the server before configuring a workflow. This command prints the
paginated `events/list` catalog as one JSON object and exits. It opens no
subscriptions and needs no running engine.

```bash
mcp-source --url https://tracker.example.org/mcp --auth-token-env TRACKER_TOKEN --list-events
```

Choose the exact name, argument object and delivery mode from the catalog.
The server must advertise `io.modelcontextprotocol/events` on MCP 2026-07-28.
Declare a separate source for each filter. Give each source a separate private
checkpoint file in an existing directory.

```toml
[[sources]]
name = "docs_issues"
path = "~/.local/share/emergent/primitives/bin/mcp-source"
args = [
    "--url", "https://tracker.example.org/mcp",
    "--auth-token-env", "TRACKER_TOKEN",
    "--event", "issue.opened",
    "--arguments", '{"project":"docs"}',
    "--mode", "auto",
    "--cursor-file", "./docs-issues.cursor",
]
publishes = ["tracker.opened", "tracker.gap", "tracker.error"]
```

Set `TRACKER_TOKEN` in the source environment. Use HTTPS for remote MCP.
Leave off `--auth-token-env` for anonymous polling or push. For local stdio,
replace `--url` and `--auth-token-env` with `"--command", "/usr/local/bin/tracker-mcp", "--arg=--stdio"`.
The child inherits the environment and permissions of the source. Pass one
literal `--arg=VALUE` per argument. Keep secrets out of arguments because the
server can require selected values in HTTP routing headers.

## Route updates

Declare the three topics in order. Emergent supplies them through
`EMERGENT_PUBLISHES`. Direct launches can use `--publish-as`, `--gap-as` and
`--error-as`. The table shows example payloads on the default topics.

| Topic | Payload |
| --- | --- |
| `mcp.event` | `{"name":"issue.opened","event_id":"evt_01","timestamp":"2026-12-16T12:00:00Z","data":{"number":42}}` |
| `mcp.gap` | `{"name":"issue.opened","truncated":true}` |
| `mcp.error` | `{"name":"issue.opened","error":"forbidden","retryable":false}` |

Occurrences can also include `cursor` and `_meta`. Remote data cannot change
the output topic, correlation ID, or source. Treat it as untrusted. Validate
the fields a workflow needs before constructing a tool call or prompt.

The source waits for the broker to acknowledge each publish. That confirms
broker processing. Storage and downstream side effects can still fail.
Deduplicate durable work by source and `event_id`. On a gap, reconcile against
the upstream system. A retryable error can indicate a reconnect, a transient
upstream error or a suspended callback. A terminal error stops the source.

## Choose delivery

- `auto` prefers `push` and otherwise selects `poll`. It never opens a listener.
- `poll` drains a backlog immediately. `--poll-floor-ms` defaults to 1000 when
  caught up. `--max-events` suggests a page size.
- `push` opens a stream and checks the heartbeat interval the server grants.
- `webhook` registers an authenticated callback. Use the example below.

A new subscription starts at the current position. Without `--cursor-file`,
the position survives reconnects in the same process. `--max-age-ms` limits
replay when resuming. A missing or null cursor means the server cannot
replay that stream. Events during disconnection can be lost.

## Receive signed webhooks

Use an authenticated MCP endpoint. Route the public HTTPS path through a
TLS-terminating proxy to the matching loopback path and preserve the request
body and headers. Use a distinct port and public route for each subscription.

```toml
[[sources]]
name = "tracker_callbacks"
path = "~/.local/share/emergent/primitives/bin/mcp-source"
args = [
    "--url", "https://tracker.example.org/mcp",
    "--auth-token-env", "TRACKER_TOKEN",
    "--event", "issue.opened", "--mode", "webhook",
    "--webhook-url", "https://hooks.example.org/issues",
    "--webhook-listen", "127.0.0.1:9081",
    "--webhook-ttl-ms", "3600000",
    "--cursor-file", "./tracker-callbacks.cursor",
]
publishes = ["tracker.opened", "tracker.gap", "tracker.error"]
```

The client generates the signing key, answers signed verification challenges,
checks Standard Webhooks v1 HMAC-SHA256 signatures, timestamp freshness and
the subscription ID, and rejects bodies larger than 256 KiB. It acknowledges
event deliveries after broker acceptance and checkpointing. The granted
`refreshBefore` determines renewal. Shutdown cancels open streams and requests
webhook removal before closing the session.

## Verify delivery locally

From the primitives workspace, run the local integration example with Python
3.10 or later and Emergent 0.16.0 or later. Set `EMERGENT_BIN` to an absolute
path to select a specific engine binary.

```bash
cargo build --locked -p mcp-source
python3 primitives/mcp-source/examples/delivery.py
```

The example verifies discovery and starts its own engine, three local stdio servers and a private
event store. It simulates callbacks on the loopback side of a TLS proxy,
checks duplicate suppression and topic routing, and verifies unsubscription.
It needs no external service or credentials.
