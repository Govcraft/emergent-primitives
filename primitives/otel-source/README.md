# otel-source

Receive [OpenTelemetry exports over HTTP](https://opentelemetry.io/docs/specs/otlp/)
and publish one Emergent message per log record, span or metric point. Use
it to detect a burst of failures or correlate a tool result with an
independent receipt. Use a collector if you need full-fidelity telemetry,
remote ingestion, persistent buffering or gRPC.

## Configure a receiver

Install with `emergent marketplace install otel-source`. The default listener
is `127.0.0.1:4318`. The source accepts only loopback IP addresses. Put
a random secret in `AGENT_OTLP_TOKEN` in the engine environment and give
the same secret to the exporter. This example selects four record
attributes and one resource attribute.

```toml
[[sources]]
name = "telemetry"
path = "~/.local/share/emergent/primitives/bin/otel-source"
args = [
    "--bearer-token-env", "AGENT_OTLP_TOKEN",
    "--attribute", "event.name", "--attribute", "tool_name",
    "--attribute", "tool_use_id", "--attribute", "success",
    "--resource-attribute", "service.name",
]
publishes = ["otel.log", "otel.span", "otel.metric"]
```

- Set `--host` and `--port` to change the listener. When `--bearer-token-env`
  is present, an absent, empty or invalid secret prevents startup. Use
  visible ASCII with no spaces. Without this flag any local process that
  can reach the port may submit data.
- Specify `--log-as`, `--span-as` and `--metric-as` to rename outputs.
  Declare exactly the three resulting topics in any order. They must be
  distinct application topics. Exporters cannot choose destinations or
  set Emergent message IDs, correlation IDs or publisher identity.
- Repeat `--attribute` or `--resource-attribute` to select exact keys.
  Each list defaults to empty and accepts up to 32 keys. Only strings,
  booleans, integers and finite floating-point values pass through.
  Arrays, maps and binary values are skipped. No wildcards.

## Send events from Claude Code

In the environment for a new [Claude Code session](https://code.claude.com/docs/en/monitoring-usage),
set the following after supplying the token. Choose `http/json` for OTLP
JSON or `http/protobuf` for Protobuf.

```sh
export CLAUDE_CODE_ENABLE_TELEMETRY=1
export OTEL_LOGS_EXPORTER=otlp
export OTEL_METRICS_EXPORTER=otlp
export OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf
export OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318
export OTEL_EXPORTER_OTLP_HEADERS="Authorization=Bearer $AGENT_OTLP_TOKEN"
```

Use a literal space after `Bearer` with Claude Code. Leave prompt, response
and tool detail logging off. The source receives the submitted record
before selecting fields. The [agent events walkthrough](https://github.com/Govcraft/emergent/blob/main/docs/primitives/agent-events.md)
includes a local test with synthetic records and no model call.

For Claude Code tool results, check `.name == "tool_result"` and read
`.attributes.tool_name`, `.attributes.tool_use_id` and `.attributes.success`.
Some exporters send `"false"` as a string. Compare explicitly. A reported
success cannot prove a reply reached its recipient. Join a tool call to
a trusted receipt for the same case before closing a duty.

## What reaches the workflow

Send `POST` with `application/json` or `application/x-protobuf`. The receiver
accepts identity and gzip encoding. All three payloads include `name`,
`attributes`, `resource_attributes` and `time_unix_nano`. Times are decimal
strings in nanoseconds, with `"0"` for an absent time. OpenTelemetry IDs are
hex strings. Missing optional IDs are null.

| Endpoint | Default topic | Other fields and behavior |
| --- | --- | --- |
| `/v1/logs` | `otel.log` | `observed_time_unix_nano`, `severity_number`, `trace_id` and `span_id`. The name is native `eventName`, then the explicitly selected `event.name`, otherwise null. |
| `/v1/traces` | `otel.span` | `time_unix_nano` is the start. Also includes `end_time_unix_nano`, `trace_id`, `span_id`, `parent_span_id`, `kind` and `status_code`. |
| `/v1/metrics` | `otel.metric` | `kind`, `unit`, `flags` and `start_time_unix_nano`. Gauges and sums include `value`. Histograms, exponential histograms and summaries carry aggregate counts and sums. |

The source omits log bodies, span status text, span events and links,
exemplars, histogram buckets and summary quantiles. **Treat even names,
units and selected fields as untrusted.** They may carry sensitive text.
Restrict downstream access and retention. Expose only reviewed, derived
events through [mcp-server](../mcp-server/).

## Limits and delivery

The receiver handles up to four exports concurrently. Each request has
a 5-second body deadline, 1 MiB limit before and after decompression,
512 records or points, 4 MiB of projected JSON and a 1024-byte limit per
name, unit or selected string. Validation finishes before publishing.

Within one export, the source waits for each broker acknowledgement in
order with an 8-second batch deadline. A successful HTTP 200 response
may contain OTLP `partialSuccess` with the unacknowledged count if
delivery stopped partway through. Inspect that response. Retrying the
entire batch can duplicate earlier messages. An acknowledgement confirms
a broker reply only. A timeout can leave the last result uncertain.

| HTTP status | Meaning |
| --- | --- |
| 400, 413, 415 | Invalid export, size limit or unsupported encoding |
| 401 | Required bearer token missing or invalid |
| 404, 405 | Unknown endpoint or wrong HTTP method |
| 408 | Body deadline expired |
| 429, 503 | Receiver busy or no confirmed publication. Respect `Retry-After` and deduplicate at the consumer. |
