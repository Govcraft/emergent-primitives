use clap::Parser;
use keyed_handler::{Action, Machine, Message, Output, Result, State};
use serde_json::{Value, json};

use super::Args;

fn args(mode: &[&str]) -> Result<Args> {
    Args::try_parse_from(
        [
            "join-handler",
            "-s",
            "shard.ok",
            "-s",
            "shard.failed",
            "--key",
            ".run",
            "--key",
            ".stage",
            "--timeout-ms",
            "100",
            "--publish-as",
            "stage.done",
            "--timeout-as",
            "stage.partial",
        ]
        .into_iter()
        .chain(mode.iter().copied()),
    )
    .map_err(|e| e.to_string().into())
}

const ARMED: &[&str] = &[
    "--arm-on",
    "stage.split",
    "--expect-items-field",
    ".ids",
    "--item-key",
    ".id",
    "--late-as",
    "stage.late",
    "--conflict-as",
    "stage.conflict",
    "--closed-ttl-ms",
    "10",
    "--changed-as",
    "stage.changed",
];

// Exercise the same serialized row boundary as the runtime. Keep the deadline
// separately so Keep and Remove transitions have observable consequences.
#[derive(Default)]
struct Slot {
    row: Option<Value>,
    deadline: Option<u64>,
}

impl Slot {
    fn apply(&mut self, args: &Args, action: Action<'_>, now: u64) -> Result<Vec<Output>> {
        let change = args.step(&json!(["run1", "compile"]), self.row.clone(), action, now)?;
        match change.state {
            State::Keep => {}
            State::Put(value, at) => {
                self.row = Some(value);
                self.deadline = at;
            }
            State::Remove => *self = Self::default(),
        }
        Ok(change.outputs)
    }

    fn send(&mut self, args: &Args, msg: &Message, now: u64) -> Result<Vec<Output>> {
        self.apply(args, Action::Input(msg), now)
    }
}

fn item(id: &str) -> Message {
    Message::new("shard.ok").with_payload(json!({"id": id}))
}

fn arm(ids: Value) -> Message {
    Message::new("stage.split").with_payload(json!({"ids": ids}))
}

#[test]
fn cli_requires_one_expectation_and_a_distinct_completion_route() -> Result<()> {
    for bad in [
        vec![],
        vec!["--expect", "0"],
        vec!["--expect", "2", "--expect-field", ".n"],
        vec!["--arm-on", "split", "--expect-items-field", ".ids"],
        vec!["--arm-on", "split", "--item-key", ".id"],
        vec!["--expect", "2", "--expect-items-field", ".ids"],
        vec!["--expect", "2", "--closed-ttl-ms", "0"],
    ] {
        assert!(args(&bad).is_err(), "{bad:?}");
    }
    let mut handler = args(ARMED)?;
    handler.validate()?;
    assert_eq!(
        handler.inputs(),
        ["shard.ok", "shard.failed", "stage.split"]
    );
    handler.timeout_as.clone_from(&handler.publish_as);
    assert!(handler.validate().is_err());
    for flag in ["--late-as", "--changed-as", "--conflict-as", "--error-as"] {
        assert!(
            args(&["--expect", "1", flag, "stage.done"])?
                .validate()
                .is_err()
        );
    }
    Ok(())
}

