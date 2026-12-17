use super::*;
use emergent_client::types::{CorrelationId, Timestamp};
use serde_json::{Value, json};
use std::time::Duration;

fn config(extra: &[&str]) -> Args {
    Args::parse_from(
        ["tally-handler", "-s", "run.*"]
            .into_iter()
            .chain(extra.iter().copied()),
    )
}

fn event(topic: &str, id: &CorrelationId, time: u64) -> EmergentMessage {
    let mut message = EmergentMessage::new(topic).with_correlation_id(id.clone());
    message.timestamp_ms = Timestamp::from_millis(time);
    message
}

fn at(start: Instant, ms: u64) -> Instant {
    start + Duration::from_millis(ms)
}

#[test]
fn startup_rejects_impossible_subscriptions_feedback_and_undeclared_topics() {
    for input in [
        "*",
        "tally.*",
        "handler.er*",
        "x.*.done",
        "bad..*",
        "bad..input",
        "system.shutdown",
    ] {
        assert!(
            config(&["-s", input]).validate(None, None).is_err(),
            "{input}"
        );
    }
    for flags in [
        ["--close-on", "job.done"],
        ["--error-as", "tally.closed"],
        ["--publish-as", "run.closed"],
    ] {
        assert!(config(&flags).validate(None, None).is_err(), "{flags:?}");
    }
    let args = config(&["-s", "authorization.*", "--close-on", "run.done"]);
    let inputs = Some("run.*,authorization.*");
    let outputs = Some("tally.closed,handler.error");
    assert!(args.validate(inputs, outputs).is_ok());
    assert!(
        args.validate(Some("run.*,authorization.granted"), outputs)
            .is_err()
    );
    assert!(args.validate(inputs, Some("tally.closed")).is_err());
    assert!(args.validate(Some("*"), Some("tally.*,handler.*")).is_ok());
    for flag in ["--key", "--count-by"] {
        assert!(
            config(&[flag, ".x"].repeat(9))
                .validate(None, None)
                .is_err()
        );
    }
}

#[test]
fn malformed_paths_durations_and_limits_fail_parsing() {
    for pair in [
        ["--grace-ms", "1"],
        ["--idle-ms", "0"],
        ["--closed-ttl-ms", "0"],
        ["--max-groups", "0"],
        ["--max-buckets", "256"],
        ["--max-buckets", "0"],
        ["--key", ".[]"],
        ["--count-by", ".id | select(.)"],
    ] {
        assert!(Args::try_parse_from(["tally-handler", "-s", "test", pair[0], pair[1]]).is_err());
    }
}

#[test]
fn grace_takes_precedence_over_idle_and_counts_a_delayed_refusal_once() {
    let args = config(&[
        "-s",
        "system.error.*",
        "--close-on",
        "run.done",
        "--grace-ms",
        "10",
        "--idle-ms",
        "3",
        "--count-by",
        ".kind",
        "--count-by",
        ".operation",
    ]);
    let mut tally = Tally::new(&args);
    let id = CorrelationId::new();
    let t = Instant::now();
    let done = event("run.done", &id, 50);
    let refusal = event("system.error.agent", &id, 20)
        .with_payload(json!({"kind":"rejection","operation":"publish","secret":"private"}));
    let crash = event("system.error.agent", &id, 70).with_payload(json!({"kind":"source"}));
    assert!(tally.observe(t, &done).is_empty());
    assert!(tally.observe(at(t, 4), &crash).is_empty());
    assert!(tally.observe(at(t, 8), &refusal).is_empty());
    assert_eq!(tally.next_deadline(), Some(at(t, 10)));
    let output = tally.advance(at(t, 10));
    assert_eq!(output.len(), 1);
    assert_eq!(output[0].message_type.as_str(), "tally.closed");
    assert_eq!(output[0].correlation_id, Some(id.clone()));
    assert_eq!(output[0].causation_id, Some((&refusal.id).into()));
    assert_eq!(
        output[0].payload,
        json!({"tally":{
            "key":[id], "counts":{"run.done":1,"system.error.agent":2},
            "first_ms":20, "last_ms":70, "reason":"final", "skipped":0,
            "breakdown":[
                {"topic":"run.done","values":[null,null],"count":1},
                {"topic":"system.error.agent","values":["source",null],"count":1},
                {"topic":"system.error.agent","values":["rejection","publish"],"count":1}
            ]
        }})
    );
    assert_eq!(tally.next_deadline(), Some(at(t, 60010)));
    assert!(tally.advance(at(t, 60010)).is_empty());
    assert!(tally.next_deadline().is_none());
    assert_eq!(tally.shutdown().count(), 0);
}

