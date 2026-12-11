# once-handler

Forward the first event for each key. Use a fixed window to limit repeated
notifications, or keep a key until a failure explicitly allows another
attempt. If the destination can atomically claim an operation, prefer that
guarantee for actions that must never run twice.

## Installation

Available in emergent-primitives 0.13.0. Use Emergent 0.14.0 or later
to install from the marketplace.

```bash
emergent marketplace install once-handler
```

The example uses the default Linux install path. Adjust it for your system.
See [state and delivery](../keyed-handler/#state-and-delivery) for file
locations and replay behavior.

## Allow one attempt per stage

```toml
[[handlers]]
name = "stage-guard"
path = "~/.local/share/emergent/primitives/bin/once-handler"
args = [
  "-s", "stage.ready",
  "--key", ".run_id", "--key", ".stage_id",
  "--ttl-ms", "0", "--max-keys", "100000",
  "--forget-on", "stage.failed",
  "--publish-as", "stage.first",
  "--duplicate-as", "stage.duplicate", "--changed-as", "stage.changed"
]
subscribes = ["stage.ready", "stage.failed"]
publishes = ["stage.first", "stage.duplicate", "stage.changed", "handler.error"]
```

The first `stage.ready` for a run and stage reaches `stage.first` with its
original payload plus an extra `once` object.

```json
{
  "event": "first",
  "key": ["run1", "compile"],
  "first_at_ms": 100000,
  "expires_at_ms": null
}
```

A second occurrence reaches `stage.duplicate` with the new message's payload
and `once.event = "duplicate"`. Omit `--duplicate-as` to suppress this event.
A `stage.failed` message with the same key clears the record so the next
`stage.ready` passes. Forgetting an unknown key has no effect.

Repeat `-s` for additional candidate topics and `--forget-on` for additional
retry topics. All candidates share one key space. Missing, null or nonscalar
key components go to `--error-as` (default `handler.error`) without changing
the record.

## Set a retention window

- `--ttl-ms 21600000` remembers each key for six hours from its first event.
  A duplicate updates recency and leaves the expiry unchanged. At expiry
  the next occurrence starts a new window.
- `--ttl-ms 0` disables expiry. The capacity limit still applies.
- `--max-keys` defaults to 100000. When a new key exceeds the limit, the
  handler evicts the least recently used key and logs the eviction. A later
  occurrence of an evicted key counts as a first occurrence.

Set `--changed-as` to observe `forgotten` and `expired` events. Each output
keeps the triggering message's correlation ID and names its ID as the cause.
An expiry uses the original first message.

Each instance persists keys and pending publications in SQLite. Use
`--state` to select a dedicated file. Expiry continues during downtime.
Delivery is at least once, so a crash before acknowledgement can replay
a pending first event. Design the receiving action to tolerate a replay.
