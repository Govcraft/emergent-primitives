# mcp-handler

Discover tools or run one tool call per message on a trusted MCP server. The handler uses [acton-mcp](https://crates.io/crates/acton-mcp) and opens a fresh session for each accepted request. Set the server and allowlist at startup. An incoming message cannot supply a command, URL or credentials.

Use [mcp-source](../mcp-source/) for long-lived SEP-3415 subscriptions.
It can publish events, replay gaps and errors for a workflow to handle.

## Configure a server

For a local stdio server, use a trusted executable and pass each argument separately. The child inherits the handler's environment and permissions. Limit both to what the server needs.

```toml
[[handlers]]
name = "catalog"
path = "~/.local/share/emergent/primitives/bin/mcp-handler"
args = [
    "-s", "catalog.request",
    "--command", "/usr/local/bin/catalog-server", "--arg=--stdio",
    "--allow-tool", "lookup", "--timeout", "10000",
]
subscribes = ["catalog.request"]
publishes = ["mcp.completed", "mcp.error"]
```

For streamable HTTP, replace the command and its arguments with `"--url", "https://catalog.example.org/mcp", "--auth-token-env", "CATALOG_TOKEN"`. Supply the bearer token through that environment variable. Omit `--auth-token-env` for anonymous servers. Use HTTPS for remote services. The URL cannot include credentials, a query or a fragment.

Repeat `--allow-tool` for each permitted name. Matching is exact and case sensitive. Restrict who can publish to the input topic and enforce argument permissions on the server. The allowlist only controls tool names.

## Discover tools for llm-handler

Send an explicit discovery request to the input topic.

```json
{"operation":"list_tools","context":{"turn":3}}
```

The success event contains only allowed definitions from the server. Copy the `tools` array into an inference request alongside `prompt` or `messages`.

```json
{"tools":[{"name":"lookup","description":"Look up a value","input_schema":{"type":"object"}}],"context":{"turn":3}}
```

## Run one call

Forward one entry from `llm.completed.tool_calls` after checking it against your workflow's policy. You may include a separate `context` value. The handler sends only the name and object arguments to the server.

```json
{"id":"call_A","name":"lookup","arguments":{"key":"answer"},"context":{"turn":3}}
```

The success event preserves the model's call ID, tool name and context. It includes the MCP content blocks and any structured result.

```json
{"id":"call_A","name":"lookup","content":[{"type":"text","text":"42"}],"structured_content":{"value":42},"context":{"turn":3}}
```

For another model round, append the assistant's original call and then a tool message such as `{"role":"tool","tool_call_id":"call_A","content":"42"}` to your conversation. Treat returned content as untrusted data.

## Handle failures

The handler processes requests serially. The default deadline of 60000 milliseconds covers the handshake and operation. Calls are never retried automatically. If a deadline expires or delivery fails, verify the server's state before repeating a call that may have had side effects.

```json
{"id":"call_A","name":"lookup","context":{"turn":3},"error":{"kind":"timeout","message":"MCP deadline exceeded","retryable":false}}
```

Errors omit arguments and server diagnostics. The categories are `invalid_request`, `forbidden`, `connection`, `discovery`, `protocol`, `incomplete`, `tool` and `timeout`. Keep secrets out of IDs, names and context because those fields are echoed.

Use `--publish-as` and `--error-as` to change the default topics. The engine's `EMERGENT_PUBLISHES` overrides them in success and error order. Both outcomes preserve the incoming correlation ID and use the input message ID for causation.
