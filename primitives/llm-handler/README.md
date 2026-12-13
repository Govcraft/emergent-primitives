# llm-handler

Make one model request per valid event with [acton-llm](https://crates.io/crates/acton-llm).
The result contains text, tool proposals and usage. Subscribers decide
whether to run tools, retry, store history or send a follow-up request.

## Stream a local answer

Use Emergent 0.16, jq and a running Ollama server. The examples use Linux
marketplace paths. From the repository root, run the following commands.

```sh
ollama pull qwen3:4b-instruct
emergent marketplace install http-source exec-handler llm-handler sse-sink
emergent --config primitives/llm-handler/examples/emergent.toml
```

In another terminal, connect before submitting a prompt.

```sh
curl -N http://127.0.0.1:8788/events
```

Submit a request from a third terminal.

```sh
curl --json '{"prompt":"Reply with only the word EMERGENT.","context":{"run":"demo"}}' http://127.0.0.1:8787/ask
```

The [example](examples/emergent.toml) binds both endpoints to loopback.
HTTP 202 means the webhook accepted the request. Watch the SSE connection
for text frames and the final outcome. All connected clients receive every
response. Use synthetic inputs since the engine can persist events.

## Configure the model

```toml
[[handlers]]
name = "model"
path = "~/.local/share/emergent/primitives/bin/llm-handler"
args = ["-s", "llm.requested", "--model", "qwen3:4b-instruct"]
subscribes = ["llm.requested"]
publishes = ["llm.completed", "llm.error"]
```

Choose a provider at startup. Keep credentials in the handler environment.

| `--provider` | API root | Credential |
| --- | --- | --- |
| `ollama` (default) | `http://localhost:11434/v1` | None |
| `openai` | `https://api.openai.com/v1` | `OPENAI_API_KEY` |
| `anthropic` | `https://api.anthropic.com` | `ANTHROPIC_API_KEY` |
| `openai-compatible` | Supply `--base-url` including the API prefix | Optional `LLM_API_KEY` |

Only point `--base-url` at a trusted endpoint. Use HTTPS for remote
servers. The API root cannot contain credentials, query parameters or a
fragment. Set `--max-tokens` (4096), `--timeout` (120000 ms) and
`--max-concurrent` (1) to bound work. With concurrency above one, replies
can arrive out of order. Repeat `-s` to subscribe to multiple topics.

Declare outputs in order. The engine's `publishes` list takes precedence
over `--publish-as` and `--error-as`. To enable incremental text, add
`"--stream-as", "llm.tokens"` to the arguments and `"llm.tokens"` as the
third output. Use distinct topics that cannot feed this handler directly.

## Event contract

Supply either a nonblank `prompt` or a nonempty `messages` array.
The following request offers a tool to the model.

```json
{
  "messages": [
    {"role":"system","content":"Use the supplied tools."},
    {"role":"user","content":"What is the weather in Lima?"}
  ],
  "tools": [{
    "name":"weather",
    "description":"Weather by city",
    "input_schema":{"type":"object","properties":{"city":{"type":"string"}},"required":["city"]}
  }],
  "tool_choice":"auto",
  "sampling":{"temperature":0},
  "context":{"account":"demo"}
}
```

Roles are `system`, `user`, `assistant` and `tool`. For follow-up requests,
include prior assistant `tool_calls` and a matching `tool_call_id` on each
tool result. Send content as a string. Tool choice accepts `"auto"`,
`"any"`, `"none"` or `{"tool":"weather"}`. Sampling follows
`acton_llm::SamplingParams` and provider support varies. The handler keeps
`context` and any upstream `budget` metadata out of the provider request.

A typical `llm.completed` payload looks like this.

```json
{
  "provider":"ollama","model":"qwen3:4b-instruct","text":"",
  "stop_reason":"tool_use",
  "tool_calls":[{"id":"call_1","name":"weather","arguments":{"city":"Lima"}}],
  "usage":{"input_tokens":152,"output_tokens":20,"cache_read_tokens":1,"cache_creation_tokens":0},
  "context":{"account":"demo"}
}
```

Input tokens exclude cache hits. Unreported counters default to zero.
Handle `end_turn`, `max_tokens`, `stop_sequence` and `tool_use` separately.
Treat proposed arguments as untrusted. Each accepted call can be sent
individually to a tool handler after policy checks.

Failures on `llm.error` carry the model, provider, optional context and
an `error` object with `kind`, `message` and `retryable`. The optional
`retry_after_ms` and `status` fields reflect provider details when available.
For example, route `rate_limited` separately from `auth`, `invalid_request`
or `timeout`. A timeout can leave the provider's outcome unknown.
No automatic retry occurs.

Outcomes reference the request as their cause and preserve correlation.
An SDK stream opens only after validation. Its text chunks carry
`{"text":"..."}`. Match its ID to `stream_id` on the outcome. The stream
can be interrupted and a tool-only reply can have no text chunks. Use
the terminal event for tool calls and accounting.

## Try the metered tool workflow

Stop the streaming example, then run this [second workflow](examples/tools.toml)
from a fresh, private directory. The sandbox uses `/usr/bin/jq`.
The local stdio MCP fixture returns synthetic weather data.

```sh
emergent marketplace install budget-handler sandbox-handler mcp-handler audit-sink
config="$PWD/primitives/llm-handler/examples/tools.toml"
mkdir -m 700 demo
(\cd demo && emergent --config "$config")
```

Reconnect the SSE client and send a tool request.

```sh
curl --json '{"prompt":"Use the weather tool to check the current weather in Lima."}' http://127.0.0.1:8787/ask
```

Look for `budget.recorded` and `llm.completed`. When the model proposes a
single weather call, a selector sends it to a fixed jq validator in
`sandbox-handler`. Only the normalized city reaches the MCP tool.
The last event for that call is `mcp.completed` or an error. To exercise
a denial, set `--limit-usd` to `0.000001` before startup, then send a second
prompt after the first spend update. These illustrative rates do not
represent a real Ollama charge.

Stop the workflow before verifying its trail.

```sh
~/.local/share/emergent/primitives/bin/audit-sink --path demo/audit.jsonl --verify
```
