# permission-handler

Report all matching `permit` rules. `permitted` means at least one explicit permission applies. `no_match` leaves the question open. A prohibition may also apply.

```toml
[[handlers]]
name = "permission"
path = "~/.local/share/emergent/primitives/bin/permission-handler"
args = ["-s", "action.proposed", "--norms", "norms.json", "--publish-as", "permission.assessed"]
subscribes = ["action.proposed"]
publishes = ["permission.assessed", "handler.error"]
```

Repeat `-s` for additional input topics and set `--error-as` to change the error topic. See the [rule file, payload and trust model](../assessment-common/).
