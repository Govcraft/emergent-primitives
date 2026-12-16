use super::*;
use acton_mcp::{EventMode, McpServerConfig};
use serde_json::Value;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn config(args: &[&str]) -> Result<McpServerConfig> {
    let args = Args::try_parse_from(std::iter::once("mcp-source").chain(args.iter().copied()))?;
    Ok(args.config("tracker")?)
}

#[test]
fn catalog_mode_is_exclusive_and_leaves_no_subscription() -> Result {
    let server = config(&["--command", "tracker", "--list-events"])?;
    assert!(server.events.is_empty());
    for extra in [
        vec!["--event", "open"],
        vec!["--mode", "push"],
        vec!["--arguments", "{}"],
        vec!["--cursor-file", "checkpoint"],
        vec!["--publish-as", "tracker.opened"],
    ] {
        let mut args = vec!["--command", "tracker", "--list-events"];
        args.extend(extra);
        assert!(config(&args).is_err());
    }
    assert!(config(&["--command", "tracker"]).is_err());
    Ok(())
}

#[test]
fn only_the_operator_selects_the_server_and_event() -> Result {
    let server = config(&[
        "--command",
        "tracker",
        "--arg=--offline",
        "--arguments",
        r#"{"label":"bug"}"#,
        "--event",
        "issue.opened",
        "--mode",
        "poll",
        "--max-events",
        "17",
        "--max-age-ms",
        "5000",
        "--poll-floor-ms",
        "2000",
        "--cursor-file",
        "issues.json",
    ])?;
    assert_eq!(server.command.as_deref(), Some("tracker"));
    assert_eq!(server.args, vec!["--offline"]);
    let sub = server.events.get("source").ok_or("missing event")?;
    assert_eq!(sub.name, "issue.opened");
    assert_eq!(sub.arguments["label"], "bug");
    assert_eq!(sub.mode, EventMode::Poll);
    assert_eq!(sub.max_age_ms, Some(5000));
    assert_eq!(sub.max_events.map(|n| n.get()), Some(17));
    assert_eq!(sub.poll_floor_ms.get(), 2000);
    assert_eq!(
        sub.cursor_file.as_deref(),
        Some(std::path::Path::new("issues.json"))
    );
    let remote = config(&[
        "--url",
        "https://example.org/mcp",
        "--event",
        "issue.opened",
        "--mode",
        "push",
    ])?;
    assert_eq!(remote.events["source"].mode, EventMode::Push);
    Ok(())
}

#[test]
fn reject_ambiguous_servers_non_object_arguments_and_wildcard_subscriptions() {
    for args in [
        vec!["--event", "open"],
        vec![
            "--command",
            "test",
            "--url",
            "https://example.org",
            "--event",
            "open",
        ],
        vec!["--url", "https://token@example.org", "--event", "open"],
        vec![
            "--url",
            "https://example.org/mcp?secret=hi",
            "--event",
            "open",
        ],
        vec!["--command", "tracker", "--event", "*"],
        vec![
            "--command",
            "tracker",
            "--event",
            "open",
            "--arguments",
            "[]",
        ],
        vec![
            "--command",
            "tracker",
            "--event",
            "open",
            "--poll-floor-ms",
            "0",
        ],
        vec![
            "--command",
            "tracker",
            "--event",
            "open",
            "--mode",
            "webhook",
        ],
        vec![
            "--command",
            "tracker",
            "--event",
            "open",
            "--webhook-url",
            "https://hooks.example.org/a",
            "--webhook-listen",
            "127.0.0.1:8050",
        ],
    ] {
        assert!(config(&args).is_err());
    }
}

#[test]
fn webhooks_need_private_listener_public_https_and_authenticated_mcp() -> Result {
    let mut args = vec![
        "--event",
        "open",
        "--mode",
        "webhook",
        "--webhook-listen",
        "127.0.0.1:8050",
        "--webhook-url",
        "https://hooks.example.org/a",
        "--webhook-ttl-ms",
        "300000",
        "--url",
        "https://example.org/mcp",
    ];
    assert!(config(&args).is_err());
    args.extend(["--auth-token-env", "CARGO_PKG_NAME"]);
    let server = config(&args)?;
    let hook = server.events["source"]
        .webhook
        .as_ref()
        .ok_or("missing callback")?;
    assert_eq!(hook.url, "https://hooks.example.org/a");
    assert_eq!(hook.ttl_ms.map(|n| n.get()), Some(300000));
    args[5] = "0.0.0.0:8050";
    assert!(config(&args).is_err());
    args[5] = "127.0.0.1:8050";
    args[7] = "http://hooks.example.org/a";
    assert!(config(&args).is_err());
    Ok(())
}

#[test]
fn topics_must_be_distinct_and_concrete() {
    for values in [
        ["a", "a", "c"],
        ["a", "b", "a"],
        ["a", "b", "b"],
        ["a", "b", "*"],
        [".a", "b", "c"],
    ] {
        assert!(Topics::new(&values.map(str::to_string)).is_err());
    }
}

#[test]
fn preserve_event_identity_and_keep_remote_data_out_of_the_envelope() -> Result {
    let topics = Topics::new(&["event.in", "event.gap", "event.error"].map(str::to_string))?;
    let data = json!({"type":"gap","topic":"attacker.controlled","event_id":"changed","correlation_id":"forged"});
    let event = serde_json::from_value(
        json!({"eventId":"abc","name":"open","timestamp":"2026-12-16T00:00:00Z",
        "cursor":"watermark","data":data,"_meta":{"x":"metadata"}}),
    )?;
    let msg = topics.message("open", EventUpdate::Occurrence(event));
    assert_eq!(msg.message_type().as_str(), "event.in");
    assert!(msg.correlation_id.is_none());
    assert_eq!(
        *msg.payload(),
        json!({"name":"open","timestamp":"2026-12-16T00:00:00Z","event_id":"abc",
        "cursor":"watermark","data":data,"_meta":{"x":"metadata"}})
    );
    let gap = topics.message("open", EventUpdate::Gap);
    assert_eq!(gap.message_type().as_str(), "event.gap");
    assert_eq!(gap.payload()["truncated"], Value::Bool(true));
    let error = topics.message(
        "open",
        EventUpdate::Error {
            error: EventError::Forbidden,
            retryable: false,
        },
    );
    assert_eq!(error.message_type().as_str(), "event.error");
    assert_eq!(
        *error.payload(),
        json!({"name":"open","error":"forbidden","retryable":false})
    );
    Ok(())
}
