use super::*;
use keyed_handler::Result;
use keyed_handler::State;

fn args(extra: &[&str]) -> Result<Args> {
    Args::try_parse_from(
        [
            "timer-handler",
            "--arm-on",
            "shard.opened",
            "--reset-on",
            "shard.progress",
            "--cancel-on",
            "shard.finished",
            "--key",
            ".run",
            "--key",
            ".shard",
            "--publish-as",
            "shard.silent",
        ]
        .into_iter()
        .chain(extra.iter().copied()),
    )
    .map_err(|e| e.to_string().into())
}

fn key() -> Value {
    json!(["build", 8])
}

fn message(topic: &str) -> Message {
    Message::new(topic).with_payload(json!({"run": "build", "shard": 8}))
}

fn stored(change: Change, at: u64) -> Result<Value> {
    match change.state {
        State::Put(state, Some(deadline)) if deadline == at => Ok(state),
        other => Err(format!("expected deadline {at}, got {other:?}").into()),
    }
}

#[test]
fn exactly_one_schedule_and_no_ambiguous_topics() -> Result<()> {
    assert!(args(&[]).is_err());
    assert!(args(&["--delay-ms", "5", "--at-field", ".time"]).is_err());
    assert!(args(&["--delay-field", ".delay", "--at-field", ".time"]).is_err());
    assert!(
        args(&["--delay-ms", "5", "--late-as", "shard.silent"])?
            .validate()
            .is_err()
    );
    assert!(
        args(&["--delay-ms", "5", "-s", "shard.other"])?
            .validate()
            .is_err()
    );
    args(&[
        "--delay-ms",
        "5",
        "-s",
        "shard.progress",
        "-s",
        "shard.finished",
        "-s",
        "shard.opened",
    ])?
    .validate()?;
    Ok(())
}

#[test]
fn progress_extends_the_deadline_and_fire_preserves_the_arming_message() -> Result<()> {
    let cli = args(&["--delay-ms", "20", "--changed-as", "shard.timer"])?;
    let original = message("shard.opened");
    let initial = cli.step(&key(), None, Action::Input(&original), 100)?;
    assert_eq!(initial.outputs[0].details["event"], "armed");
    let progress = message("shard.progress");
    let reset = cli.step(
        &key(),
        Some(stored(initial, 120)?),
        Action::Input(&progress),
        115,
    )?;
    assert_eq!(reset.outputs[0].details["event"], "reset");
    assert_eq!(reset.outputs[0].trigger.id, progress.id);
    let fired = cli.step(
        &key(),
        Some(stored(reset, 135)?),
        Action::Due { missed: false },
        136,
    )?;
    assert_eq!(fired.state, State::Remove);
    assert_eq!(fired.outputs.len(), 1);
    assert_eq!(fired.outputs[0].topic, "shard.silent");
    assert_eq!(fired.outputs[0].trigger.id, original.id);
    assert_eq!(fired.outputs[0].trigger.payload, original.payload);
    assert_eq!(
        fired.outputs[0].details,
        json!({
            "key": ["build", 8], "armed_at_ms":100, "deadline_ms":135,
            "fired_at_ms":136, "resets":1, "late":false
        })
    );
    Ok(())
}

#[test]
fn cancellation_wins_before_the_deadline_and_unknown_keys_stay_idle() -> Result<()> {
    let cli = args(&[
        "--delay-ms",
        "20",
        "--late-as",
        "shard.late",
        "--changed-as",
        "shard.timer",
    ])?;
    let arm = cli.step(&key(), None, Action::Input(&message("shard.opened")), 100)?;
    let cancel = message("shard.finished");
    let cancelled = cli.step(&key(), Some(stored(arm, 120)?), Action::Input(&cancel), 119)?;
    assert_eq!(cancelled.state, State::Remove);
    assert_eq!(cancelled.outputs[0].details["event"], "cancelled");
    assert_eq!(cancelled.outputs[0].trigger.id, cancel.id);
    for topic in ["shard.finished", "shard.progress"] {
        let ignored = cli.step(&key(), None, Action::Input(&message(topic)), 121)?;
        assert_eq!(ignored.state, State::Keep);
        assert!(ignored.outputs.is_empty());
    }
    Ok(())
}

