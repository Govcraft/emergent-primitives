use std::{fs, io, process::Command};

use acton_audit::{ChainHead, Entry, TrailId, write_trail_id};
use serde_json::json;

#[test]
fn offline_verifier_returns_the_head_and_never_initializes_or_repairs() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("events.jsonl");
    let mut verify = Command::new(env!("CARGO_BIN_EXE_audit-sink"));
    verify.args(["--verify", "--path"]).arg(&path).env_clear();
    assert!(!verify.output()?.status.success());
    assert!(!path.exists());

    let id = TrailId::new();
    write_trail_id(&dir.path().join("events.jsonl.trail"), &id)?;
    let entry = Entry::seal(&ChainHead::for_trail(id), json!("test")).map_err(io::Error::other)?;
    let content = format!("{}\n", serde_json::to_string(&entry)?);
    fs::write(&path, &content)?;
    let output = verify.output()?;
    assert!(output.status.success(), "{:?}", output.stderr);
    let head: ChainHead = serde_json::from_slice(&output.stdout)?;
    assert_eq!(head.hash, entry.hash);
    assert_eq!(head.entries, 1);
    assert_eq!(fs::read_to_string(&path)?, content);

    let torn = content.trim_end();
    fs::write(&path, torn)?;
    let failure = verify.output()?;
    assert!(!failure.status.success());
    assert!(failure.stdout.is_empty());
    assert_eq!(fs::read_to_string(&path)?, torn);
    Ok(())
}
