# join-handler

Wait for distinct results in each run and stage. Only a complete join publishes
to `--publish-as`. Route `--timeout-as` to a separate recovery path so partial
results cannot trigger a successful build.

## Installation

Available in emergent-primitives 0.13.0. Use Emergent 0.14.0 or later
to install from the marketplace.

```bash
emergent marketplace install join-handler
```

The example uses the default Linux install path. Adjust it for your system.
See [state and delivery](../keyed-handler/#state-and-delivery) for file
locations and replay behavior.

## Join exactly the shards a stage opened

```toml
[[handlers]]
name = "join-stage"
path = "~/.local/share/emergent/primitives/bin/join-handler"
args = [
  "-s", "shard.approved", "-s", "shard.failed",
  "--key", ".run_id", "--key", ".stage_id", "--item-key", ".shard_id",
  "--arm-on", "stage.split", "--expect-items-field", ".shard_ids",
  "--timeout-ms", "5400000",
  "--publish-as", "stage.closed", "--timeout-as", "stage.partial",
  "--late-as", "stage.late", "--conflict-as", "stage.conflict",
  "--changed-as", "stage.changed"
]
subscribes = ["shard.approved", "shard.failed", "stage.split"]
publishes = ["stage.closed", "stage.partial", "stage.late", "stage.conflict", "stage.changed", "handler.error"]
```

Each message carries both `run_id` and `stage_id`. A `stage.split` declaring
`"shard_ids": ["a", "b"]` waits for one result from each of those shards.
A failure counts as a result in this example. Inspect the result payloads
before deciding whether to advance.

If only shard `a` arrives, `stage.partial` carries the arm payload plus this
`join` object after 90 minutes.

```json
{
  "key": ["run1", "compile"],
  "expected": 2,
  "received": 1,
  "results": [{"run_id":"run1","stage_id":"compile","shard_id":"a"}],
  "missing": ["b"],
  "timed_out": true,
  "late": false
}
```

A complete join carries the triggering payload and `join.timed_out = false`.
Results follow arrival order. Missing keys follow declaration order.
Output preserves the triggering message's correlation ID and names its ID
as the cause. A timeout uses the arm or first counted item as its cause.

## Choose one expectation

- `--arm-on stage.split --expect-items-field .shard_ids --item-key .shard_id`
  waits for an exact set. Declare distinct strings, numbers or booleans.
  An empty set completes immediately. Repeating the same set leaves the
  original deadline in place. A changed set or an undeclared item goes to
  `--conflict-as`.
- `--expect 3` waits for three distinct items.
- `--expect-field .total` reads a positive integer from each item. A
  disagreement goes to `--conflict-as` and leaves the original count intact.

Count modes omit `join.missing`. They deduplicate by message ID unless
`--item-key` supplies a business key. Use an item key if the same result
can arrive in different messages. The first accepted payload wins.
Missing or null keys, invalid counts and malformed declarations go to
`--error-as` (default `handler.error`) without changing the join.
Both `--late-as` and `--conflict-as` default to that same topic.

## Timing and restart

The deadline starts with the first counted item or the declaration. Early
items wait up to one `--timeout-ms` window from the first arrival for a
declaration. An arm starts a fresh window and sends undeclared items to
`--conflict-as`. If no arm arrives, each buffered item goes to that topic
with `join.reason = "missing_arm"` and the buffer expires.

Set `--changed-as` to track intermediate `join.event` values of `buffered`,
`armed` and `received`. After completion or timeout, the handler routes
arrivals to `--late-as` until `--closed-ttl-ms` expires (default
`--timeout-ms`). The same key can then start another join.

Each instance persists its state in SQLite. Set `--state` to choose its own
file. Choose a fresh file when changing key paths, the count, the arm topic
or the expectation paths. Overdue joins recovered on startup publish a partial with
`join.late = true`. Delivery is at least once. Downstream consumers can
deduplicate on the composite key if the topology never reuses a run and stage.
