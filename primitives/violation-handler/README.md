# violation-handler

Subscribe only to trusted records of completed actions. Evaluate `forbid` rules against the facts at the time of the act. Emit one `violated` finding with every matching rule, or nothing if none match. The publisher supplies the evidence. This handler cannot verify an external effect or deduplicate repeated observations. A missed duty is detected by [obligation-handler](../obligation-handler/).

```toml
[[handlers]]
name = "violation"
path = "~/.local/share/emergent/primitives/bin/violation-handler"
args = ["-s", "action.observed", "--norms", "norms.json", "--publish-as", "prohibition.violated"]
subscribes = ["action.observed"]
publishes = ["prohibition.violated", "handler.error"]
```

Repeat `-s` for additional input topics and set `--error-as` to change the error topic. See the [rule file, payload and trust model](../assessment-common/).
