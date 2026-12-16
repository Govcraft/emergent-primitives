use super::*;
use emergent_client::types::{CorrelationId, Timestamp};
use serde_json::{Value, json};
use window::Growth;

fn parse(extra: &[&str]) -> Result<Args, clap::Error> {
    Args::try_parse_from(
        [
            "threshold-handler",
            "-s",
            "traffic.observed",
            "--key",
            ".service",
            "--window-ms",
            "10",
            "--min-count",
            "2",
            "--publish-as",
            "traffic.surged",
        ]
        .into_iter()
        .chain(extra.iter().copied()),
    )
}

fn message(payload: Value) -> EmergentMessage {
    EmergentMessage::new("traffic.observed")
        .with_correlation_id(CorrelationId::new())
        .with_payload(payload)
}

fn send(handler: &mut Handler, time: u64, payload: Value) -> Vec<EmergentMessage> {
    handler.process(time, Some(Event::Ordinary(message(payload))))
}

#[test]
fn positive_decimal_growth_is_exact_at_the_boundary() -> Result<(), clap::Error> {
    let rule = parse(&["--growth-factor", "1.100000"])?.rule;
    assert!(rule.matches(110, 100));
    assert!(!rule.matches(109, 100));
    assert!(!rule.matches(1, 0));
    assert!(rule.matches(2, 0));
    for invalid in [
        "0",
        "0.0",
        "-1",
        "NaN",
        "inf",
        "2.",
        "1.2.3",
        "0.0000001",
        "1e3",
    ] {
        assert!(invalid.parse::<Growth>().is_err(), "{invalid}");
    }
    Ok(())
}

#[test]
fn bad_configuration_stops_before_connecting() -> Result<(), clap::Error> {
    for invalid in [
        ["--stream-timeout-ms", "0"],
        ["--item-key", ".key | tostring"],
        ["--items", "frames"],
        ["--error-as", "bad..topic"],
    ] {
        assert!(parse(&invalid).is_err());
    }
    for topic in ["traffic.observed", "traffic.surged"] {
        assert!(parse(&["--error-as", topic])?.validate().is_err());
    }
    Ok(())
}

#[test]
fn crossing_rearms_at_exact_window_boundary_and_expires_all_state() -> Result<(), clap::Error> {
    let mut handler = Handler::new(parse(&[])?);
    let event = json!({"service": "api"});
    assert!(send(&mut handler, 100, event.clone()).is_empty());
    assert_eq!(send(&mut handler, 101, event.clone()).len(), 1);
    assert!(send(&mut handler, 102, event.clone()).is_empty());
    assert_eq!(handler.next_deadline(), Some(110));
    assert!(handler.process(110, None).is_empty()); // still two in the window
    let hits = send(&mut handler, 111, event);
    assert_eq!(hits.len(), 1);
    let threshold = &hits[0].payload["threshold"];
    assert_eq!(threshold["current"], 2);
    assert_eq!(threshold["previous"], 2);
    assert_eq!(threshold["end_ms"], 111);
    assert_eq!(threshold["trigger"], "input");
    assert!(handler.process(131, None).is_empty());
    assert_eq!(handler.next_deadline(), None);
    Ok(())
}

#[test]
fn distinct_counts_are_independent_across_windows_and_survive_partial_expiration()
-> Result<(), clap::Error> {
    let mut handler = Handler::new(parse(&["--item-key", ".client"])?);
    let item = |client| json!({"service":"api","client":client});
    assert!(send(&mut handler, 100, item(1)).is_empty());
    assert!(send(&mut handler, 101, item(1)).is_empty());
    let hits = send(&mut handler, 110, item(2));
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].payload["threshold"]["current"], 2);
    assert_eq!(hits[0].payload["threshold"]["previous"], 1);
    let hits = send(&mut handler, 111, item(1));
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].payload["threshold"]["previous"], 1);
    Ok(())
}

