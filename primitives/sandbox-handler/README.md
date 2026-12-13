# sandbox-handler

Bind one tool name to one trusted executable and fixed arguments. Route a single
entry from `llm.completed.tool_calls` to this handler after authorizing the call.
The handler starts a fresh Acton sandbox per accepted event and processes one
call at a time.

```sh
sandbox-handler -s tools.echo --tool echo -- /bin/cat
```

Send this payload on `tools.echo`.

```json
{"id":"call_1","name":"echo","arguments":{"text":"hello"},"context":{"step":2}}
```

The executable reads only `{"text":"hello"}` followed by a newline on stdin. It
must exit successfully and return one JSON value on stdout. The example publishes
the following payload on `sandbox.completed`.

```json
{"id":"call_1","name":"echo","result":{"text":"hello"},"context":{"step":2}}
```

The call ID must be a nonblank string. The name must match exactly and arguments
must be a JSON object. The only optional field is `context`. The handler rejects
unknown fields and never expands input into command arguments or environment
variables. It copies the incoming correlation ID and sets the triggering message
as the cause.

## Routing and limits

- Repeat `--subscribe` (`-s`) for additional input topics. Set `--publish-as` and
  `--error-as` (`-e`) to override the defaults. The first two entries in
  `EMERGENT_PUBLISHES` take precedence in that order. Output topics must be
  distinct and must stay outside the subscription patterns.
- `--timeout` (`-t`) defaults to 30000 milliseconds. Acton kills the child's
  process group when the deadline expires. Shutdown waits for the active call.
- `--max-output-bytes` accepts 1 through 1048576 and defaults to 1048576.
  Whitespace counts toward the limit. Excess output fails the call.
- Failures publish on `sandbox.error` with the configured name, incoming string
  ID and optional context, plus an `error` object containing `kind`, `message`
  and `retryable` (always false). Kinds are `invalid_request`, `unknown_tool`,
  `timeout`, `output_limit`, `invalid_output`, `tool_failed` and `sandbox`.
  Diagnostics exclude arguments, stdout, stderr and raw system errors.
  Keep secrets out of IDs, context and successful results.

## Trust boundary

Use an absolute path after `--`. Protect the executable and its installation
directory from writes by untrusted users. Choose a tool that validates its own
input, terminates its children and treats stdin as data. Never connect a shell
or interpreter that executes its stdin. The handler supplies only `TMPDIR=.`
in the tool environment and runs it in a fresh temporary directory. It discards
stderr.

On Linux, the handler requests enforced Landlock and seccomp from
`acton-sandbox`. Failure to apply the policy rejects execution. The policy
allows system locations including `/usr`, `/bin`, `/etc` and `/proc` for reads,
selected devices and the temporary directory for writes, and blocks selected
privileged syscalls. Install tools under a permitted system location.
On macOS these Linux protections are absent and ordinary filesystem permissions
apply. Acton sets per-process limits of 30 CPU seconds and 128 MiB per file.
The 256 MiB memory limit covers virtual address space on Linux and is a
best-effort data limit on macOS.

Network access remains possible. These limits do not isolate hostile programs,
prevent detached descendants or bound aggregate resource use. Use a dedicated
unprivileged account and separate network controls where needed.
