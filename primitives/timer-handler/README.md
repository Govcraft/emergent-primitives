# timer-handler

Publish an event when a key reaches its deadline. A progress message can
extend the deadline, and a completion message can cancel it. Use separate
instances for a silence detector and a hard time limit.

## Installation

Available in emergent-primitives 0.13.0. Use Emergent 0.14.0 or later
to install from the marketplace.

```bash
emergent marketplace install timer-handler
```

The example uses the default Linux install path. Adjust it for your system.
See [state and delivery](../keyed-handler/#state-and-delivery) for file
locations and replay behavior.

## Detect a silent shard

```toml
[[handlers]]
name = "shard-silence"
path = "~/.local/share/emergent/primitives/bin/timer-handler"
args = [
  "--arm-on", "shard.opened",
  "--reset-on", "shard.progress",
  "--cancel-on", "shard.finished",
  "--key", ".run_id", "--key", ".shard_id",
  "--delay-ms", "60000",
  "--publish-as", "shard.silent",
  "--late-as", "shard.late", "--changed-as", "shard.timer"
]
subscribes = ["shard.opened", "shard.progress", "shard.finished"]
publishes = ["shard.silent", "shard.late", "shard.timer", "handler.error"]
```

Every input needs the same key fields. Repeat each action flag for additional
topics. The action flags define the subscriptions. If you also supply `-s`,
repeat it for every action topic.

Suppose shard 8 opens at 100,000 ms and makes progress at 140,000 ms. If
nothing else arrives, the handler publishes the opening payload on
`shard.silent` at 200,000 ms with this extra `timer` object.

```json
{
  "key": ["build", 8],
  "armed_at_ms": 100000,
  "deadline_ms": 200000,
  "fired_at_ms": 200000,
  "resets": 1,
  "late": false
}
```

The fired event keeps the opening message's correlation ID and names that
message as its cause. A reset preserves the opening payload. A second arm
replaces it and starts a new timer unless you set `--on-rearm keep`.

## Choose one schedule

- `--delay-ms 60000` waits one minute from an arm or reset.
- `--delay-field .backoff_ms` reads the delay from each arm or reset.
- `--at-field .due_ms` reads an absolute Unix timestamp in milliseconds.
  An arm due now fires immediately. A past deadline also fires immediately
  with `timer.late = true`.

Times must be nonnegative integers. A reset cannot shorten a deadline.
Missing or null keys, nonscalar key components and invalid time fields go to
`--error-as` (default `handler.error`) without changing the active timer.

## Handle races and restarts

The handler processes due timers before applying an input at the deadline.
A cancellation received earlier removes the timer. After firing,
`--late-as` reports a `late_cancel` or `late_reset` in `timer.event` for
`--closed-ttl-ms` milliseconds (default 86400000, one day). A new arm
replaces the fired record. Resets and cancellations for unknown keys do
nothing. Set `--changed-as` to observe `armed`, `rearmed`, `reset`,
`cancelled` and `dropped` events.

Each instance persists deadlines and pending publications in SQLite. Use
`--state` to select a dedicated file for the instance. A deadline missed
during downtime fires on startup with `timer.late = true` unless you set
`--on-missed drop`. Delivery is at least once. If repeat delivery would
trigger a second action, deduplicate downstream using the key and an
identifier for the particular attempt.
