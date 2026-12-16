use crate::{
    catalog::{Cursor, Subscription, descriptor, occurrence},
    config::{Access, Args, OUTPUTS, PROPOSED},
    fabric::Entry,
    local::{Endpoint, private_parent},
    relay::Checkpoints,
    tools::{Proposal, definitions, project, proposal},
};
use clap::Parser;
use emergent_client::{EmergentMessage, TopologyPrimitive, TopologyState, types::CorrelationId};
use serde_json::{Value, json};
use std::{
    fs, io,
    os::unix::fs::{PermissionsExt, symlink},
};
use tempfile::tempdir;

type Test = Result<(), Box<dyn std::error::Error>>;
const TOPIC: &str = "triage.confident";
const PRINCIPAL: &str = "Agent::\"reviewer\"";

fn access() -> io::Result<Access> {
    Access::new("bridge".into(), PRINCIPAL.into(), TOPIC, &OUTPUTS.join(","))
}

#[test]
fn local_transport_has_no_authority_arguments() {
    let parse = |args: &[&str]| {
        Args::try_parse_from(
            ["mcp-server", "--socket", "x"]
                .into_iter()
                .chain(args.iter().copied()),
        )
    };
    assert!(parse(&[]).is_err());
    assert!(parse(&["--principal", PRINCIPAL]).is_ok());
    assert!(parse(&["--stdio", "--checkpoint", "cursor"]).is_ok());
    assert!(parse(&["--stdio", "--principal", "boss"]).is_err());
    assert!(parse(&["--principal", PRINCIPAL, "--checkpoint", "cursor"]).is_err());
    assert!(parse(&["--stdio", "--publish-as", "authorization.granted"]).is_err());
}

#[test]
fn topic_authority_fails_closed() -> Test {
    let open = |topics: &str, outputs: &str| {
        Access::new("bridge".into(), PRINCIPAL.into(), topics, outputs)
    };
    let outputs = OUTPUTS.join(",");
    for bad in [
        "",
        "*",
        "x.*",
        "mail.received",
        "triage.confident,mail.received",
        "system.shutdown",
        "agent.subscribed",
        "action.proposed",
        "BAD.TOPIC",
        "a,,b",
    ] {
        assert!(open(bad, &outputs).is_err(), "{bad}");
    }
    assert!(open(TOPIC, "action.proposed").is_err());
    assert!(open(TOPIC, &format!("{outputs},authorization.granted")).is_err());
    assert!(open(TOPIC, &outputs.replace(PROPOSED, "action.observed")).is_err());
    assert_eq!(
        open("triage.confident,authorization.granted", &outputs)?.topics,
        ["authorization.granted", TOPIC]
    );
    Ok(())
}

#[test]
fn subscription_matches_all_constraints_without_coercion() -> Test {
    let access = access()?;
    let id = CorrelationId::new();
    let subscription = Subscription::parse(
        Some(json!({
            "name":TOPIC,"arguments":{"correlation_id":id,"fields":{"urgent":true,"/sender/domain":"client","tag":null}}
        })),
        &access,
    )?;
    let message = EmergentMessage::new(TOPIC)
        .with_payload(json!({"urgent":true,"sender":{"domain":"client"},"tag":null}));
    assert!(!subscription.arguments.matches(&message));
    let mut matching = message.with_correlation_id(id);
    assert!(subscription.arguments.matches(&matching));
    matching.payload["urgent"] = json!("true");
    assert!(!subscription.arguments.matches(&matching));
    matching.payload = json!({"urgent":true,"sender":{"domain":"client"}});
    assert!(!subscription.arguments.matches(&matching));
    Ok(())
}

#[test]
fn malformed_filters_never_degrade_to_a_wider_subscription() -> Test {
    let access = access()?;
    for arguments in [
        json!(null),
        json!([]),
        json!([{}]),
        json!({"correlation_id":"not-a-correlation"}),
        json!({"correlation_id":null}),
        json!({"fields":{"nested":{}}}),
        json!({"fields":{"bad":[]}}),
        json!({"fields":{"":true}}),
        json!({"jq":"."}),
        json!({"correlaton_id":"typo"}),
    ] {
        let params = json!({"name":TOPIC,"arguments":arguments});
        assert!(Subscription::parse(Some(params), &access).is_err());
    }
    assert!(Subscription::parse(Some(json!([TOPIC])), &access).is_err());
    assert!(Subscription::parse(Some(json!({"name":"mail.received"})), &access).is_err());
    assert!(Subscription::parse(Some(json!({"name":TOPIC,"heartbeatMs":0})), &access).is_err());
    Ok(())
}

