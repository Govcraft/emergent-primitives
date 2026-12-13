//! Run the shipping executable as the child, with the production hardening policy.
use clap::Parser;
use emergent_client::{EmergentMessage, types::CorrelationId};
use sandbox_handler::{Args, Runner};
use serde_json::{Value, json};

fn runner(options: &[&str]) -> Runner {
    let args = Args::parse_from(
        ["sandbox-handler", "-s", "tools.call", "--tool", "echo"]
            .into_iter()
            .chain(options.iter().copied()),
    );
    Runner::new(args, env!("CARGO_BIN_EXE_sandbox-handler").into())
        .unwrap_or_else(|error| panic!("{error}"))
}

fn request(arguments: Value) -> EmergentMessage {
    EmergentMessage::new("tools.call")
        .with_correlation_id(CorrelationId::new())
        .with_payload(
            json!({"id":"call-1","name":"echo","arguments":arguments,"context":{"step":2}}),
        )
}

#[tokio::test]
async fn arguments_are_data_even_when_they_look_like_command_options() {
    let arguments = json!({"command":["/bin/false"],"max_output_bytes":1,"stdin":"$(exit 1)"});
    let input = request(arguments.clone());
    let output = runner(&["--", "/bin/cat", "-"]).handle(&input).await;
    assert_eq!(
        output.payload(),
        &json!({"id":"call-1","name":"echo","result":arguments,"context":{"step":2}})
    );
    assert_eq!(output.message_type().as_str(), "sandbox.completed");
    assert_eq!(output.correlation_id, input.correlation_id);
    assert_eq!(output.causation_id, Some(input.id().into()));
}

#[tokio::test]
async fn arguments_larger_than_a_pipe_round_trip_with_fixed_argv() {
    let input = request(json!({"text":"a".repeat(160_000)}));
    let output = runner(&["--", "/usr/bin/tr", "a", "b"])
        .handle(&input)
        .await;
    assert_eq!(output.payload()["result"]["text"], "b".repeat(160_000));
}

#[tokio::test]
async fn invalid_calls_are_rejected_before_the_command_runs() {
    let handler = runner(&["--", "/does/not/exist"]);
    for (payload, kind) in [
        (json!(["x", "echo", {}, {}]), "invalid_request"),
        (
            json!({"id":"x","name":"Echo","arguments":{}}),
            "unknown_tool",
        ),
        (
            json!({"id":"x","name":"echo","arguments":{},"command":["/bin/cat"]}),
            "invalid_request",
        ),
        (
            json!({"id":"x","name":"echo","arguments":"secret"}),
            "invalid_request",
        ),
        (
            json!({"id":" ","name":"echo","arguments":{}}),
            "invalid_request",
        ),
        (json!({"name":"echo","arguments":{}}), "invalid_request"),
    ] {
        let output = handler
            .handle(&EmergentMessage::new("tools.call").with_payload(payload))
            .await;
        assert_eq!(output.message_type().as_str(), "sandbox.error");
        assert_eq!(output.payload()["error"]["kind"], kind);
        assert!(!output.payload().to_string().contains("secret"));
    }
}

#[tokio::test]
async fn output_limit_counts_raw_bytes_including_the_newline() {
    let input = request(json!({}));
    let ok = runner(&["--max-output-bytes", "3", "--", "/bin/cat"])
        .handle(&input)
        .await;
    assert_eq!(ok.payload()["result"], json!({}));
    let rejected = runner(&["--max-output-bytes", "2", "--", "/bin/cat"])
        .handle(&input)
        .await;
    assert_eq!(rejected.payload()["error"]["kind"], "output_limit");
}

#[tokio::test]
async fn timeout_and_command_failures_do_not_publish_sensitive_data() {
    let input = request(json!({"token":"secret"}));
    let cases: &[(&[&str], &str)] = &[
        (&["--timeout", "100", "--", "/bin/sleep", "5"], "timeout"),
        (
            &["--", "/bin/sh", "-c", "cat >/dev/null && echo secret"],
            "invalid_output",
        ),
        (
            &["--", "/bin/sh", "-c", "cat >&2 && echo secret && exit 3"],
            "tool_failed",
        ),
    ];
    for (options, kind) in cases {
        let output = runner(options).handle(&input).await;
        assert_eq!(output.payload()["error"]["kind"], *kind);
        assert_eq!(output.payload()["id"], "call-1");
        assert_eq!(output.payload()["context"], input.payload()["context"]);
        assert!(!output.payload().to_string().contains("secret"));
        assert_eq!(output.correlation_id, input.correlation_id);
        assert_eq!(output.causation_id, Some(input.id().into()));
    }
}

#[tokio::test]
async fn each_call_has_a_fresh_directory_and_no_inherited_runner_environment() {
    let handler = runner(&[
        "--",
        "/bin/sh",
        "-c",
        r#"cat >/dev/null && test -z "$ACTON_AI_SANDBOX_RUNNER$HOME" && test ! -e previous && touch previous && echo true"#,
    ]);
    for _ in 0..2 {
        let output = handler.handle(&request(json!({}))).await;
        assert_eq!(output.payload()["result"], true);
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn landlock_rejects_reading_an_unrelated_file_in_tmp() -> std::io::Result<()> {
    use std::{fs, io::Write};
    let input = request(json!({}));
    let path = format!("/tmp/{}.json", input.id());
    fs::File::create_new(&path)?.write_all(b"true")?;
    let output = runner(&["--", "/bin/cat", &path]).handle(&input).await;
    fs::remove_file(path)?;
    assert_eq!(output.payload()["error"]["kind"], "tool_failed");
    Ok(())
}