#[test]
fn fired_key_reports_late_controls_until_rearmed_or_expired() -> Result<()> {
    let cli = args(&[
        "--delay-ms",
        "20",
        "--late-as",
        "shard.late",
        "--closed-ttl-ms",
        "50",
    ])?;
    let open = message("shard.opened");
    let arm = cli.step(&key(), None, Action::Input(&open), 100)?;
    let fired = cli.step(
        &key(),
        Some(stored(arm, 120)?),
        Action::Due { missed: false },
        120,
    )?;
    let closed = stored(fired, 170)?;
    for (topic, event) in [
        ("shard.finished", "late_cancel"),
        ("shard.progress", "late_reset"),
    ] {
        let control = message(topic);
        let late = cli.step(&key(), Some(closed.clone()), Action::Input(&control), 120)?;
        assert_eq!(late.state, State::Keep);
        assert_eq!(late.outputs[0].topic, "shard.late");
        assert_eq!(late.outputs[0].details["event"], event);
        assert_eq!(late.outputs[0].details["fired_at_ms"], 120);
        assert_eq!(late.outputs[0].trigger.id, control.id);
    }
    let next = cli.step(&key(), Some(closed.clone()), Action::Input(&open), 130)?;
    stored(next, 150)?;
    let expired = cli.step(&key(), Some(closed), Action::Due { missed: false }, 170)?;
    assert_eq!(expired.state, State::Remove);
    assert!(expired.outputs.is_empty());
    Ok(())
}

#[test]
fn rearm_can_keep_or_replace_the_original_timer() -> Result<()> {
    let restart = args(&["--delay-ms", "20"])?;
    let keep = args(&["--delay-ms", "20", "--on-rearm", "keep"])?;
    let arm = restart.step(&key(), None, Action::Input(&message("shard.opened")), 100)?;
    let state = stored(arm, 120)?;
    let next = message("shard.opened");
    let kept = keep.step(&key(), Some(state.clone()), Action::Input(&next), 105)?;
    assert_eq!(kept.state, State::Keep);
    let replacement = restart.step(&key(), Some(state), Action::Input(&next), 105)?;
    let fired = restart.step(
        &key(),
        Some(stored(replacement, 125)?),
        Action::Due { missed: false },
        125,
    )?;
    assert_eq!(fired.outputs[0].trigger.id, next.id);
    assert_eq!(fired.outputs[0].details["armed_at_ms"], 105);
    Ok(())
}

#[test]
fn missed_deadline_is_late_unless_drop_is_selected() -> Result<()> {
    let fire = args(&["--delay-ms", "20"])?;
    let drop = args(&[
        "--delay-ms",
        "20",
        "--on-missed",
        "drop",
        "--changed-as",
        "shard.timer",
    ])?;
    let arm = fire.step(&key(), None, Action::Input(&message("shard.opened")), 100)?;
    let state = stored(arm, 120)?;
    let fired = fire.step(
        &key(),
        Some(state.clone()),
        Action::Due { missed: true },
        200,
    )?;
    assert_eq!(fired.outputs[0].details["late"], true);
    let skipped = drop.step(&key(), Some(state), Action::Due { missed: true }, 200)?;
    assert_eq!(skipped.state, State::Remove);
    assert_eq!(skipped.outputs.len(), 1);
    assert_eq!(skipped.outputs[0].topic, "shard.timer");
    assert_eq!(skipped.outputs[0].details["event"], "dropped");
    Ok(())
}

#[test]
fn delay_field_rejects_bad_data_and_never_shortens_on_reset() -> Result<()> {
    let cli = args(&["--delay-field", ".timing.delay"])?;
    for delay in [
        Value::Null,
        json!("10"),
        json!(-1),
        json!(1.5),
        json!(u64::MAX),
    ] {
        let bad = message("shard.opened").with_payload(json!({"timing":{"delay":delay}}));
        assert!(cli.step(&key(), None, Action::Input(&bad), 100).is_err());
    }
    let open = message("shard.opened").with_payload(json!({"timing":{"delay":55}}));
    let progress = message("shard.progress").with_payload(json!({"timing":{"delay":1}}));
    let arm = cli.step(&key(), None, Action::Input(&open), 100)?;
    let reset = cli.step(
        &key(),
        Some(stored(arm, 155)?),
        Action::Input(&progress),
        120,
    )?;
    stored(reset, 155)?;
    Ok(())
}

#[test]
fn absolute_deadlines_due_now_or_in_the_past_fire_immediately() -> Result<()> {
    let cli = args(&["--at-field", ".at"])?;
    let open = message("shard.opened").with_payload(json!({"at":120}));
    stored(cli.step(&key(), None, Action::Input(&open), 100)?, 120)?;
    for now in [120, 121] {
        let fired = cli.step(&key(), None, Action::Input(&open), now)?;
        assert_eq!(fired.state, State::Remove);
        assert_eq!(fired.outputs[0].details["late"], now > 120);
        assert_eq!(fired.outputs[0].details["deadline_ms"], 120);
    }
    Ok(())
}