#[test]
fn overlapping_runs_have_independent_deadlines_and_a_precise_late_boundary() {
    let args = config(&["--idle-ms", "10", "--error-as", "runless.invalid"]);
    let mut tally = Tally::new(&args);
    let a = event("run.item", &CorrelationId::new(), 1);
    let b = event("run.item", &CorrelationId::new(), 2);
    let t = Instant::now();
    assert!(tally.observe(t, &a).is_empty());
    assert!(tally.observe(t, &b).is_empty());
    assert!(tally.observe(at(t, 4), &a).is_empty());
    let out = tally.observe(at(t, 10), &b);
    assert_eq!(out.len(), 2);
    assert_eq!(out[0].correlation_id, b.correlation_id);
    assert_eq!(out[0].payload["tally"]["counts"]["run.item"], 1);
    assert_eq!(out[0].payload["tally"]["reason"], "idle");
    assert!(out[0].payload["tally"].get("breakdown").is_none());
    assert_eq!(out[1].message_type.as_str(), "runless.invalid");
    assert_eq!(out[1].payload["tally"]["kind"], "late");
    assert_eq!(out[1].causation_id, Some((&b.id).into()));
    assert_eq!(tally.next_deadline(), Some(at(t, 14)));
    let out = tally.advance(at(t, 14));
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].correlation_id, a.correlation_id);
    assert_eq!(out[0].payload["tally"]["counts"]["run.item"], 2);
}

#[test]
fn only_the_first_final_event_sets_the_cutoff() {
    let args = config(&["--close-on", "run.done", "--grace-ms", "10"]);
    let mut tally = Tally::new(&args);
    let done = event("run.done", &CorrelationId::new(), 1);
    let t = Instant::now();
    assert!(tally.observe(t, &done).is_empty());
    assert!(tally.observe(at(t, 9), &done).is_empty());
    assert_eq!(
        tally.advance(at(t, 10))[0].payload["tally"]["counts"]["run.done"],
        2
    );
}

#[test]
fn composite_keys_preserve_types_and_do_not_claim_a_shared_trace() {
    let args = config(&[
        "--key",
        ".ids[0]",
        "--key",
        ".attempt",
        "--publish-as",
        "test.summary",
    ]);
    let mut tally = Tally::new(&args);
    let t = Instant::now();
    let a = event("run.item", &CorrelationId::new(), 1)
        .with_payload(json!({"ids":["a|b"],"attempt":1}));
    let b = event("run.item", &CorrelationId::new(), 2).with_payload(a.payload.clone());
    let c = EmergentMessage::new("run.item").with_payload(json!({"ids":["a|b"],"attempt":"1"}));
    for input in [&a, &c, &b] {
        assert!(tally.observe(t, input).is_empty());
    }
    let mut out = tally.shutdown().collect::<Vec<_>>();
    out.sort_by_key(|msg| !msg.payload["tally"]["key"][1].is_number());
    assert_eq!(out.len(), 2);
    for summary in &out {
        assert_eq!(summary.payload["tally"]["reason"], "shutdown");
        assert_eq!(summary.message_type.as_str(), "test.summary");
        assert_eq!(summary.correlation_id, None);
    }
    assert_eq!(out[0].causation_id, Some((&b.id).into()));
    assert_eq!(out[0].payload["tally"]["key"], json!(["a|b", 1]));
    assert_eq!(out[0].payload["tally"]["counts"]["run.item"], 2);
    assert_eq!(out[1].payload["tally"]["key"], json!(["a|b", "1"]));
    assert_eq!(out[1].payload["tally"]["counts"]["run.item"], 1);
}

