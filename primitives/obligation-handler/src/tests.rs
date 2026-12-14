use super::*;
use keyed_handler::State;

fn args() -> Result<Args> {
    Args::parse_from([
        "test",
        "--key",
        ".case",
        "--open-on",
        "assigned",
        "--fulfill-on",
        "observed",
        "--release-on",
        "waived",
        "--check-on",
        "proposed",
        "--within-ms",
        "50",
    ])
    .scoped()
}

fn msg(topic: &str) -> Message {
    Message::new(topic)
        .with_payload(json!({"case":1,"principal":"editor","action":"publish","resource":"daily"}))
}

fn opened(a: &Args) -> Result<Value> {
    let opening = msg("assigned");
    let change = a.step(&Value::Null, None, Action::Input(&opening), 100)?;
    assert_eq!(change.outputs[0].topic, "obligation.opened");
    assert_eq!(change.outputs[0].details["opened_by"], json!(opening.id()));
    let State::Put(value, Some(150)) = change.state else {
        return Err("expected deadline".into());
    };
    Ok(value)
}

#[test]
fn checks_are_scoped_read_only_and_do_not_create_duties() -> Result<()> {
    let a = args()?;
    assert_eq!(
        a.common.key.iter().map(|p| p.source()).collect::<Vec<_>>(),
        [".case", ".principal", ".action", ".resource"]
    );
    for (duty, verdict) in [(None, "no_match"), (Some(opened(&a)?), "required")] {
        let check = a.step(&Value::Null, duty, Action::Input(&msg("proposed")), 120)?;
        assert_eq!(check.state, State::Keep);
        assert_eq!(check.outputs[0].details["verdict"], verdict);
    }
    assert!(a.input(None, &msg("observed"), 120).is_err());
    assert!(a.input(None, &msg("waived"), 120).is_err());
    Ok(())
}

#[test]
fn completion_or_release_cancels_deadline_and_closes_key() -> Result<()> {
    let a = args()?;
    for (topic, expected) in [
        ("observed", "obligation.fulfilled"),
        ("waived", "obligation.released"),
    ] {
        let change = a.step(
            &Value::Null,
            Some(opened(&a)?),
            Action::Input(&msg(topic)),
            149,
        )?;
        assert_eq!(change.outputs[0].topic, expected);
        let State::Put(value, None) = change.state else {
            return Err("unexpected deadline".into());
        };
        for input in ["observed", "waived", "assigned"] {
            assert!(
                a.step(
                    &Value::Null,
                    Some(value.clone()),
                    Action::Input(&msg(input)),
                    151
                )
                .is_err()
            );
        }
    }
    Ok(())
}

#[test]
fn overdue_on_restart_and_late_completion_preserve_the_original_deadline() -> Result<()> {
    let a = args()?;
    let state = opened(&a)?;
    assert!(
        a.step(
            &Value::Null,
            Some(state.clone()),
            Action::Due { missed: false },
            149
        )
        .is_err()
    );
    for (now, missed) in [(150, false), (161, true)] {
        let expiry = a.step(
            &Value::Null,
            Some(state.clone()),
            Action::Due { missed },
            now,
        )?;
        assert_eq!(expiry.outputs[0].topic, "obligation.violated");
        assert_eq!(expiry.outputs[0].details["on_restart"], missed);
        let State::Put(value, None) = expiry.state else {
            return Err("deadline still armed".into());
        };
        assert!(
            a.step(
                &Value::Null,
                Some(value.clone()),
                Action::Due { missed },
                170
            )
            .is_err()
        );
        let late = a.step(
            &Value::Null,
            Some(value),
            Action::Input(&msg("observed")),
            180,
        )?;
        assert_eq!(late.outputs[0].topic, "obligation.late");
        assert_eq!(late.outputs[0].details["due_ms"], 150);
        assert_eq!(
            late.outputs[0].details["opened_by"],
            expiry.outputs[0].details["opened_by"]
        );
    }
    Ok(())
}

#[test]
fn errors_on_bad_scope_duplicate_opening_or_overflow() -> Result<()> {
    let a = args()?;
    let mut bad = msg("assigned");
    bad.payload["principal"] = json!(42);
    assert!(a.input(None, &bad, 0).is_err());
    assert!(a.input(None, &msg("assigned"), u64::MAX).is_err());
    assert!(
        a.step(
            &Value::Null,
            Some(opened(&a)?),
            Action::Input(&msg("assigned")),
            101
        )
        .is_err()
    );
    Ok(())
}
