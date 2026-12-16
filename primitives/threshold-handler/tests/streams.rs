//! Run with a real engine using the command in the handler README.

use emergent_client::{
    EmergentMessage, EmergentSink, EmergentSource, MessageStream, types::CorrelationId,
};
use serde_json::{Value, json};
use std::{
    fs,
    process::{Child, Command},
    time::Duration,
};
use tokio::time::{sleep, timeout};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

struct Engine(Child);

impl Drop for Engine {
    fn drop(&mut self) {
        // Stop only the isolated test engine. Disconnect also terminates the handler.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn start(work: &std::path::Path, indexed: bool) -> TestResult<Engine> {
    let config = work.join("emergent.toml");
    let log = work.join("engine.log");
    let extra = if indexed {
        r#""--stream-timeout-ms", "1000","#
    } else {
        ""
    };
    fs::write(
        &config,
        format!(
            r#"
[engine]
name = "threshold-test"
socket_path = "{}/test.sock"
api_port = 0

[[handlers]]
name = "monitor"
path = "{}"
args = ["-s", "test.input", "--key", ".key", "--item-key", ".who", "--items", ".frames",
    "--window-ms", "500", "--min-count", "2", "--growth-factor", "2",
    "--publish-as", "test.hit", {extra}]
subscribes = ["test.input"]
publishes = ["test.hit", "handler.error"]
"#,
            work.display(),
            env!("CARGO_BIN_EXE_threshold-handler")
        ),
    )?;
    let binary = std::env::var_os("EMERGENT_BIN").unwrap_or_else(|| "emergent".into());
    let mut child = Engine(
        Command::new(binary)
            .arg("--log-stdout")
            .arg("-c")
            .arg(config)
            .env("XDG_DATA_HOME", work)
            .env("XDG_STATE_HOME", work)
            .env("XDG_RUNTIME_DIR", work)
            .env("XDG_CONFIG_HOME", work)
            .env("RUST_LOG", "info")
            .current_dir(work)
            .stdout(fs::File::create(&log)?)
            .spawn()?,
    );
    for _ in 0..500 {
        if fs::read_to_string(&log)?.contains("Engine ready") {
            return Ok(child);
        }
        if child.0.try_wait()?.is_some() {
            break;
        }
        sleep(Duration::from_millis(20)).await;
    }
    Err(format!("engine did not start: {}", fs::read_to_string(log)?).into())
}

async fn next(messages: &mut MessageStream) -> TestResult<Value> {
    let message = timeout(Duration::from_secs(4), messages.next())
        .await?
        .ok_or("unexpected end of subscription")?;
    Ok(message.payload["threshold"].clone())
}

const A: &str = "str_01h455vb4pex5vsknk084sn02q";
const B: &str = "str_01h455vb4pex5vsknk084sn02r";

#[tokio::test]
#[ignore = "needs an installed Emergent engine"]
async fn indexed_runs_reset_independently_on_gaps_errors_end_and_timeout() -> TestResult {
    let _ = tracing_subscriber::fmt().with_test_writer().try_init();
    let work = tempfile::tempdir()?;
    let _engine = start(work.path(), true).await?;
    let socket = work.path().join("test.sock");
    let mut sink = EmergentSink::connect_to("probe-sink", &socket).await?;
    let mut messages = sink.subscribe(["test.hit", "handler.error"]).await?;
    let source = EmergentSource::connect_to("probe-source", &socket).await?;
    let correlation = CorrelationId::new();
    let frame = |id: &str, phase: &str, index: u64, frames: Value| {
        EmergentMessage::new("test.input")
            .with_correlation_id(correlation.clone())
            .with_payload(json!({"frames":frames}))
            .with_metadata(json!({"stream_id":id,"stream":phase,"index":index}))
    };
    let one = |who| json!([{"key":"api","who":who}]);
    for id in [A, B] {
        source.publish_ack(frame(id, "start", 0, json!([]))).await?;
        source.publish_ack(frame(id, "chunk", 1, one(1))).await?;
    }
    source.publish_ack(frame(A, "chunk", 3, one(2))).await?;
    let gap = next(&mut messages).await?;
    assert_eq!(
        gap,
        json!({"kind":"gap","expected":2,"received":3,"stream_id":A})
    );
    // A's previous item is gone. B's is still present.
    source.publish_ack(frame(B, "chunk", 2, one(2))).await?;
    assert_eq!(next(&mut messages).await?["stream_id"], B);
    source.publish_ack(frame(A, "chunk", 3, one(3))).await?;
    source.publish_ack(frame(A, "chunk", 4, one(3))).await?;
    let hit = next(&mut messages).await?;
    assert_eq!(hit["stream_id"], A);
    assert_eq!(hit["index"], 4);
    source
        .publish_ack(frame(A, "chunk", 5, json!([{}])))
        .await?;
    assert_eq!(next(&mut messages).await?["kind"], "invalid_input");
    source
        .publish_ack(frame(
            A,
            "chunk",
            6,
            json!([
                {"key":"api","who":1},{"key":"db","who":2},
                {"key":"api","who":2},{"key":"db","who":3}
            ]),
        ))
        .await?;
    for key in ["api", "db"] {
        let hit = next(&mut messages).await?;
        assert_eq!(hit["key"], json!([key]));
        assert_eq!(hit["index"], 6);
    }
    source.publish_ack(frame(A, "end", 7, json!([]))).await?;
    assert_eq!(
        next(&mut messages).await?,
        json!({"kind":"timeout","stream_id":B,"expected":3})
    );
    // A fresh SDK stream starts cold after both previous runs have closed.
    let mut fresh = source.open_stream("test.input", None).await?;
    let fresh_id = fresh.stream_id().to_string();
    fresh.chunk(json!({"frames": one(1)})).await?;
    fresh.chunk(json!({"frames": one(2)})).await?;
    fresh.interrupt("upstream reset").await?;
    let hit = next(&mut messages).await?;
    assert_eq!(hit["stream_id"], fresh_id);
    assert_eq!(hit["index"], 2);
    let error = next(&mut messages).await?;
    assert_eq!(error["stream_id"], fresh_id);
    assert_eq!(error["kind"], "interrupted");
    assert_eq!(error["reason"], "upstream reset");
    Ok(())
}

#[tokio::test]
#[ignore = "needs an installed Emergent engine"]
async fn idle_timer_publishes_without_another_input() -> TestResult {
    let _ = tracing_subscriber::fmt().with_test_writer().try_init();
    let work = tempfile::tempdir()?;
    let _engine = start(work.path(), false).await?;
    let socket = work.path().join("test.sock");
    let mut sink = EmergentSink::connect_to("probe-sink", &socket).await?;
    let mut messages = sink.subscribe(["test.hit", "handler.error"]).await?;
    let source = EmergentSource::connect_to("probe-source", &socket).await?;
    let pair = || {
        EmergentMessage::new("test.input")
            .with_payload(json!({"frames":[{"key":"api","who":1},{"key":"api","who":2}]}))
    };
    source.publish_ack(pair()).await?;
    let first = next(&mut messages).await?;
    assert_eq!(first["trigger"], "input");
    sleep(Duration::from_millis(750)).await;
    source.publish_ack(pair()).await?;
    let hit = next(&mut messages).await?;
    assert_eq!(hit["trigger"], "expiry");
    assert_eq!(hit["previous_start_ms"], first["end_ms"]);
    Ok(())
}