#[test]
fn shrinking_baseline_can_cross_while_idle_even_after_a_delayed_wake() -> Result<(), clap::Error> {
    let mut handler = Handler::new(parse(&["--growth-factor", "2"])?);
    let batch = json!([{"service":"api"}, {"service":"api"}]);
    assert_eq!(send(&mut handler, 100, batch.clone()).len(), 1);
    let source = message(batch);
    let id = source.id.clone();
    let correlation = source.correlation_id.clone();
    assert!(
        handler
            .process(115, Some(Event::Ordinary(source)))
            .is_empty()
    );
    assert_eq!(handler.next_deadline(), Some(120));
    let hits = handler.process(200, None);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].message_type.as_str(), "traffic.surged");
    assert_eq!(hits[0].correlation_id, correlation);
    assert_eq!(json!(hits[0].causation_id), json!(id));
    assert_eq!(
        hits[0].payload["threshold"],
        json!({
            "key":["api"], "current":2, "previous":0,
            "previous_start_ms":100, "current_start_ms":110, "end_ms":120,
            "trigger":"expiry", "source":id, "item_index":1
        })
    );
    assert_eq!(handler.next_deadline(), None);
    Ok(())
}

#[test]
fn simultaneous_transfer_and_expiry_cannot_trigger_a_phantom_crossing() -> Result<(), clap::Error> {
    let mut handler = Handler::new(parse(&["--growth-factor", "2"])?);
    let batch = json!([{"service":"api"}, {"service":"api"}]);
    assert_eq!(send(&mut handler, 100, batch.clone()).len(), 1);
    assert!(send(&mut handler, 110, batch).is_empty());
    assert!(handler.process(120, None).is_empty());
    Ok(())
}

#[test]
fn whole_chunk_reports_multiple_typed_composite_keys_once() -> Result<(), clap::Error> {
    let mut handler = Handler::new(parse(&[
        "--key",
        ".meta[0]",
        "--items",
        ".frames",
        "--item-key",
        ".client",
    ])?);
    let batch = json!({"frames":[
        {"service":"api","meta":[1],"client":true},
        {"service":"api","meta":["1"],"client":1},
        {"service":"api","meta":[1],"client":true},
        {"service":"api","meta":[1],"client":false},
        {"service":"api","meta":["1"],"client":"1"},
        {"service":"api","meta":[1],"client":"other"}
    ]});
    let hits = send(&mut handler, 100, batch.clone());
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].payload["threshold"]["key"], json!(["api", 1]));
    assert_eq!(hits[0].payload["threshold"]["current"], 3);
    assert_eq!(hits[0].payload["threshold"]["item_index"], 5);
    assert_eq!(hits[1].payload["threshold"]["key"], json!(["api", "1"]));
    assert_eq!(hits[1].payload["threshold"]["current"], 2);
    assert!(send(&mut handler, 101, batch).is_empty());
    Ok(())
}

#[test]
fn malformed_batch_is_atomic_and_reports_a_correlated_error() -> Result<(), clap::Error> {
    let mut handler = Handler::new(parse(&[
        "--items",
        ".frames",
        "--error-as",
        "traffic.invalid",
    ])?);
    for payload in [
        json!({}),
        json!({"frames": false}),
        json!({"frames": [{"service":"ok"}, {"service":null}]}),
        json!({"frames": [{"service":"ok"}, {"service":[]}]}),
    ] {
        let source = message(payload);
        let id = source.id.clone();
        let errors = handler.process(100, Some(Event::Ordinary(source)));
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].message_type.as_str(), "traffic.invalid");
        assert_eq!(json!(errors[0].causation_id), json!(id));
        assert_eq!(errors[0].payload["threshold"]["kind"], "invalid_input");
        assert_eq!(handler.next_deadline(), None);
    }
    Ok(())
}

#[test]
fn sender_timestamps_do_not_reorder_arrivals_and_restart_clears_windows() -> Result<(), clap::Error>
{
    let mut handler = Handler::new(parse(&[])?);
    for (offset, timestamp) in [10_000_000, 0].into_iter().enumerate() {
        let mut input = message(json!({"service":"api"}));
        input.timestamp_ms = Timestamp::from_millis(timestamp);
        let hits = handler.process(100 + offset as u64, Some(Event::Ordinary(input)));
        assert_eq!(hits.len(), offset);
    }
    let mut fresh = Handler::new(parse(&[])?);
    assert!(send(&mut fresh, 102, json!({"service":"api"})).is_empty());
    Ok(())
}

#[test]
fn ordinary_mode_rejects_stream_frames() -> Result<(), clap::Error> {
    let mut handler = Handler::new(parse(&[])?);
    let input = message(json!({"service":"api"})).with_metadata(json!({"stream":"chunk"}));
    let errors = handler.process(100, Some(Event::Ordinary(input)));
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].message_type.as_str(), "handler.error");
    assert_eq!(handler.next_deadline(), None);
    Ok(())
}
