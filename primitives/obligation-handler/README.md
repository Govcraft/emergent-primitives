# obligation-handler

Track one duty per business key, principal, action and resource. Each instance owns a SQLite database and a fixed deadline interval.

```toml
[[handlers]]
name = "publication-duty"
path = "~/.local/share/emergent/primitives/bin/obligation-handler"
args = ["--key", ".case", "--state", "./publication.db", "--within-ms", "3000",
        "--open-on", "duty.assigned", "--check-on", "action.proposed",
        "--fulfill-on", "action.observed", "--release-on", "duty.waived"]
subscribes = ["duty.assigned", "action.proposed", "action.observed", "duty.waived"]
publishes = ["obligation.opened", "obligation.assessed", "obligation.fulfilled",
             "obligation.violated", "obligation.late", "obligation.released", "handler.error"]
```

Use the [assessment payload](../assessment-common/). Repeat `--key` to build a composite key. Scope fields are added automatically. Use only authoritative events for assignment, completion and waiver. A proposal or an authorization decision cannot fulfill the duty in this configuration.

| Trigger | Output | Verdict |
| --- | --- | --- |
| First assignment | `obligation.opened` | `required` |
| Optional status check | `obligation.assessed` | Stored status or `no_match` |
| Evidence before deadline | `obligation.fulfilled` | `fulfilled` |
| Optional waiver before deadline | `obligation.released` | `released` |
| Deadline reached while required | `obligation.violated` | `overdue` |
| First evidence after deadline | `obligation.late` | `late` |

Time is measured at processing. The clock starts when the handler opens the duty. Deadlines run before inputs at the same millisecond. `assessment` includes the key, opening message ID, absolute deadline and evaluation time in Unix milliseconds. Overdue events include `on_restart`. Late completion preserves the original missed-deadline event. A subscriber can open another duty in response.

Each committed input ID has a permanent receipt. A new assignment for an existing duty, an unmatched completion or an invalid transition goes to `handler.error`. Closed records and receipts are retained indefinitely. Plan storage accordingly and use fresh keys for new duties. See [state and delivery](../keyed-handler/) for restart, outbox and replay semantics.
