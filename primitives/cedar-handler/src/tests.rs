use super::*;

const SCHEMA: &str = r#"entity Agent; entity Report;
action publish appliesTo { principal: Agent, resource: Report, context: { count: Long } };"#;
const ENTITIES: &str = r#"[
 {"uid":{"type":"Agent","id":"a"},"attrs":{},"parents":[]},
 {"uid":{"type":"Report","id":"r"},"attrs":{},"parents":[]}
]"#;

fn bundle(policies: &str) -> Result<Cedar> {
    let args = Args::parse_from([
        "test",
        "-s",
        "action.proposed",
        "--policies",
        "p",
        "--schema",
        "s",
        "--entities",
        "e",
    ]);
    Cedar::parse(args, policies, SCHEMA, ENTITIES)
}

fn input(n: i64) -> Result<Input> {
    Input::parse(
        &json!({"principal":r#"Agent::"a""#,"action":r#"Action::"publish""#,
        "resource":r#"Report::"r""#,"context":{"count":n}}),
    )
}

#[test]
fn default_denial_is_distinct_from_explicit_forbid() -> Result<()> {
    for (policies, topic, reason) in [
        ("", "authorization.denied", "default_deny"),
        (
            "permit(principal,action,resource);",
            "authorization.granted",
            "permit",
        ),
        (
            "permit(principal,action,resource); forbid(principal,action,resource);",
            "authorization.denied",
            "forbid",
        ),
    ] {
        let a = bundle(policies)?;
        let out = a
            .evaluate(&input(1)?)?
            .ok_or_else(|| invalid("missing result"))?;
        assert_eq!(out.topic, topic);
        assert_eq!(out.details["reason"], reason);
        assert_eq!(
            out.details["revision"],
            revision(&[policies, SCHEMA, ENTITIES])
        );
        assert_eq!(out.details["rules"] == json!([]), reason == "default_deny");
    }
    Ok(())
}

#[test]
fn policy_errors_never_result_in_a_grant() -> Result<()> {
    let a = bundle(
        "permit(principal,action,resource); forbid(principal,action,resource) when { context.count + 1 > 0 };",
    )?;
    let out = a
        .evaluate(&input(i64::MAX)?)?
        .ok_or_else(|| invalid("missing result"))?;
    assert_eq!(out.topic, "handler.error");
    assert_eq!(out.details["verdict"], "error");
    Ok(())
}

#[test]
fn strict_request_and_bundle_validation() -> Result<()> {
    for policy in [
        "bad syntax",
        "permit(principal,action,resource) when { context.unknown };",
        "permit(principal == ?principal,action,resource);",
    ] {
        assert!(bundle(policy).is_err());
    }
    let a = bundle("permit(principal,action,resource);")?;
    let mut req = input(1)?;
    req.context.clear();
    assert!(a.evaluate(&req).is_err());
    for uid in [r#"Agent::"missing""#, r#"Agent :: "a""#, "a"] {
        let mut req = input(1)?;
        req.principal = uid.into();
        assert!(a.evaluate(&req).is_err());
    }
    let mut req = input(1)?;
    req.action = r#"Action::"unknown""#.into();
    assert!(a.evaluate(&req).is_err());
    Ok(())
}