#[test]
fn invalid_keys_and_oversized_inputs_never_open_groups_or_leak_values() {
    let t = Instant::now();
    let msg = EmergentMessage::new("run.item").with_payload(json!({"secret":"private"}));
    let default = config(&[]);
    let mut tally = Tally::new(&default);
    let out = tally.observe(t, &msg);
    assert_eq!(
        out[0].payload,
        json!({"tally":{"kind":"missing_key","source":msg.id}})
    );
    assert_eq!(out[0].correlation_id, None);
    assert_eq!(tally.shutdown().count(), 0);
    let args = config(&["--key", ".key", "--key", ".other", "--count-by", ".kind"]);
    let mut tally = Tally::new(&args);
    for (key, kind, error) in [
        (Value::Null, json!(1), "missing_key"),
        (json!({"secret":"private"}), json!(1), "invalid_key"),
        (json!("x".repeat(512)), json!(1), "invalid_key"),
        (json!(true), json!([1]), "invalid_breakdown"),
        (json!(true), json!("x".repeat(513)), "invalid_breakdown"),
    ] {
        let input = msg
            .clone()
            .with_payload(json!({"key":key,"other":"x","kind":kind}));
        let out = tally.observe(t, &input);
        assert_eq!(
            out[0].payload,
            json!({"tally":{"kind":error,"source":input.id}})
        );
    }
    let huge = EmergentMessage::new(&"x".repeat(257)).with_payload(json!({"key":3,"other":false}));
    assert_eq!(
        tally.observe(t, &huge)[0].payload["tally"]["kind"],
        "topic_too_long"
    );
    assert_eq!(tally.shutdown().count(), 0);
}

#[test]
fn open_group_exhaustion_preserves_existing_counts_and_frees_space_at_close() {
    let args = config(&["--max-groups", "1", "--close-on", "run.done"]);
    let mut tally = Tally::new(&args);
    let t = Instant::now();
    let a = CorrelationId::new();
    let b = CorrelationId::new();
    let item = event("run.item", &a, 1);
    let other = event("run.item", &b, 1);
    assert!(tally.observe(t, &item).is_empty());
    assert_eq!(
        tally.observe(t, &other)[0].payload["tally"]["kind"],
        "capacity"
    );
    let out = tally.observe(t, &event("run.done", &a, 2));
    assert_eq!(
        out[0].payload["tally"]["counts"],
        json!({"run.item":1,"run.done":1})
    );
    assert!(tally.observe(t, &other).is_empty());
    assert_eq!(tally.shutdown().count(), 1);
}

#[test]
fn closed_keys_expire_by_age_or_capacity_and_restart_begins_empty() {
    let args = config(&[
        "--close-on",
        "run.done",
        "--closed-ttl-ms",
        "10",
        "--max-groups",
        "1",
    ]);
    let t = Instant::now();
    let mut tally = Tally::new(&args);
    let a = event("run.done", &CorrelationId::new(), 1);
    let b = event("run.done", &CorrelationId::new(), 2);
    for (when, input, topic) in [
        (0, &a, "tally.closed"),
        (9, &a, "handler.error"),
        (10, &a, "tally.closed"),
        (11, &b, "tally.closed"),
        (12, &a, "tally.closed"),
    ] {
        assert_eq!(
            tally.observe(at(t, when), input)[0].message_type.as_str(),
            topic
        );
    }
    assert_eq!(
        Tally::new(&args).observe(t, &a)[0].message_type.as_str(),
        "tally.closed"
    );
}

#[test]
fn topic_and_breakdown_limits_keep_counting_known_values_and_mark_skips() {
    let t = Instant::now();
    let args = config(&["--max-buckets", "1", "--count-by", ".kind"]);
    let mut tally = Tally::new(&args);
    let id = CorrelationId::new();
    let first = event("run.item", &id, 1).with_payload(json!({"kind":"a"}));
    let other = event("run.item", &id, 2).with_payload(json!({"kind":"b"}));
    let excess = event("run.extra", &id, 3);
    let invalid = event("run.item", &id, 4).with_payload(json!({"kind":[]}));
    assert!(tally.observe(t, &first).is_empty());
    for message in [other, excess] {
        assert_eq!(
            tally.observe(t, &message)[0].payload["tally"]["kind"],
            "bucket_limit"
        );
    }
    assert_eq!(
        tally.observe(t, &invalid)[0].payload["tally"]["kind"],
        "invalid_breakdown"
    );
    assert!(tally.observe(t, &first).is_empty());
    let out = tally.shutdown().collect::<Vec<_>>();
    let details = &out[0].payload["tally"];
    assert_eq!(details["counts"], json!({"run.item":2}));
    assert_eq!(
        details["breakdown"],
        json!([{"topic":"run.item","values":["a"],"count":2}])
    );
    assert_eq!(details["skipped"], 3);
    assert_eq!(details["last_ms"], 1);
}

