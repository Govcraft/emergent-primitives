# Independent assessments

An editor can have publishing access, an assignment to publish, and a temporary embargo on the same report. Keep each answer so the workflow can explain its decision.

| Subscriber | Question | Result |
| --- | --- | --- |
| [cedar-handler](../cedar-handler/) | Does the access policy authorize this request? | `granted` or `denied` |
| [permission-handler](../permission-handler/) | Which rules expressly permit it? | `permitted` or `no_match` |
| [prohibition-handler](../prohibition-handler/) | Which rules forbid it? | `forbidden` or `no_match` |
| [obligation-handler](../obligation-handler/) | Is there a duty to do it? | Current status and any deadline |
| [violation-handler](../violation-handler/) | Did an observed act breach a prohibition? | `violated` on a match, otherwise silence |

## Message contract

```json
{
  "case": "daily-1",
  "principal": "Agent::\"editor\"",
  "action": "Action::\"publish\"",
  "resource": "Report::\"daily\"",
  "context": {"embargo": true}
}
```

Use nonempty, trimmed strings for the three scope fields. The Cedar handler requires canonical Cedar entity IDs. Other handlers compare scope strings exactly. The optional `context` object supplies facts. The example uses `case` as the business key. Allocate a fresh key per attempt when joining results.

A result copies the payload, replaces `assessment`, preserves correlation and sets causation to the input ID. The assessment identifies its `kind`, `verdict` and `source` message ID. Stateless decisions include matched `rules` and a `revision` hash of the loaded configuration. The hash covers each file's big-endian 64-bit byte length followed by its bytes. Archive the files to reproduce a decision. Restart to load changes.

Declare all topics, including `handler.error` (or the configured `--error-as`). Use exact topics and separate inputs from outputs. Invalid requests go to the error topic. Invalid configuration stops startup.

## Rule file

```json
[
  {"name":"editorial-mandate", "effect":"permit", "principal":"Agent::\"editor\"", "action":"Action::\"publish\"", "resource":"Report::\"daily\""},
  {"name":"publication-embargo", "effect":"forbid", "principal":"Agent::\"editor\"", "action":"Action::\"publish\"", "resource":"Report::\"daily\"", "when":{"embargo":true}}
]
```

Rules have unique names, exact scope and an optional `when` object. All listed facts must equal the corresponding top-level context values. Use strings, booleans or signed 64-bit integers. A missing fact or type mismatch in a relevant rule produces an error. Each handler evaluates its own effect and reports every matching rule in file order. There is no implicit priority.

## Composition and trust

Use trusted publishers for identity, facts, duty changes and observations. Keep these separate from model output. Topic names and message IDs alone cannot authenticate an actor. A model can propose an action. A trusted adapter must establish its scope and confirm any effect.

Join only results belonging to the same proposal. An explicit set of expected kinds and a timeout route incomplete decisions separately. A complete join means every check replied, including possible denials. Let the workflow decide which findings authorize dispatch. Recheck time-sensitive facts at execution. Route observations independently to breach detection and duty fulfillment.

The library provides the stateless message boundary and the rule matcher. The [durable runtime](../keyed-handler/) owns obligation state.
