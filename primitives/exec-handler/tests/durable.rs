//! Durable subscriptions against a real engine, which has to be named:
//!
//! ```bash
//! EMERGENT_BIN=/path/to/emergent cargo nextest run -p exec-handler --run-ignored all
//! ```
//!
//! They need engine 0.19.0 or later, so they are ignored by default.

use emergent_client::{EmergentMessage, EmergentSource};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    error::Error,
    fs,
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::Duration,
};
use tokio::time::{sleep, timeout};

type Outcome = Result<(), Box<dyn Error>>;

struct Lab {
    dir: PathBuf,
    engine: Child,
}

impl Drop for Lab {
    fn drop(&mut self) {
        let _ = self.engine.kill();
        let _ = self.engine.wait();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl Lab {
    /// Start an engine with one durable exec-handler running `script` in `sh`.
    /// The script finds the lab's directory in `$LAB`.
    async fn start(
        name: &str,
        keys: &str,
        flags: &str,
        script: &str,
    ) -> Result<Self, Box<dyn Error>> {
        let binary = std::env::var("EMERGENT_BIN").map_err(|_| "set EMERGENT_BIN to an engine")?;
        let dir = std::env::temp_dir().join(format!("exec-durable-{name}-{}", std::process::id()));
        fs::create_dir_all(&dir)?;
        let at = dir.display();
        let config = dir.join("emergent.toml");
        fs::write(
            &config,
            format!(
                r#"
[engine]
socket_path = "{at}/engine.sock"
api_port = 0

[event_store]
json_log = false
sqlite_path = "{at}/events.db"

[[handlers]]
name = "worker"
path = "{exe}"
args = ["-s", "task.requested", {flags} "--", "sh", "-c", '''{script}''']
subscribes = ["task.requested"]
publishes = ["task.finished", "task.failed"]
env = {{ LAB = "{at}" }}
restart = "on-failure"
restart_backoff_ms = 20
durable = true
durable_retry_backoff_ms = 1
{keys}
"#,
                exe = env!("CARGO_BIN_EXE_exec-handler"),
            ),
        )?;
        let engine = Command::new(binary)
            .arg("--config")
            .arg(&config)
            .env("XDG_DATA_HOME", &dir)
            .env("XDG_CONFIG_HOME", &dir)
            .stdout(Stdio::null())
            .spawn()?;
        let lab = Self { dir, engine };
        lab.until("the handler starts", || {
            lab.events("system.started.worker").len() == 1
        })
        .await?;
        Ok(lab)
    }

    async fn publish(&self, count: u32) -> Outcome {
        let socket = self.dir.join("engine.sock");
        let source = EmergentSource::connect_to("tester", &socket).await?;
        for task in 0..count {
            source
                .publish_ack(
                    EmergentMessage::new("task.requested").with_payload(json!({ "task": task })),
                )
                .await?;
        }
        Ok(())
    }

    /// The payloads of the stored events of one type.
    fn events(&self, message_type: &str) -> Vec<Value> {
        let read = || {
            let db = Connection::open(self.dir.join("events.db"))?;
            let mut query = db.prepare(
                "SELECT payload_json FROM events WHERE message_type = ?1 ORDER BY timestamp_ms",
            )?;
            query
                .query_map([message_type], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
        };
        read()
            .unwrap_or_default()
            .iter()
            .filter_map(|payload| serde_json::from_str(payload).ok())
            .collect()
    }

    /// How many times the script has started.
    fn runs(&self) -> usize {
        fs::read_to_string(self.dir.join("runs")).map_or(0, |runs| runs.lines().count())
    }

    async fn until(&self, what: &str, done: impl Fn() -> bool) -> Outcome {
        timeout(Duration::from_secs(20), async {
            while !done() {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .map_err(|_| format!("timed out waiting until {what}"))?;
        // Long enough for anything surplus to show up as well.
        sleep(Duration::from_millis(300)).await;
        Ok(())
    }
}

#[ignore = "needs EMERGENT_BIN"]
#[tokio::test]
async fn a_task_is_run_again_when_its_handler_is_killed() -> Outcome {
    let lab = Lab::start(
        "killed",
        "",
        "",
        "echo run >> $LAB/runs; [ $(wc -l < $LAB/runs) -gt 1 ] || { kill -9 $PPID; exit 1; }; cat",
    )
    .await?;
    lab.publish(1).await?;
    lab.until("it finishes", || !lab.events("task.finished").is_empty())
        .await?;
    assert_eq!(lab.runs(), 2);
    assert_eq!(lab.events("task.finished").len(), 1);
    assert!(lab.events("task.failed").is_empty());
    Ok(())
}

#[ignore = "needs EMERGENT_BIN"]
#[tokio::test]
async fn a_failure_that_a_retry_fixes_publishes_no_error() -> Outcome {
    let lab = Lab::start(
        "fixed",
        "",
        "",
        "echo run >> $LAB/runs; [ $(wc -l < $LAB/runs) -gt 2 ] && cat",
    )
    .await?;
    lab.publish(1).await?;
    lab.until("it finishes", || !lab.events("task.finished").is_empty())
        .await?;
    assert_eq!(lab.runs(), 3);
    assert!(lab.events("task.failed").is_empty());
    assert!(lab.events("system.dead.worker").is_empty());
    Ok(())
}

#[ignore = "needs EMERGENT_BIN"]
#[tokio::test]
async fn a_lasting_failure_publishes_one_error_and_one_dead_letter() -> Outcome {
    let lab = Lab::start(
        "lasting",
        "durable_max_deliveries = 3",
        "",
        "echo run >> $LAB/runs; echo no such customer >&2; exit 7",
    )
    .await?;
    lab.publish(1).await?;
    lab.until("the engine gives up", || {
        !lab.events("system.dead.worker").is_empty()
    })
    .await?;
    assert_eq!(lab.runs(), 3);
    let failed = lab.events("task.failed");
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["task"], 0);
    assert_eq!(failed[0]["error"]["exit_code"], 7);
    let dead = lab.events("system.dead.worker");
    assert_eq!(dead.len(), 1);
    assert_eq!(dead[0]["reason"], "command exited with 7: no such customer");
    Ok(())
}

#[ignore = "needs EMERGENT_BIN"]
#[tokio::test]
async fn a_command_slower_than_the_ack_timeout_runs_once() -> Outcome {
    let lab = Lab::start(
        "slow",
        "durable_ack_timeout_ms = 400",
        "",
        "echo run >> $LAB/runs; sleep 1.5; cat",
    )
    .await?;
    lab.publish(1).await?;
    lab.until("it finishes", || !lab.events("task.finished").is_empty())
        .await?;
    assert_eq!(lab.runs(), 1);
    assert_eq!(lab.events("task.finished").len(), 1);
    Ok(())
}

/// A filter finishes its event, and a burst past the concurrency and the
/// default rate limit neither loses nor repeats one.
#[ignore = "needs EMERGENT_BIN"]
#[tokio::test]
async fn a_concurrent_burst_runs_each_task_once() -> Outcome {
    let lab = Lab::start(
        "burst",
        "",
        r#""--max-concurrent", "8","#,
        "echo run >> $LAB/runs; jq -c 'select(.task % 2 == 0)'",
    )
    .await?;
    lab.publish(40).await?;
    lab.until("half of them pass the filter", || {
        lab.events("task.finished").len() == 20
    })
    .await?;
    assert_eq!(lab.runs(), 40);
    let mut tasks: Vec<_> = lab
        .events("task.finished")
        .iter()
        .filter_map(|event| event["task"].as_u64())
        .collect();
    tasks.sort_unstable();
    assert_eq!(tasks, (0..40).step_by(2).collect::<Vec<_>>());
    Ok(())
}
