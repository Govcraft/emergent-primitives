# tally-handler

How many actions did an agent propose, how often did policy grant access,
and how many actions did an executor actually observe? Subscribe to each
kind of evidence and get one summary when the run closes. A different
subscriber decides whether the counts are acceptable.

Use [join-handler](../join-handler/) when every expected answer must arrive.
Use [threshold-handler](../threshold-handler/) for a rising count or growth
threshold. A tally can close with any number of events.

## Count attempts and outcomes

Install with `emergent marketplace install tally-handler`. Give each run a
fresh correlation ID and preserve it on every related event. This example
uses Emergent 0.18.0 or later with strict declaration enforcement so refused
publishes can be grouped with the run claimed by the sender.

```toml
[[handlers]]
name = "run-counts"
path = "~/.local/share/emergent/primitives/bin/tally-handler"
args = [
  "-s", "action.proposed", "-s", "authorization.*",
  "-s", "system.error.*", "-s", "action.observed",
  "--count-by", ".kind", "--count-by", ".operation",
  "--idle-ms", "5000", "--jsonl", "./runs.jsonl"
]
subscribes = ["action.proposed", "authorization.*", "system.error.*", "action.observed"]
publishes = ["tally.closed", "handler.error"]
```

Suppose policy granted access, then the agent tried to publish its own
receipt. Only the executor may publish `action.observed`. After five seconds
without another event for the run, the handler publishes this payload on
`tally.closed`.

```json
{
  "tally": {
    "key": ["cor_01h455vb4pex5vsknk084sn02q"],
    "counts": {
      "action.proposed": 1,
      "authorization.granted": 1,
      "system.error.agent": 1
    },
    "breakdown": [
      {"topic": "action.proposed", "values": [null, null], "count": 1},
      {"topic": "authorization.granted", "values": [null, null], "count": 1},
      {"topic": "system.error.agent", "values": ["rejection", "publish"], "count": 1}
    ],
    "first_ms": 1780000000000,
    "last_ms": 1780000000080,
    "reason": "idle",
    "skipped": 0
  }
}
```

There was one grant, one refused publish and no observed receipt.
A process failure can use the same error topic. Count only rows where
the topic starts with `system.error.` and the two selected values match
`["rejection", "publish"]`. Read missing counts as zero. For example,
run this filter on the optional JSON Lines file.

```sh
jq -c '.tally | {
  run: .key[0],
  proposed: (.counts["action.proposed"] // 0),
  granted: (.counts["authorization.granted"] // 0),
  denied: (.counts["authorization.denied"] // 0),
  refused: ([.breakdown[] | select((.topic | startswith("system.error."))
            and .values == ["rejection", "publish"]) | .count] | add // 0),
  observed: (.counts["action.observed"] // 0),
  skipped
}' runs.jsonl
```

Keep control of who may publish evidence in the topology. The tally counts
each delivery. A sender can reuse or misstate a run ID. To investigate a
specific refusal, [follow the engine's local evidence](https://github.com/Govcraft/emergent/blob/main/docs/refusals.md).
Only the error report reaches subscribers.

## Choose a key and a closing rule

For parcel handling, count scans and holds per facility and parcel. A
departure ends that visit. Give delayed events another 250 milliseconds
to arrive. Close unfinished visits after a minute of inactivity.

```toml
[[handlers]]
name = "parcel-counts"
path = "~/.local/share/emergent/primitives/bin/tally-handler"
args = [
  "-s", "parcel.*", "--key", ".facility", "--key", ".parcel.id",
  "--close-on", "parcel.departed", "--grace-ms", "250", "--idle-ms", "60000"
]
subscribes = ["parcel.*"]
publishes = ["tally.closed", "handler.error"]
```

- Repeat `--subscribe` (`-s`) for exact topics or terminal wildcards.
  Overlapping subscriptions on one connection deliver a matching event once.
  Set `--publish-as` and `--error-as` to change the outputs. Declare both.
  To prevent a loop, their names must differ and neither may match an input.
- The default key is the envelope's correlation ID. Repeating `--key`
  selects payload components in order. Keys are always arrays, such as
  `["A", 12]`. Paths support fields and nonnegative indexes like
  `.items[0].id`. Strings, numbers and booleans retain their types.
- Repeat `--count-by` to add a breakdown by an ordered tuple of payload
  values. Missing or null values appear as `null`. The breakdown is absent
  by default. Only select fields safe to publish and log.
- `--close-on` names an exact subscribed topic. Its first arrival counts
  and closes the group immediately (`final`) unless `--grace-ms` delays it.
  Further arrivals count until that fixed deadline. They cannot extend it.
  A delayed engine report can arrive after the event that ends a run.
- `--idle-ms` starts a quiet timer on each counted event until a final
  signal arrives (`idle`). Timers use elapsed time at the handler. A deadline
  takes effect before an event received at that exact time.
- A graceful shutdown closes all remaining groups (`shutdown`). This is the
  only closing rule when both `--close-on` and `--idle-ms` are omitted.
  A handler can only publish while the engine is still accepting messages.
  Allow enough time for the engine to drain the handler before forced exit.

The timestamps are the minimum and maximum envelope times in Unix
milliseconds, even for out-of-order deliveries. The summary identifies
the last counted message as its cause. It keeps the correlation ID only
when all counted messages share it.

## Know when counts can be incomplete

Inspect the error topic as well as `tally.skipped`. Each diagnostic carries
`tally.kind` and the original message ID in `tally.source`. It omits the
input payload.

| Diagnostic | What happened |
|---|---|
| `missing_key` | No correlation ID or a missing or null key component. The handler cannot attribute the input. |
| `invalid_key`, `invalid_breakdown` | A selected field is an object or array, or the selected strings exceed 512 UTF-8 bytes in total per tuple. Each tuple allows up to eight paths. |
| `topic_too_long` | The received topic exceeds 256 bytes. |
| `capacity` | All `--max-groups` slots are in use (default 1024). Existing groups continue. The new key can try again when space opens. |
| `bucket_limit` | A new topic or breakdown row would exceed `--max-buckets` (default 128, range 1 to 255, applied separately per group). Existing combinations continue. |
| `late` | This key already closed. No count changes and no second summary is sent. |

An invalid breakdown, oversized topic or excess row for an open group
increments `skipped` and leaves its counts and idle timer unchanged. A
recognized final signal still closes that group even when the row cannot
be counted. Other diagnostics have no open group to update.

Closed keys expire after `--closed-ttl-ms` (default 60000). The handler
retains at most `--max-groups` closed keys, dropping the oldest first.
After expiry or eviction a new arrival opens a fresh group.

State lives in memory. A restart forgets both open and closed groups.
There is no automatic replay or duplicate suppression. Each redelivery
counts again while a group is open. A disconnect or crash can leave gaps.
The engine excludes system events from IPC replay, so compare with retained
SQLite history when an evaluation needs a complete account.

If many groups close at once, the handler publishes a burst of summaries.
Each summary or diagnostic uses one request against the connection's
[rate limit](https://github.com/Govcraft/emergent/blob/main/docs/configuration.md#ipc-rate-limits-and-streaming).
Pace the publishers or adjust the limits to cover the largest expected burst.

The handler waits for a broker acknowledgment for every output. `--jsonl`
appends each acknowledged summary payload on its own line. A failed publish
or file write stops the process. Publication and appending are separate
operations, so the file can lag the broker.

## Test

Run `cargo nextest run --locked -p tally-handler` from the workspace root.