#[test]
fn counted_join_dedupes_delivery_ids_and_retains_closed_keys() -> Result<()> {
    let handler = args(&["--expect", "2"])?;
    let mut slot = Slot::default();
    let first = item("a");
    assert!(slot.send(&handler, &first, 0)?.is_empty());
    assert!(slot.send(&handler, &first, 40)?.is_empty());
    assert_eq!(slot.deadline, Some(100));
    let second = Message::new("shard.failed").with_payload(json!({"id":"b"}));
    let out = slot.send(&handler, &second, 45)?;
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].topic, "stage.done");
    assert_eq!(out[0].trigger.id(), second.id());
    assert_eq!(
        out[0].details,
        json!({
            "key": ["run1", "compile"], "expected": 2, "received": 2,
            "timed_out": false, "results": [{"id":"a"}, {"id":"b"}],
        })
    );
    assert_eq!(slot.deadline, Some(145));
    let late = slot.send(&handler, &first, 55)?;
    assert_eq!(late[0].topic, "handler.error");
    assert_eq!(late[0].details["reason"], "closed");
    assert_eq!(slot.deadline, Some(145));
    assert!(
        slot.apply(&handler, Action::Due { missed: false }, 145)?
            .is_empty()
    );
    assert!(slot.row.is_none());
    assert!(slot.send(&handler, &first, 146)?.is_empty());
    assert_eq!(slot.deadline, Some(246));
    Ok(())
}

#[test]
fn inconsistent_counts_cannot_shrink_or_expand_a_join() -> Result<()> {
    let handler = args(&["--expect-field", ".n", "--item-key", ".id"])?;
    let mut slot = Slot::default();
    let counted =
        |id: &str, n: Value| Message::new("shard.ok").with_payload(json!({"id":id,"n":n}));
    for bad in [json!(0), json!(-1), json!(1.5), json!("2"), Value::Null] {
        assert!(slot.send(&handler, &counted("a", bad), 1).is_err());
        assert!(slot.row.is_none());
    }
    slot.send(&handler, &counted("a", json!(2)), 2)?;
    for n in [1, 3] {
        let out = slot.send(&handler, &counted("b", json!(n)), 3)?;
        assert_eq!(out[0].topic, "handler.error");
        assert_eq!(out[0].details["reason"], "different_count");
    }
    assert!(slot.send(&handler, &counted("a", json!(2)), 4)?.is_empty());
    assert_eq!(slot.deadline, Some(102));
    let out = slot.send(&handler, &counted("b", json!(2)), 5)?;
    assert_eq!(out[0].topic, "stage.done");
    assert_eq!(out[0].details["received"], 2);
    Ok(())
}

#[test]
fn arm_filters_early_items_and_starts_a_fresh_deadline() -> Result<()> {
    let handler = args(ARMED)?;
    let mut slot = Slot::default();
    let rogue = item("z");
    let buffered = slot.send(&handler, &rogue, 0)?;
    assert_eq!(buffered[0].topic, "stage.changed");
    assert_eq!(buffered[0].details["event"], "buffered");
    slot.send(&handler, &item("b"), 5)?;
    assert!(slot.send(&handler, &item("b"), 6)?.is_empty());
    assert_eq!(slot.deadline, Some(100));
    let accepted = slot.send(&handler, &arm(json!(["a", "b"])), 90)?;
    assert_eq!(accepted.len(), 2);
    assert_eq!(accepted[0].topic, "stage.conflict");
    assert_eq!(accepted[0].trigger.id(), rogue.id());
    assert_eq!(accepted[1].details["event"], "armed");
    assert_eq!(accepted[1].details["received"], 1);
    assert!(slot.send(&handler, &arm(json!(["b", "a"])), 91)?.is_empty());
    let conflict = slot.send(&handler, &arm(json!(["b"])), 92)?;
    assert_eq!(conflict[0].details["reason"], "different_set");
    let unexpected = slot.send(&handler, &item("z"), 93)?;
    assert_eq!(unexpected[0].topic, "stage.conflict");
    assert!(slot.send(&handler, &item("b"), 94)?.is_empty());
    assert_eq!(slot.deadline, Some(190));
    let out = slot.send(&handler, &item("a"), 101)?;
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].topic, "stage.done");
    assert_eq!(out[0].details["results"], json!([{"id":"b"}, {"id":"a"}]));
    assert_eq!(out[0].details["missing"], json!([]));
    assert_eq!(slot.deadline, Some(111));
    Ok(())
}