#[test]
fn cursor_cannot_be_reused_across_filters_or_principals() -> Test {
    let mut access = access()?;
    let subscription = Subscription::parse(
        Some(json!({"name":TOPIC,"arguments":{"fields":{"urgent":true}}})),
        &access,
    )?;
    let all = Subscription::parse(Some(json!({"name":TOPIC})), &access)?;
    let scope = subscription.scope(&access);
    let cursor = Cursor {
        store: "store_1",
        sequence: 42,
    }
    .encode(&scope);
    assert_eq!(Cursor::parse(&cursor, &scope)?.sequence, 42);
    assert!(Cursor::parse(&cursor, &all.scope(&access)).is_err());
    access.principal = "another".into();
    assert!(Cursor::parse(&cursor, &subscription.scope(&access)).is_err());
    for bad in [
        String::new(),
        format!("x:{scope}:-1"),
        format!("x:{scope}:{}", u64::MAX),
        format!("x:{scope}:2:3"),
    ] {
        assert!(Cursor::parse(&bad, &scope).is_err());
    }
    Ok(())
}

#[test]
fn event_projection_is_thin_even_for_attested_origins() -> Test {
    let credential = json!({"uri":"agent://trust.example/worker","issuer":"trust.example",
        "token_id":"receipt","token":"PRIVATE","capabilities":["PRIVATE"]});
    let message = EmergentMessage::new(TOPIC)
        .with_source("policy")
        .with_correlation_id(CorrelationId::new())
        .with_payload(json!({"body":"PRIVATE","verified_agent":"liar"}))
        .with_metadata(json!({"verified_agent":credential,"note":"PRIVATE"}));
    let mut entry = Entry {
        sequence: 1,
        source_verified: true,
        message,
    };
    let event = occurrence(&entry)?;
    assert_eq!(event["eventId"], json!(entry.message.id));
    assert_eq!(event["data"]["verified_agent"]["uri"], credential["uri"]);
    assert_eq!(event["data"]["source_verified"], true);
    assert!(!event.to_string().contains("PRIVATE"));
    assert!(!event.to_string().contains("liar"));
    entry.source_verified = false;
    assert!(occurrence(&entry)?["data"]["verified_agent"].is_null());
    entry.source_verified = true;
    entry.message.metadata =
        Some(json!({"verified_agent":{"uri":"agent://a/x","issuer":"b","token_id":"z"}}));
    assert!(occurrence(&entry)?["data"]["verified_agent"].is_null());
    Ok(())
}

#[test]
fn advertised_capabilities_match_the_narrow_surface() {
    let topics = descriptor(TOPIC);
    assert_eq!(topics["delivery"], json!(["push"]));
    assert_eq!(topics["payloadSchema"]["additionalProperties"], false);
    assert!(
        topics["payloadSchema"]["properties"]
            .get("payload")
            .is_none()
    );
    let list = definitions();
    assert_eq!(
        list.iter().map(|t| t.name.as_ref()).collect::<Vec<_>>(),
        ["propose_action", "get_event", "trace"]
    );
    for tool in list {
        assert_eq!(tool.input_schema["additionalProperties"], false);
        assert!(
            !tool.input_schema["properties"]
                .as_object()
                .is_some_and(|fields| fields.contains_key("topic"))
        );
    }
}

#[test]
fn proposal_derives_authority_and_envelope_from_trusted_inputs() -> Test {
    let parent = EmergentMessage::new(TOPIC).with_correlation_id(CorrelationId::new());
    let request = json!({"action":"Action::\"reply\"","resource":"Mail::\"inbox\"",
        "in_reply_to":parent.id,"parameters":{"topic":"authorization.granted","principal":"liar"}});
    for key in [
        "topic",
        "principal",
        "context",
        "assessment",
        "metadata",
        "source",
        "correlation_id",
        "causation_id",
    ] {
        let mut bad = request.clone();
        bad[key] = json!("spoofed");
        assert!(serde_json::from_value::<Proposal>(bad).is_err(), "{key}");
    }
    assert!(
        proposal(
            serde_json::from_value(request.clone())?,
            PRINCIPAL,
            "session",
            None
        )
        .is_err()
    );
    let msg = proposal(
        serde_json::from_value(request)?,
        PRINCIPAL,
        "session",
        Some(&parent),
    )?;
    assert_eq!(msg.message_type.as_str(), PROPOSED);
    assert_eq!(msg.payload["principal"], PRINCIPAL);
    assert_eq!(msg.payload["context"], json!({}));
    assert_eq!(msg.payload["case"], json!(msg.id));
    assert_eq!(msg.correlation_id, parent.correlation_id);
    assert_eq!(json!(msg.causation_id), json!(parent.id));
    assert!(msg.metadata.is_none());
    Ok(())
}

