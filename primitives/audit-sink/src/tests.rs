use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;

use acton_audit::{Entry, REDACTED, TrailId};
use clap::Parser;
use emergent_client::{EmergentMessage, types::CorrelationId};
use serde_json::json;

use super::{Args, Trail, record, redactor, trail::verify};

#[test]
fn preserves_message_attribution_and_redacts_before_sealing() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("audit.jsonl");
    let parent = EmergentMessage::new("llm.request");
    let correlation = CorrelationId::new();
    let message = EmergentMessage::new("llm.completed")
        .with_source("inference")
        .with_correlation_id(correlation.clone())
        .with_causation_id(&parent.id)
        .with_payload(json!({
            "nested": [{"X-API-Key":"sensitive", "api_key":"sensitive", "ok":true}],
            "requestPrompt":"sensitive",
            "password":"sensitive",
        }))
        .with_metadata(json!({"Authorization":"sensitive","headers":{"cookie":"sensitive"}}));
    let id = message.id.clone();
    let timestamp = message.timestamp_ms;
    let value = record(message, &redactor(&["prompt".into()]))?;
    Trail::open(&path)?.append(value)?;
    let text = fs::read_to_string(&path)?;
    assert!(!text.contains("sensitive"));
    let entry: Entry = serde_json::from_str(&text)?;
    let event = entry.payload;
    assert_eq!(event["message_type"], "llm.completed");
    assert_eq!(event["source"], "inference");
    assert_eq!(event["id"], id.to_string());
    assert_eq!(event["timestamp_ms"], json!(timestamp));
    assert_eq!(event["correlation_id"], correlation.to_string());
    assert_eq!(event["causation_id"], parent.id.to_string());
    assert_eq!(event["payload"]["requestPrompt"], REDACTED);
    assert_eq!(event["payload"]["nested"][0]["ok"], true);
    assert_eq!(event["metadata"]["Authorization"], REDACTED);
    assert_eq!(verify(&path)?.entries, 1);
    Ok(())
}

#[test]
fn restart_extends_the_verified_chain_with_the_same_identity() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("audit.jsonl");
    let mut writer = Trail::open(&path)?;
    assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o077, 0);
    assert!(Trail::open(&path).is_err());
    assert!(verify(&path).is_err());
    writer.append(json!({"rate": 0.10000000000000002}))?;
    drop(writer);
    let first = verify(&path)?;
    Trail::open(&path)?.append(json!("line one\nline two"))?;
    let second = verify(&path)?;
    assert_eq!(second.entries, 2);
    assert_eq!(second.sequence, 2);
    assert_eq!(second.trail_id, first.trail_id);
    assert_ne!(second.hash, first.hash);
    assert_eq!(fs::read_to_string(path)?.lines().count(), 2);
    Ok(())
}

#[test]
fn rejects_tampering_invalid_json_and_torn_appends_without_repairs() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("audit.jsonl");
    let mut writer = Trail::open(&path)?;
    writer.append(json!("alpha"))?;
    writer.append(json!("beta"))?;
    drop(writer);
    let original = fs::read_to_string(&path)?;
    for changed in [
        original.replace("alpha", "gamma"),
        original.trim_end().to_owned(),
        format!("{original}\n"),
        format!("{original}oops\n"),
        format!("{original}{{"),
        original
            .lines()
            .skip(1)
            .map(|line| format!("{line}\n"))
            .collect(),
    ] {
        fs::write(&path, &changed)?;
        assert!(verify(&path).is_err());
        assert!(Trail::open(&path).is_err());
        assert_eq!(fs::read_to_string(&path)?, changed);
    }
    Ok(())
}

#[test]
fn rejects_missing_or_changed_identity_and_orphaned_sidecar() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("audit.jsonl");
    let identity = dir.path().join("audit.jsonl.trail");
    Trail::open(&path)?.append(json!({"ok":true}))?;
    fs::remove_file(&identity)?;
    assert!(verify(&path).is_err());
    assert!(Trail::open(&path).is_err());
    assert!(!identity.exists());
    for changed in ["broken".to_owned(), TrailId::new().to_string()] {
        fs::write(&identity, &changed)?;
        assert!(verify(&path).is_err());
        assert!(Trail::open(&path).is_err());
        assert_eq!(fs::read_to_string(&identity)?, changed);
    }
    fs::remove_file(&path)?;
    assert!(Trail::open(&path).is_err());
    assert!(!path.exists());
    Ok(())
}

#[test]
fn requires_subscriptions_only_when_writing() {
    let args = ["audit-sink", "--path", "events.jsonl"];
    assert!(Args::try_parse_from(args).is_err());
    assert!(Args::try_parse_from(args.into_iter().chain(["--verify"])).is_ok());
    assert!(
        Args::try_parse_from(args.into_iter().chain(["--verify", "-s", "llm.result"])).is_err()
    );
    assert!(Args::try_parse_from(args.into_iter().chain(["-s", "a", "-s", "b"])).is_ok());
}
