# Durable handler runtime

[`join-handler`](../join-handler/), [`timer-handler`](../timer-handler/),
[`obligation-handler`](../obligation-handler/) and [`once-handler`](../once-handler/) use this private library. Each binary
defines its own CLI and transitions. A single Acton Reactive 10 actor owns
the SQLite connection, processes one transition at a time and schedules the
earliest deadline. A wake checks the current record, so a cancelled or
rescheduled deadline cannot fire from a stale message.

## Configure an instance

Repeat `--key` in the same order on each input path. For example, `--key
.run_id --key .items[0].stage` resolves to a JSON array such as
`["build-17", 3]`. The parser accepts jq-style field names and nonnegative
array indices. It supports no filters or arbitrary expressions. Strings,
numbers and booleans retain their types. Missing, null and composite values
go to `--error-as` without creating a record.

Declare each input in `subscribes` and each output in `publishes`, including
the default error topic `handler.error` or its replacement. Use
`--changed-as` for intermediate notifications. A topic cannot be both input
and output for one instance. Each output copies the triggering payload,
replaces the reserved `join`, `timer`, `assessment` or `once` field, preserves correlation
and names the triggering message as its cause. Non-object payloads appear
under `input`.

## State and delivery

With an automatic socket, the default file is
`$XDG_STATE_HOME/emergent/<engine.name>/<primitive.name>.db`.
The state root falls back to `~/.local/state`. A socket outside the runtime
directory or without the `.sock` suffix uses a stable hash of its path.
Set `EMERGENT_ENGINE_NAME` in the handler environment to choose the directory
name or use `--state` to supply an explicit file.

Use one local file per instance. The store uses SQLite WAL, full synchronous
commits and an exclusive lock on a persistent `.db.lock` sidecar. Keep the
database private because it contains event payloads. Stop the instance before
moving state and preserve the WAL. Use a fresh file when changing the
primitive name, handler kind, ordered key paths or join expectation. Drain
pending publications before changing the output topics.

Deadlines use Unix milliseconds. A deadline due at the time an input is
processed wins the tie. A running instance rechecks wall time at least every
minute while a deadline is pending. After downtime, the handler processes
overdue records before new inputs.

Each transaction saves the state change and its outgoing messages together.
The runtime sends one message at a time and removes it only after the
engine acknowledges publication. A failure stops the instance so its
supervisor can restart it. An interrupted publication can replay with the
same message ID, key and payload. A broker acknowledgment does not guarantee
that a subscriber was connected or completed its action. Inputs that never
reached a committed transition require upstream replay. Use a durable
idempotency key at the destination for irreversible actions.

## Verify recovery

From the repository root on Linux, run the following with Python 3 and
Emergent 0.15.0 on PATH. Set `EMERGENT_BIN` to test another engine binary.

```bash
cargo build --workspace --bins --examples
python3 primitives/keyed-handler/examples/recovery.py
```

The test starts the [example](examples/emergent.toml) in a temporary
directory, kills its engine with two joins open, then restarts without a
source. It checks the overdue timer, the completed and timed-out runs and
the message lineage. It then simulates a lost acknowledgment by restoring a
published envelope to the temporary outbox. The once handler must recognize
the replay after a second restart.
