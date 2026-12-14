# cedar-handler

Evaluate one request against local Cedar policies, a human-readable schema and a JSON entity set. Supply the [assessment payload](../assessment-common/) with canonical entity IDs. Both principal and resource must be present in the entity set.

```toml
[[handlers]]
name = "access"
path = "~/.local/share/emergent/primitives/bin/cedar-handler"
args = ["-s", "action.proposed", "--policies", "access.cedar",
        "--schema", "access.cedarschema", "--entities", "entities.json"]
subscribes = ["action.proposed"]
publishes = ["authorization.granted", "authorization.denied", "handler.error"]
```

| Output | assessment.reason |
| --- | --- |
| `authorization.granted` | `permit` |
| `authorization.denied` | `forbid` for an applicable Cedar forbid policy |
| `authorization.denied` | `default_deny` when no policy authorizes the request |

Override topics with `--permit-as`, `--deny-as` and `--error-as`. Repeat `-s` for additional inputs. Determining policy IDs are sorted. Revision inputs are policies, schema, then entities.

The handler validates static policies strictly at startup and rejects templates. Bad requests and evaluation errors go to the error topic even if another policy allowed the request. Keep access decisions separate from normative rules. A default denial tells you nothing about whether a duty exists.
