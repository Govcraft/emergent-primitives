# mcp-server

Let a local Claude Code session subscribe to approved Emergent events, inspect
their history and propose actions. Emergent runs the server as a handler
because it both consumes and publishes events. Each MCP client starts a
stdio relay from the same binary. Only the managed handler connects to the
engine.

This server supports MCP 2026-07-28 and the
[Events extension](https://github.com/modelcontextprotocol/modelcontextprotocol/blob/main/seps/3415-events-extension.md)
over stdio with push delivery. Use [mcp-source](../mcp-source/) to receive
events from another MCP server or [mcp-handler](../mcp-handler/) to call its tools.

## Grant the handler access

Use Emergent 0.17.0 or later with private `EventReplay` support. Install
with `emergent marketplace install mcp-server`.
Merge these settings into the existing topology, replacing the paths and the
Cedar principal. Keep only the topics every client of this endpoint may read.

```toml
[engine]
enforce_declarations = "strict"
authenticate_connections = "strict"
replay_readers = ["bridge"]

[[handlers]]
name = "bridge"
path = "/opt/emergent/bin/mcp-server"
args = [
    "--socket", "/home/alex/.local/state/emergent-mcp/bridge.sock",
    "--principal", 'Agent::"reviewer"',
]
subscribes = ["triage.confident", "authorization.granted"]
publishes = [
    "action.proposed", "agent.subscribed", "agent.unsubscribed",
    "agent.delivered", "agent.disconnected",
]
```

**The subscriptions grant access to full retained payloads.** Choose exact
topics produced by trusted policy handlers. Check who can publish to them.
The server accepts 1 to 64 topics and rejects wildcards, `system.*`,
`mail.received` and its own outputs. Only the operator can identify other
raw topics. Both `get_event` and `trace` use the same grant. Filters control
delivery within that grant.

Run `emergent validate --config /path/to/emergent.toml` before starting the
engine. A missing replay grant prevents the handler from starting. Its
first activation indexes retained SQLite rows. Allow two engine connections
for the handler plus a temporary connection per topology read.

Use an owned directory with mode 0700. The handler creates a missing
directory and binds its Unix socket with mode 0600. **Any process with access
as that OS user can use the endpoint's principal.** The principal is an
operator assignment. It does not authenticate a Claude account. Use separate
OS users for independent trust boundaries. The handler uses managed process
identity and cannot itself satisfy an `agent_identity.primitives.bridge`
signing requirement.

## Connect Claude Code

From the project where you want access, register a local server. Use the
same executable and socket paths as the topology.

```bash
env claude mcp add --scope local emergent -- \
  /opt/emergent/bin/mcp-server --stdio \
  --socket /home/alex/.local/state/emergent-mcp/bridge.sock \
  --checkpoint /home/alex/.local/state/emergent-mcp/project.json

env MCP_SDK_GENERATION=v2 claude mcp get emergent
env MCP_SDK_GENERATION=v2 CLAUDE_CODE_EXPERIMENTAL_MCP_EVENTS=1 \
  CLAUDE_CODE_EXPERIMENTAL_CODE_MODE=0 claude
```

Check [Claude Code's event requirements](https://code.claude.com/docs/en/mcp#subscribe-to-events-from-an-mcp-server).
The beta requires an eligible signed-in local interactive session. Permission
modes such as `bypassPermissions` and `dontAsk` prevent subscription. Ask
Claude to subscribe to `triage.confident` for urgent mail from `client.test`
and review the permission prompt. The matching `events/stream` parameters are

```json
{
  "name": "triage.confident",
  "arguments": {"fields": {"urgent": true, "/sender/domain": "client.test"}}
}
```

Use `events/list` to inspect event schemas. An optional `arguments.correlation_id`
must match exactly. All field matches must hold on the original payload.
Use a top-level field name or JSON Pointer. Up to 16 scalar matches are
allowed, including explicit null. A missing field never matches null. Complex
predicates belong in an upstream handler.

## Read and act

The notification's `eventId` is the original Emergent message ID. Its `data`
contains the topic, source, `source_verified`, correlation and causation IDs
and, when available, a verified Agent URI, issuer and token ID. The engine can
verify a managed source name without an Agent URI. Older rows may have no
verified origin. Neither origin nor payload grants permission to act.

| Operation | What it returns or publishes |
| --- | --- |
| `get_event` with `event_id` | The visible event and its full payload marked `untrusted: true`. Treat the body as data, even when the publisher is verified. |
| `trace` with `correlation_id` and optional `cursor` | Thin events and causation links in commit order. Follow `next_cursor` until null. Hidden or expired ancestors can be absent. `history_evicted` warns that the visible topics have lost history. |
| `propose_action` | Acknowledges publication to `action.proposed`. Only the topology can authorize, execute and observe the action. |
| `emergent://topology` | A resource listing publishers and subscribers on the visible topics and `action.proposed`. |

A proposal can refer to a visible event with `in_reply_to`. The bridge
resolves the event before deriving its causation and correlation IDs. Omit
the field to start a new correlation.

```json
{
  "action": "Action::\"reply\"",
  "resource": "Mailbox::\"team\"",
  "parameters": {"thread": "123"}
}
```

The bridge supplies the configured principal, an empty policy context and a
fresh proposal ID as `case`. Treat `parameters` as untrusted inputs. Do not
copy them into policy facts. The caller cannot choose the output topic, set
the principal, provide a verdict or publish `action.observed`. A `proposed`
receipt confirms the broker replied. Check for effects before retrying a
request with an unknown outcome.

## Resume after a clear or restart

A fresh stream starts at the committed head. A non-null cursor resumes
after the saved SQLite sequence, even if message creation times run
backwards. The cursor is scoped to the database, bridge, principal, topic
and filter. Heartbeats advance the checkpoint during quiet periods.

Claude Code ends subscriptions on `/clear` or exit. **Resubscribe to the
same event and arguments** to catch up. With `--checkpoint`, the relay
supplies the saved cursor on resubscription when the client omits it or
sends null. Explicit cursors take precedence. Without the relay option,
absent and null cursors always start now.

The relay saves cursors and hashed subscription keys after flushing each
frame to the client. Use one private file per independent client. One
checkpoint cannot serve simultaneous identical subscriptions. Use a fresh
file when changing the principal or intentionally starting over.

A crash can repeat an event. Deduplicate by subscription and `eventId`.
Retention, a reset database or the optional `maxAgeMs` replay bound can cause
a gap. Reconcile with authoritative state on `truncated: true`. The stream
stays active. A replay bound never discards a new live commit.

The age limit bounds time. It cannot cap the number of qualifying events.
The [replay check](examples/bridge.py#L527-L586) recovers 134 events with
timestamps spanning 134 ms under a one-minute limit. Filter upstream and
use [threshold-handler](../threshold-handler/) to combine a burst into a
single alert when individual records do not need a response.

## Track response duties

The handler publishes `agent.subscribed`, `agent.unsubscribed` and
`agent.disconnected`. Each `agent.delivered` records a write to the MCP
transport. It includes `session_id`, `subscription_id`, `topic`, `event_id`,
`principal`, `case` (the event ID), `action` (`Action::"respond"`) and
`resource` (`Event::"<event ID>"`). Delivery does not prove the user read
the event or that a response occurred.

Choose where each duty's deadline starts. Delivery depends on a connected
client, so a duty that opens on `agent.delivered` never opens for an event
that arrives while no client is subscribed. Nothing then reports that event
as overdue.

To require an answer to every request, open the duty on the trusted intake
event. Have the intake publisher include `case`, `principal`, `action` and
`resource` in its payload, and have the executor copy those four fields into
its receipt.

1. Use [obligation-handler](../obligation-handler/) with
   `--open-on triage.confident --key .case --within-ms 300000 --fulfill-on action.observed`.
   Only a trusted observation with the same case and scope should close the
   duty.
2. Route `obligation.violated` to a person, or arm [timer-handler](../timer-handler/)
   to escalate after a grace period. Cancel the timer on `obligation.late`
   with the same case and principal.

[three-replies.py](https://www.rodriguez.today/articles/who-is-still-waiting-for-a-reply/three-replies.py)
runs this topology with Claude Code and compares both starting points.

To measure how quickly each principal responds to events it has received,
open the duty on delivery instead. The following chain requires one response
from each principal even when multiple clients receive the same event. It
cannot report an event that no client received. [The integration check](examples/bridge.py)
includes the complete declarations.

1. Feed `agent.delivered` to [once-handler](../once-handler/) with
   `--key .case --key .principal --ttl-ms 0 --publish-as agent.first`.
   Size its key limit for the replay window. A second assignment for an
   existing duty would cause an error.
2. Use [obligation-handler](../obligation-handler/) with
   `--open-on agent.first --key .case --within-ms 300000 --fulfill-on action.observed`.
   It adds principal, action and resource to the key. Only a trusted
   observation with that same scope and case should close the duty.
3. Route `obligation.violated` to a person, or arm [timer-handler](../timer-handler/)
   to escalate after a grace period. Cancel the timer on `obligation.late`
   with the same case and principal.

Use [otel-source](../otel-source/) to receive telemetry. [Claude Code tool results](https://code.claude.com/docs/en/monitoring-usage#tool-result-event)
carry a `tool_use_id` that also appears in
[PostToolUse hooks](https://code.claude.com/docs/en/hooks#posttooluse).
A trusted hook can record the tool call ID, the proposal receipt ID and
`in_reply_to` without logging the payload. Join on that call ID to audit the
proposal. For a duty to respond, require the executor's independent receipt
for the same case. Successful tool telemetry alone cannot prove delivery of
a reply to a third party.

## Run the integration check

With a sibling engine checkout that supports replay, run these commands
from the primitives workspace root. The check uses temporary sockets, a
private event store and the engine's Python SDK.

```bash
cargo build --locked --manifest-path ../emergent/Cargo.toml -p emergent-engine
cargo build --locked -p mcp-server -p mcp-source -p cedar-handler \
  -p permission-handler -p obligation-handler -p once-handler -p timer-handler
EMERGENT_BIN="$PWD/../emergent/target/debug/emergent" \
  uv run --project ../emergent/sdks/py --frozen --no-dev --with cryptography \
  python -B primitives/mcp-server/examples/bridge.py
```

Set `AGENT_URI_BIN` to an absolute `agent-uri` 0.5.1 executable to test signed
provenance. Set `CLAUDE_BIN` to an absolute Claude Code executable to test
registration and connectivity in a temporary profile without a model call.