#[test]
fn reaching_the_topic_limit_cannot_prevent_a_group_from_closing() {
    let args = config(&[
        "--max-buckets",
        "1",
        "--close-on",
        "run.done",
        "--max-groups",
        "1",
    ]);
    let mut tally = Tally::new(&args);
    let t = Instant::now();
    let id = CorrelationId::new();
    assert!(tally.observe(t, &event("run.item", &id, 1)).is_empty());
    let out = tally.observe(t, &event("run.done", &id, 2));
    assert_eq!(out.len(), 2);
    assert_eq!(out[0].payload["tally"]["kind"], "bucket_limit");
    assert_eq!(out[1].payload["tally"]["reason"], "final");
    assert_eq!(out[1].payload["tally"]["skipped"], 1);
    assert_eq!(out[1].payload["tally"]["counts"], json!({"run.item":1}));
    assert!(
        tally
            .observe(t, &event("run.item", &CorrelationId::new(), 3))
            .is_empty()
    );
}

#[tokio::test]
async fn mirror_only_appends_the_exact_acknowledged_summary_payload() -> Result<(), Error> {
    use std::io::{Read, Seek};
    let mut file = tempfile::tempfile()?;
    let args = config(&[]);
    let summary = &args.publish_as;
    let report = EmergentMessage::new("tally.closed");
    let refused = deliver(
        async |_| Err(ClientError::PublishFailed("refused".into())),
        Some(&mut file),
        report.clone(),
        summary,
    )
    .await;
    assert!(refused.is_err());
    deliver(
        async |_| Ok(()),
        Some(&mut file),
        EmergentMessage::new("handler.error"),
        summary,
    )
    .await?;
    assert_eq!(file.metadata()?.len(), 0);
    for value in [
        json!({"tally":{"key":["x\ny"]}}),
        json!({"tally":{"key":[true]}}),
    ] {
        deliver(
            async |message| {
                assert_eq!(message.payload, value);
                Ok(())
            },
            Some(&mut file),
            report.clone().with_payload(&value),
            summary,
        )
        .await?;
    }
    file.rewind()?;
    let mut content = String::new();
    file.read_to_string(&mut content)?;
    assert_eq!(
        content,
        "{\"tally\":{\"key\":[\"x\\ny\"]}}\n{\"tally\":{\"key\":[true]}}\n"
    );
    Ok(())
}

#[test]
fn even_full_buckets_with_json_escapes_fit_in_one_mib() -> Result<(), serde_json::Error> {
    let args = config(&[
        "--max-buckets",
        "255",
        "--key",
        ".key",
        "--count-by",
        ".key",
        "--count-by",
        ".n",
        "--count-by",
        ".n",
        "--count-by",
        ".n",
        "--count-by",
        ".n",
        "--count-by",
        ".n",
        "--count-by",
        ".n",
        "--count-by",
        ".n",
    ]);
    let mut tally = Tally::new(&args);
    let t = Instant::now();
    for index in 0..255 {
        let topic = format!("run.{index:03}{}", "x".repeat(249));
        let input = EmergentMessage::new(&topic)
            .with_payload(json!({"key":"\u{0001}".repeat(512), "n":f64::MIN}));
        assert!(tally.observe(t, &input).is_empty());
    }
    let out = tally.shutdown().collect::<Vec<_>>();
    assert_eq!(out.len(), 1);
    let encoded = serde_json::to_vec(&out[0])?;
    assert!(encoded.len() < 1024 * 1024, "{} bytes", encoded.len());
    Ok(())
}
