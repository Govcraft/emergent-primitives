use super::*;
use crate::{route, validate};
use emergent_client::{
    EmergentMessage,
    types::{CausationId, CorrelationId},
};

const RULES: &str = r#"[
 {"name":"assigned","effect":"permit","principal":"a","action":"publish","resource":"r"},
 {"name":"hold","effect":"forbid","principal":"a","action":"publish","resource":"r","when":{"hold":true}},
 {"name":"review","effect":"forbid","principal":"a","action":"publish","resource":"r","when":{"status":"draft"}}
]"#;

fn assessor(mode: Modality, rules: &str) -> Result<Norms> {
    let args = Args::parse_from([
        "test",
        "-s",
        "event.in",
        "--norms",
        "rules.json",
        "--publish-as",
        "event.out",
    ]);
    Norms::parse(mode, args, rules)
}

fn message(context: Value) -> EmergentMessage {
    EmergentMessage::new("event.in")
        .with_correlation_id(CorrelationId::new())
        .with_payload(json!({"principal":"a","action":"publish","resource":"r",
            "context":context,"assessment":{"verdict":"bogus"},"case":14}))
}

#[test]
fn preserves_provenance_and_distinguishes_permission_prohibition_and_breach() -> Result<()> {
    let msg = message(json!({"hold":true,"status":"draft"}));
    for (mode, verdict, rules) in [
        (Modality::Permission, "permitted", json!(["assigned"])),
        (
            Modality::Prohibition,
            "forbidden",
            json!(["hold", "review"]),
        ),
        (Modality::Violation, "violated", json!(["hold", "review"])),
    ] {
        let a = assessor(mode, RULES)?;
        let out = route(&a, &msg)?.ok_or_else(|| Error("no finding".into()))?;
        assert_eq!(out.message_type.as_str(), "event.out");
        assert_eq!(out.correlation_id, msg.correlation_id);
        assert_eq!(out.causation_id, Some(CausationId::from(&msg.id)));
        assert_eq!(out.payload["case"], 14);
        let result = &out.payload["assessment"];
        assert_eq!(result["kind"], a.kind());
        assert_eq!(result["source"], json!(msg.id()));
        assert_eq!(result["revision"], revision(&[RULES]));
        assert_eq!(result["rules"], rules);
        assert_eq!(result["verdict"], verdict);
    }
    Ok(())
}

#[test]
fn absence_is_neither_permission_nor_a_violation() -> Result<()> {
    for field in ["principal", "action", "resource"] {
        let mut msg = message(json!({}));
        msg.payload[field] = json!("different");
        for mode in [Modality::Permission, Modality::Prohibition] {
            let out =
                route(&assessor(mode, RULES)?, &msg)?.ok_or_else(|| Error("no finding".into()))?;
            assert_eq!(out.payload["assessment"]["verdict"], "no_match");
        }
        assert!(route(&assessor(Modality::Violation, RULES)?, &msg)?.is_none());
    }
    assert!(
        route(
            &assessor(Modality::Violation, RULES)?,
            &message(json!({"hold":false,"status":"ready"}))
        )?
        .is_none()
    );
    Ok(())
}

#[test]
fn malformed_inputs_and_incomplete_facts_cannot_clear_a_prohibition() -> Result<()> {
    let a = assessor(Modality::Prohibition, RULES)?;
    for msg in [
        message(json!({"hold":false})),
        message(json!({"hold":"false","status":"ready"})),
        message(json!(null)),
        EmergentMessage::new("event.in").with_payload(json!([])),
        EmergentMessage::new("event.in")
            .with_payload(json!({"principal":" ","action":"publish","resource":"r"})),
    ] {
        let out = route(&a, &msg)?.ok_or_else(|| Error("missing error".into()))?;
        assert_eq!(out.message_type.as_str(), "handler.error");
        assert_eq!(out.payload["assessment"]["verdict"], "error");
    }
    Ok(())
}

#[test]
fn invalid_configuration_is_rejected() -> Result<()> {
    for rules in [
        RULES.replace("review", "hold"),
        RULES.replace("permit", "allow"),
        RULES.replace("publish", "*"),
        RULES.replace("when", "if"),
        RULES.replace("true", "null"),
        RULES.replace("true", "1.5"),
        RULES.replace("true", r#"true,"hold":false"#),
    ] {
        assert!(assessor(Modality::Permission, &rules).is_err());
    }
    let mut a = assessor(Modality::Permission, RULES)?;
    validate(&a)?;
    a.args.publish_as = "event.in".into();
    assert!(validate(&a).is_err());
    a.args.publish_as = "handler.error".into();
    assert!(validate(&a).is_err());
    Ok(())
}
