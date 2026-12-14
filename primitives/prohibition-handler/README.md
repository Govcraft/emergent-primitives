# prohibition-handler

Report all matching `forbid` rules. `forbidden` identifies an applicable prohibition on a proposal. `no_match` grants no permission. Use [violation-handler](../violation-handler/) for evidence of actual conduct.

```toml
[[handlers]]
name = "prohibition"
path = "~/.local/share/emergent/primitives/bin/prohibition-handler"
args = ["-s", "action.proposed", "--norms", "norms.json", "--publish-as", "prohibition.assessed"]
subscribes = ["action.proposed"]
publishes = ["prohibition.assessed", "handler.error"]
```

Repeat `-s` for additional input topics and set `--error-as` to change the error topic. See the [rule file, payload and trust model](../assessment-common/).