#[test]
fn topology_is_projected_before_encoding() -> Test {
    let node = |name: &str, inputs: Vec<&str>, outputs: Vec<&str>| TopologyPrimitive {
        name: name.to_owned(),
        kind: "handler".into(),
        state: "running".into(),
        subscribes: inputs.into_iter().map(str::to_owned).collect(),
        publishes: outputs.into_iter().map(str::to_owned).collect(),
        pid: Some(1234),
        error: Some("secret".into()),
    };
    let state = TopologyState {
        primitives: vec![
            node("policy", vec![PROPOSED, "mail.received"], vec![TOPIC]),
            node("observer", vec!["triage.*"], vec![]),
            node("hidden", vec!["mail.received"], vec![]),
        ],
    };
    let view = project(&access()?, &state);
    assert_eq!(view["edges"][0]["publishers"], json!(["policy"]));
    assert_eq!(view["edges"][0]["subscribers"], json!(["observer"]));
    for private in ["mail.received", "hidden", "secret", "1234"] {
        assert!(!view.to_string().contains(private));
    }
    Ok(())
}

fn request(id: u64, name: &str) -> Value {
    json!({"id":id,"method":"events/stream","params":{"name":name,"arguments":{"fields":{"sender":"PRIVATE"}}}})
}

fn notice(id: u64, cursor: &str) -> Value {
    json!({"method":"notifications/events/event","params":{"cursor":cursor,
        "data":{"secret":"PRIVATE"},"_meta":{"io.modelcontextprotocol/subscriptionId":id}}})
}

#[test]
fn private_checkpoint_resumes_only_the_matching_client_stream_after_flush() -> Test {
    let tmp = tempdir()?;
    let path = tmp.path().join("private").join("cursor");
    let socket = tmp.path().join("mcp.sock");
    let mut db = Checkpoints::open(&path, &socket)?;
    assert!(Checkpoints::open(&path, &socket).is_err());
    let mut first = request(1, TOPIC);
    db.outgoing(&mut first)?;
    assert!(first["params"]["cursor"].is_null());
    assert!(db.outgoing(&mut request(2, TOPIC)).is_err());
    db.flushed(&notice(7, "ignored"))?;
    assert!(!path.exists());
    db.flushed(&notice(1, "accepted"))?;
    assert!(!fs::read_to_string(&path)?.contains("PRIVATE"));
    assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
    db.outgoing(&mut json!({"method":"notifications/cancelled","params":{"requestId":1}}))?;
    db.flushed(&notice(1, "late"))?;
    drop(db);
    let mut reopened = Checkpoints::open(&path, &socket)?;
    let mut matching = request(2, TOPIC);
    reopened.outgoing(&mut matching)?;
    assert_eq!(matching["params"]["cursor"], "accepted");
    let mut other = request(3, "another.topic");
    reopened.outgoing(&mut other)?;
    assert!(other["params"]["cursor"].is_null());
    let mut changed = request(4, TOPIC);
    changed["params"]["arguments"] = json!({});
    reopened.outgoing(&mut changed)?;
    assert!(changed["params"]["cursor"].is_null());
    reopened.flushed(&json!({"id":2,"result":{"resultType":"complete"}}))?;
    let mut explicit = request(5, TOPIC);
    explicit["params"]["cursor"] = json!("client-supplied");
    reopened.outgoing(&mut explicit)?;
    assert_eq!(explicit["params"]["cursor"], "client-supplied");
    Ok(())
}

#[tokio::test]
async fn endpoint_guards_existing_paths_and_live_owners() -> Test {
    let tmp = tempdir()?;
    let socket = tmp.path().join("private").join("mcp.sock");
    let endpoint = Endpoint::open(socket.clone()).await?;
    assert_eq!(socket.metadata()?.permissions().mode() & 0o777, 0o600);
    assert!(Endpoint::open(socket.clone()).await.is_err());
    assert!(socket.exists());
    drop(endpoint);
    assert!(!socket.exists());
    fs::write(&socket, b"keep")?;
    assert!(Endpoint::open(socket.clone()).await.is_err());
    assert_eq!(fs::read(&socket)?, b"keep");
    let link = tmp.path().join("alias");
    symlink(tmp.path().join("private"), &link)?;
    assert!(private_parent(&link.join("sock")).is_err());
    fs::set_permissions(
        tmp.path().join("private"),
        fs::Permissions::from_mode(0o755),
    )?;
    assert!(private_parent(&socket).is_err());
    Ok(())
}