#[test]
fn fully_buffered_or_empty_set_finishes_on_arm() -> Result<()> {
    let handler = args(ARMED)?;
    for ids in [vec!["a", "b"], vec![]] {
        let mut slot = Slot::default();
        for id in &ids {
            slot.send(&handler, &item(id), 0)?;
        }
        let declaration = arm(json!(ids));
        let out = slot.send(&handler, &declaration, 1)?;
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].topic, "stage.done");
        assert_eq!(out[0].trigger.id(), declaration.id());
        assert_eq!(out[0].details["received"], ids.len());
    }
    Ok(())
}

#[test]
fn overdue_join_only_publishes_a_partial_and_routes_late_items() -> Result<()> {
    let handler = args(ARMED)?;
    let mut slot = Slot::default();
    let declaration = arm(json!(["a", "b", "c"]));
    slot.send(&handler, &declaration, 20)?;
    let received = slot.send(&handler, &item("b"), 25)?;
    assert_eq!(received[0].details["event"], "received");
    let out = slot.apply(&handler, Action::Due { missed: true }, 140)?;
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].topic, "stage.partial");
    assert_eq!(out[0].trigger.id(), declaration.id());
    assert_eq!(
        out[0].details,
        json!({
            "key": ["run1", "compile"], "expected": 3, "received": 1,
            "results": [{"id": "b"}], "missing": ["a", "c"], "timed_out": true, "late": true,
        })
    );
    let late = slot.send(&handler, &item("c"), 145)?;
    assert_eq!(late[0].topic, "stage.late");
    assert_eq!(slot.deadline, Some(150));
    Ok(())
}

#[test]
fn malformed_declaration_or_item_preserves_pending_results_until_expiry() -> Result<()> {
    let handler = args(ARMED)?;
    let mut slot = Slot::default();
    for payload in [
        json!({}),
        json!({"id":null}),
        json!({"id":[]}),
        json!({"id":{}}),
    ] {
        assert!(
            slot.send(&handler, &Message::new("shard.ok").with_payload(payload), 0)
                .is_err()
        );
        assert!(slot.row.is_none());
    }
    let early = item("a");
    slot.send(&handler, &early, 0)?;
    for bad in [json!("x"), json!(["a", "a"]), json!([null]), json!([{}])] {
        assert!(slot.send(&handler, &arm(bad), 10).is_err());
    }
    let out = slot.apply(&handler, Action::Due { missed: false }, 100)?;
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].topic, "stage.conflict");
    assert_eq!(out[0].details["reason"], "missing_arm");
    assert_eq!(out[0].trigger.id(), early.id());
    assert!(slot.row.is_none());
    Ok(())
}

#[test]
fn incompatible_expectations_have_distinct_storage_schemas() -> Result<()> {
    let fixed = args(&["--expect", "2"])?.state_schema();
    for mode in [
        &["--expect", "3"][..],
        &["--expect", "2", "--item-key", ".shard"],
        &["--expect-field", ".total"],
        ARMED,
    ] {
        assert_ne!(args(mode)?.state_schema(), fixed);
    }
    Ok(())
}

#[test]
fn count_timeout_uses_the_first_item_and_never_claims_missing_ids() -> Result<()> {
    let handler = args(&["--expect", "3", "--closed-ttl-ms", "18446744073709551615"])?;
    let mut slot = Slot::default();
    let first = item("a");
    slot.send(&handler, &first, 5)?;
    slot.send(&handler, &item("b"), 99)?;
    let partial = slot.apply(&handler, Action::Due { missed: false }, 105)?;
    assert_eq!(partial.len(), 1);
    assert_eq!(partial[0].topic, "stage.partial");
    assert_eq!(partial[0].trigger.id(), first.id());
    assert_eq!(partial[0].details["received"], 2);
    assert_eq!(partial[0].details["timed_out"], true);
    assert!(partial[0].details.get("missing").is_none());
    assert_eq!(slot.deadline, Some(u64::MAX));
    Ok(())
}
