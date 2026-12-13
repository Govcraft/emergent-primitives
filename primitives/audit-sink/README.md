# audit-sink

Record subscribed Emergent messages in a hash chain with [acton-audit](https://crates.io/crates/acton-audit). Each JSON line contains a sequence number, trail ID, previous hash, hash and `payload`. The payload is the Emergent envelope, including the message ID, source, type, timestamp, optional correlation and causation IDs, redacted message payload and optional redacted metadata.

## Record model outcomes

Create a private directory writable by the sink, then add a sink to your workflow. Keep the subscription arguments in sync with the workflow declaration.

```toml
[[sinks]]
name = "audit"
path = "~/.local/share/emergent/primitives/bin/audit-sink"
args = [
    "--path", "/var/lib/emergent/events.jsonl",
    "-s", "llm.completed", "-s", "llm.error",
    "--redact-key", "text", "--redact-key", "arguments",
]
subscribes = ["llm.completed", "llm.error"]
```

The sink recursively replaces values with `[redacted]` when a key in a payload or metadata contains a matching substring, ignoring case. The defaults cover `password`, `passwd`, `secret`, `token`, `api_key`, `api-key`, `apikey`, `authorization`, `credential`, `private_key`, `private-key`, `privatekey` and `cookie`. Additional `--redact-key` arguments extend these defaults. This also hides counters such as `input_tokens`. Review event schemas before recording. Free text, scalar payloads and JSON inside strings can still contain secrets.

## Verify a stopped trail

Keep the JSONL file and its `.trail` identity file together. Stop the writer or use a consistent snapshot of both files. Run the following command without an engine connection.

```sh
audit-sink --path /var/lib/emergent/events.jsonl --verify
```

Success prints a JSON object with `trail_id`, `sequence`, `entries` and `hash`. A busy trail, missing file, invalid identity, incomplete line or broken chain produces a nonzero exit. Verification leaves both files unchanged.

The writer claims an exclusive advisory lock, checks every line against the sidecar identity before subscribing, then syncs each entry before consuming the next message. It exits on a write or verification failure. Preserve damaged files for investigation and restore a trusted pair before restarting. Avoid rotating or editing the files while the sink runs.

The chain checks the integrity of recorded events. Store trusted heads separately to detect tail removal or replacement of the entire chain. The hashes do not authenticate the sender or prove that every event reached the sink.
