# threshold-handler

Emit an event when a count first reaches a threshold. A group can also qualify
by growth against the immediately preceding window. Each group re-arms as
soon as the combined condition becomes false.

For example, alert when at least five distinct clients report errors for an
endpoint in ten seconds, with at least twice as many clients as in the previous
ten seconds. Each `traffic.observed` payload carries an item such as
`{"endpoint":"/checkout","client":"shop-4"}`.

```toml
[[handlers]]
name = "endpoint-surges"
path = "./target/release/threshold-handler"
args = [
  "-s", "traffic.observed", "--key", ".endpoint", "--item-key", ".client",
  "--window-ms", "10000", "--min-count", "5", "--growth-factor", "2",
  "--publish-as", "traffic.surged"
]
subscribes = ["traffic.observed"]
publishes = ["traffic.surged", "handler.error"]
```

Build from the workspace root with `cargo build --locked --release -p threshold-handler`
or set `path` to the installed binary. Declare the exact input, crossing and
error topics. Give each a different name. Set `--error-as` to change
`handler.error`.

## Define a crossing

At processing time t, the current window is (t − W, t] and the previous one
is (t − 2W, t − W]. Both use `--window-ms` for W. An observation moves to the
previous window at exactly W milliseconds and expires at exactly 2W. A timer
advances both windows even with no input. If execution falls behind, the
handler visits every elapsed boundary in order.

- Repeat `--key` to group by a tuple, for example `--key .region --key .endpoint`.
  Paths accept fields and nonnegative array indices such as `.events[0].region`.
  Strings, numbers and booleans keep their types. The key in the result is always
  an array.
- Without `--item-key`, each item counts. With it, each distinct contributor
  counts once per group in each window. The same client can occur in both.
  Expiring one occurrence leaves later occurrences intact.
- `--min-count` must be a positive integer. `--growth-factor` also requires
  `current >= previous × factor`. The factor is a positive decimal with up to six
  fractional digits, compared using exact integers. An empty baseline still
  requires the minimum. Both windows start empty and there is no warm-up delay.
- The clock uses monotonic elapsed time anchored at startup to Unix
  milliseconds. Sender timestamps and out-of-order application data do not
  change receipt order. Window and stream timeout values accept integers
  from 1 through 4,294,967,295 milliseconds.
- At each boundary all expirations and transfers take effect together, before
  new input at that millisecond. If the previous count falls from three to two
  while the current count stays at five, the example fires on expiry.

The handler keeps moving counts and crossing state together so both are
evaluated at the same instant without publishing every intermediate count.
For an independent cooldown, subscribe [once-handler](../once-handler/) to
the result using the desired components of `.threshold.key`.

## Read the result

```json
{
  "threshold": {
    "key": ["/checkout"],
    "current": 5,
    "previous": 2,
    "previous_start_ms": 1780000000000,
    "current_start_ms": 1780000010000,
    "end_ms": 1780000020000,
    "trigger": "expiry",
    "source": "msg_01h455vb4pex5vsknk084sn02q"
  }
}
```

`trigger` is `input` or `expiry`. An expiry reports the logical boundary
even if the handler woke late. `source` and the envelope's `causation_id`
identify the latest contributing message for this key. Its `correlation_id`
passes through. The handler retains the keys and provenance and omits the
original payload. Batches add the zero-based `item_index` of the last matching
item. Indexed streams also include `stream_id` and the chunk `index`.

## Choose the input format

Ordinary input accepts one item or an array. Set `--items .frames` to select
a nested array instead. Each batch is validated in full, given one receipt
time and evaluated once with the final counts for all affected keys. A
single batch can trigger any number of groups. Missing, null or composite
key values reject the whole batch. The error topic reports
`threshold.kind = "invalid_input"` with a reason and source message ID.
An ordinary invalid message leaves previous valid samples intact.

For [indexed SDK streams](https://github.com/Govcraft/emergent/blob/main/docs/streaming.md),
set `--stream-timeout-ms 90000`. Use `--items .frames` as well for batches
from [websocket-handler](../websocket-handler/) with `--chunk-ms`. Choose a
timeout long enough to observe desired idle crossings before a reset.

| Input in indexed mode | Effect |
| --- | --- |
| New stream ID | Start a fresh pair of windows, independent of other streams. |
| Chunk | Evaluate its payload under the same item rules as ordinary messages. |
| Missing index or late join | Report `gap` with `expected` and `received`, clear this stream, then process the observed frame. |
| Invalid chunk payload | Report `invalid_input` and clear only this stream. |
| End | Discard this stream. An interrupted end also reports `interrupted`. |
| Idle timeout | Report `timeout` and discard the stream. |

Indexed mode uses the SDK's `StreamSubscriber`. It ignores ordinary messages,
malformed frame headers, duplicate or out-of-order frame indices, and changes
of sender, topic or correlation within a run. Start a fresh stream ID after
a timeout or end. Ordinary mode reports an error for indexed frames.

State lives in memory. A restart clears it. Replayed ordinary messages count
again at their new receipt times. Each group retains contributions for at most
two windows, then disappears when empty. Memory scales with the active item
rate, key sizes, window width and open streams. Each contribution enters,
moves and expires once. The handler visits only affected keys and requests a
broker acknowledgment for each output. Publication failure stops the process.
Configure supervision and downstream idempotency as appropriate.

## Verify and measure

Run the tests including two isolated real-engine checks with Emergent 0.16.0
available on `PATH` or an absolute `EMERGENT_BIN` path.

```sh
cargo nextest run --locked -p threshold-handler --all-targets --run-ignored all
```

[Replay](examples/replay.rs) records a deterministic synthetic sequence of
2,000 chunks of 96 items, spaced 40 ms apart. It compares one-second windows
using 320 possible keys, 32 contributors, a minimum of five and a growth
factor of two. The independent scan reconstructs both sets before and after
each chunk, including every expiry through two final empty windows.

```sh
cargo build --locked --release -p threshold-handler --example replay
work=$(mktemp -d)
target/release/examples/replay record > "$work/chunks.jsonl"
for mode in detect scan; do
  target/release/examples/replay "$mode" < "$work/chunks.jsonl" > "$work/$mode"
done
cmp "$work/detect" "$work/scan"
```

A Linux x86-64 run produced byte-identical records for 13,909 crossings,
including 7,226 triggered by expiry. Medians over five runs follow.

| Calculation | Items per second | Peak resident memory |
| --- | ---: | ---: |
| Incremental detector | 1,167,551 | 3,900 KiB |
| Full scan | 69,736 | 3,400 KiB |

Rates include reading the recording, JSON decoding and writing the normalized
crossings. The comparison excludes IPC, actual waiting between arrivals and
the engine's event store. Memory is the whole process high-water mark from
Linux `/proc/self/status`. Measurements vary with hardware and workload.
