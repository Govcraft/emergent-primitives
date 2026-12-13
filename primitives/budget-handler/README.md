# budget-handler

Check a spending cap before dispatch and price completed inferences with
[acton-inference-accounting](https://crates.io/crates/acton-inference-accounting).
Each instance prices one provider and model. Each key has its own ledger.

```toml
[[handlers]]
name = "account"
path = "~/.local/share/emergent/primitives/bin/budget-handler"
args = ["--key", ".context.account", "--provider", "ollama",
        "--model", "qwen3:4b-instruct", "--limit-usd", "1",
        "--input-per-mtok", "1", "--output-per-mtok", "2"]
subscribes = ["budget.requested", "llm.completed"]
publishes = ["llm.requested", "budget.denied", "budget.recorded", "handler.error"]
```

These are sample prices in USD per million tokens. Set both rates to zero
for a free model. Cache reads and writes each default to the input rate.
Set `--cache-read-per-mtok` and `--cache-creation-per-mtok` to change them.

Send a normal inference request on `budget.requested` with the key in
`context`, for example `{"prompt":"Hello","context":{"account":"A"}}`.
Assign the account in a trusted upstream handler. A caller that controls
the key can start a new ledger. Repeat `--key` for composite keys, such
as an account and billing month. Connect the corresponding `llm-handler`
to `llm.requested` and route every completion back to this instance.

| Input | Outcome |
| --- | --- |
| Request below the cap | Forward on `llm.requested` with `budget.event` set to `allowed`. |
| Request at or above the cap, or with incomplete accounting | Publish `budget.denied` and skip inference. |
| Completion with matching model, provider and usage | Accumulate all four token counters and publish `budget.recorded`. |
| Missing key or invalid usage | Publish `handler.error`. Missing, zeroed or mismatched usage marks the identified ledger incomplete and blocks further admissions for that key. |

Every output preserves the input payload and replaces the `budget` field.
It includes the composite key and event. Decisions and spend updates report
`spent_microusd`, `limit_microusd` and `incomplete`. Each update adds
`cost_microusd` and two booleans for new crossings. `warning` defaults to
80% (set `--warn-at 0` to disable) and `exceeded` marks reaching the cap.
The handler sums tokens before pricing so small charges accumulate.

**Concurrent and in-flight requests can exceed the cap.** Admission uses
reported spend and reserves no funds. Provider charges on failed requests
and lost completions are invisible. Reconcile incomplete accounts with the
provider before supplying a corrected ledger or starting a new period.

The default SQLite file is under the engine's user state directory.
Use `--state` for an explicit path. State, input message IDs and queued
outputs commit together. Replaying the same ID cannot charge it twice.
IDs persist for the life of the ledger. Archive a stopped database between
billing periods to bound growth. Changing the provider, model, rates or key
paths requires a new ledger. Changing the cap preserves recorded spend.

See [the complete workflow](../llm-handler/examples/tools.toml) and
[how to run it](../llm-handler/README.md#try-the-metered-tool-workflow).
