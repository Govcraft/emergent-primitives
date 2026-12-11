use super::*;
use keyed_handler::Result;
use keyed_handler::State;

fn args(extra: &[&str]) -> Result<Args> {
    Args::try_parse_from(
        [
            "once-handler",
            "-s",
            "stage.ready",
            "--key",
            ".run",
            "--publish-as",
            "stage.first",
        ]
        .into_iter()
        .chain(extra.iter().copied()),
    )
    .map_err(|e| e.to_string().into())
}

fn input(topic: &str) -> Message {
    Message::new(topic).with_payload(json!({"run": 7}))
}

#[test]
fn validates_window_and_capacity() -> Result<()> {
    assert!(args(&[]).is_err());
    assert!(args(&["--ttl-ms", "0", "--max-keys", "0"]).is_err());
    let cli = args(&[
        "--ttl-ms",
        "0",
        "--max-keys",
        "4",
        "-s",
        "stage.retried",
        "--forget-on",
        "stage.failed",
    ])?;
    assert_eq!(cli.max_keys(), Some(4));
    assert_eq!(
        cli.inputs(),
        ["stage.ready", "stage.retried", "stage.failed"]
    );
    Ok(())
}

#[test]
fn duplicate_touches_recency_but_expiry_stays_anchored_to_first() -> Result<()> {
    let cli = args(&[
        "--ttl-ms",
        "25",
        "--duplicate-as",
        "stage.duplicate",
        "--changed-as",
        "stage.changed",
    ])?;
    let first = input("stage.ready");
    let key = json!([7]);
    let initial = cli.step(&key, None, Action::Input(&first), 100)?;
    assert_eq!(initial.outputs.len(), 1);
    assert_eq!(initial.outputs[0].topic, "stage.first");
    assert_eq!(
        initial.outputs[0].details,
        json!({
            "event":"first", "key":[7], "first_at_ms":100, "expires_at_ms":125
        })
    );
    let State::Put(state, Some(125)) = initial.state else {
        return Err("expected a window ending at 125".into());
    };
    let second = input("stage.ready");
    let repeated = cli.step(&key, Some(state), Action::Input(&second), 124)?;
    assert_eq!(repeated.outputs.len(), 1);
    assert_eq!(repeated.outputs[0].topic, "stage.duplicate");
    assert_eq!(repeated.outputs[0].trigger.id, second.id);
    assert_eq!(repeated.outputs[0].details["first_at_ms"], 100);
    let State::Put(state, Some(125)) = repeated.state else {
        return Err("duplicate moved expiry".into());
    };
    let expiry = cli.step(&key, Some(state), Action::Due { missed: true }, 140)?;
    assert!(matches!(expiry.state, State::Remove));
    assert_eq!(expiry.outputs[0].details["event"], "expired");
    assert_eq!(expiry.outputs[0].trigger.id, first.id);
    Ok(())
}

#[test]
fn zero_ttl_silently_remembers_until_explicit_forget() -> Result<()> {
    let cli = args(&[
        "--ttl-ms",
        "0",
        "--forget-on",
        "stage.failed",
        "--changed-as",
        "stage.changed",
    ])?;
    let key = json!([7]);
    let candidate = input("stage.ready");
    let failure = input("stage.failed");
    let unknown = cli.step(&key, None, Action::Input(&failure), 1)?;
    assert!(matches!(unknown.state, State::Keep));
    assert!(unknown.outputs.is_empty());
    let initial = cli.step(&key, None, Action::Input(&candidate), 2)?;
    let State::Put(state, None) = initial.state else {
        return Err("unexpected deadline".into());
    };
    let duplicate = cli.step(&key, Some(state), Action::Input(&candidate), 1_000_000)?;
    assert!(duplicate.outputs.is_empty());
    let State::Put(state, None) = duplicate.state else {
        return Err("duplicate scheduled a deadline".into());
    };
    let forgotten = cli.step(&key, Some(state), Action::Input(&failure), 1_000_001)?;
    assert!(matches!(forgotten.state, State::Remove));
    assert_eq!(forgotten.outputs[0].details["event"], "forgotten");
    assert_eq!(forgotten.outputs[0].trigger.id, failure.id);
    let retry = cli.step(&key, None, Action::Input(&candidate), 1_000_002)?;
    assert_eq!(retry.outputs[0].topic, "stage.first");
    Ok(())
}

#[test]
fn invalid_expiry_cannot_turn_into_a_permanent_guard() -> Result<()> {
    let cli = args(&["--ttl-ms", "18446744073709551615"])?;
    assert!(
        cli.step(&json!([7]), None, Action::Input(&input("stage.ready")), 1)
            .is_err()
    );
    Ok(())
}

#[test]
fn duplicate_or_error_cannot_masquerade_as_first() -> Result<()> {
    for flag in ["--duplicate-as", "--error-as", "--changed-as"] {
        let cli = args(&["--ttl-ms", "10", flag, "stage.first"])?;
        assert!(cli.validate().is_err());
    }
    Ok(())
}
