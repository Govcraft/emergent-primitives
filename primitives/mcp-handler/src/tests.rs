use super::*;
use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use emergent_client::types::{CausationId, CorrelationId};
use serde_json::{Value, json};
use tokio::{net::TcpListener, sync::mpsc, task::JoinHandle};

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct Mock {
    handler: Handler,
    received: mpsc::UnboundedReceiver<Value>,
    task: JoinHandle<()>,
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Mock {
    async fn start() -> Result<Self, Box<dyn std::error::Error>> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/mcp", listener.local_addr()?);
        let (tx, received) = mpsc::unbounded_channel();
        let app = Router::new().route("/mcp", post(reply)).with_state(tx);
        let handler = Handler::new(&Args::try_parse_from([
            "mcp-handler",
            "-s",
            "mcp.request",
            "--url",
            &url,
            "--allow-tool",
            "lookup",
            "--timeout",
            "3000",
        ])?)?;
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Ok(Self {
            handler,
            received,
            task,
        })
    }

    async fn dispatch(&self, payload: Value) -> EmergentMessage {
        let input = EmergentMessage::new("mcp.request")
            .with_correlation_id(CorrelationId::new())
            .with_payload(payload);
        let output = self.handler.handle(&input).await;
        assert_eq!(output.causation_id, Some(CausationId::from(input.id())));
        assert_eq!(output.correlation_id, input.correlation_id);
        output
    }

    fn calls(&mut self) -> Vec<Value> {
        std::iter::from_fn(|| self.received.try_recv().ok())
            .filter(|msg| msg["method"] == "tools/call")
            .collect()
    }
}

async fn reply(State(tx): State<mpsc::UnboundedSender<Value>>, Json(msg): Json<Value>) -> Response {
    let _ = tx.send(msg.clone());
    let result = match msg["method"].as_str() {
        Some("initialize") => json!({
            "protocolVersion":"2025-06-18", "serverInfo":{"name":"mock","version":"1"},
            "capabilities":{"tools":{}}
        }),
        Some("notifications/initialized") => return StatusCode::ACCEPTED.into_response(),
        Some("tools/list") if msg["params"]["cursor"] == "page2" => json!({
            "tools":[{"name":"lookup","description":"Look up a value","inputSchema":{"type":"object"}}]
        }),
        Some("tools/list") => json!({
            "tools":[{"name":"delete","inputSchema":{"type":"object"}}], "nextCursor":"page2"
        }),
        Some("tools/call") => match msg["params"]["arguments"]["key"].as_str() {
            Some("slow") => std::future::pending().await,
            Some("fail") => {
                json!({"isError":true,"content":[{"type":"text","text":"private data"}]})
            }
            Some("expired") => return StatusCode::NOT_FOUND.into_response(),
            Some("rpc") => {
                return Json(json!({"jsonrpc":"2.0","id":msg["id"],
                "error":{"code":-32603,"message":"private data"}}))
                .into_response();
            }
            _ => json!({"content":[{"type":"text","text":"42"}],"structuredContent":{"value":42}}),
        },
        _ => return StatusCode::BAD_REQUEST.into_response(),
    };
    let body = Json(json!({"jsonrpc":"2.0","id":msg["id"],"result":result}));
    // An established session makes HTTP 404 eligible for automatic replay
    // in the SDK's default configuration.
    if msg["method"] == "initialize" {
        ([("mcp-session-id", "test-session")], body).into_response()
    } else {
        body.into_response()
    }
}

fn call(key: &str) -> Value {
    json!({"id":"call_A","name":"lookup","arguments":{"key":key},"context":{"turn":3}})
}

#[tokio::test]
async fn discovery_follows_pages_and_feeds_llm_handler() -> TestResult {
    let mut mock = Mock::start().await?;
    let output = mock
        .dispatch(json!({"operation":"list_tools","context":31}))
        .await;
    assert_eq!(
        output.payload,
        json!({"context":31,"tools":[{
            "name":"lookup","description":"Look up a value","input_schema":{"type":"object"}
        }]})
    );
    assert!(mock.calls().is_empty());
    llm_handler::Request::parse(&json!({"prompt":"Look up 42", "tools":output.payload["tools"]}))?;
    Ok(())
}

#[tokio::test]
async fn calls_once_without_forwarding_context_or_provider_id() -> TestResult {
    let mut mock = Mock::start().await?;
    let output = mock.dispatch(call("answer")).await;
    assert_eq!(
        output.payload,
        json!({"id":"call_A","name":"lookup","context":{"turn":3},
        "content":[{"type":"text","text":"42"}],"structured_content":{"value":42}})
    );
    assert_eq!(output.message_type.as_str(), "mcp.completed");
    let calls = mock.calls();
    assert_eq!(calls.len(), 1);
    let params = &calls[0]["params"];
    assert_eq!(params["name"], "lookup");
    assert_eq!(params["arguments"], json!({"key":"answer"}));
    assert!(!params.to_string().contains("call_A"));
    assert!(!params.to_string().contains("turn"));
    Ok(())
}

#[tokio::test]
async fn rejects_ambiguous_or_disallowed_calls_before_connecting() -> TestResult {
    let mut mock = Mock::start().await?;
    for payload in [
        json!({"id":"a","name":"delete","arguments":{}}),
        json!({"id":"a","name":"LOOKUP","arguments":{}}),
        json!({"id":"a","name":"lookup","arguments":[]}),
        json!({"id":" ","name":"lookup","arguments":{}}),
        json!({"id":"a","name":"lookup","arguments":{},"url":"http://localhost"}),
        json!({"operation":"list_tools","name":"lookup","id":"a","arguments":{}}),
        json!({"operation":"list"}),
        json!({"operation":{"list_tools":null}}),
        json!(["a", "lookup", {}]),
        json!(["list_tools"]),
        json!({}),
    ] {
        let output = mock.dispatch(payload).await;
        assert_eq!(output.message_type.as_str(), "mcp.error");
    }
    assert!(mock.received.try_recv().is_err());
    Ok(())
}

#[tokio::test]
async fn failures_are_sanitized_and_never_replayed() -> TestResult {
    let mut mock = Mock::start().await?;
    for (key, kind) in [
        ("fail", "tool"),
        ("rpc", "protocol"),
        ("expired", "protocol"),
        ("slow", "timeout"),
    ] {
        if key == "slow" {
            mock.handler.deadline = Duration::from_millis(500);
        }
        let output = mock.dispatch(call(key)).await;
        assert_eq!(output.message_type.as_str(), "mcp.error");
        assert_eq!(
            output.payload["error"]["kind"], kind,
            "{key}: {}",
            output.payload
        );
        assert_eq!(output.payload["error"]["retryable"], false);
        assert_eq!(output.payload["id"], "call_A");
        assert_eq!(output.payload["context"]["turn"], 3);
        assert!(output.payload.get("arguments").is_none());
        assert!(!output.payload.to_string().contains("private data"));
        assert_eq!(mock.calls().len(), 1);
    }
    Ok(())
}

#[test]
fn requires_one_trusted_transport_and_explicit_allowlist() {
    for args in [
        vec!["--command", "server"],
        vec!["--allow-tool", "lookup"],
        vec!["--allow-tool", "*", "--command", "server"],
        vec![
            "--allow-tool",
            "lookup",
            "--command",
            "server",
            "--auth-token-env",
            "TOKEN",
        ],
        vec![
            "--allow-tool",
            "lookup",
            "--command",
            "server",
            "--url",
            "https://localhost",
        ],
        vec!["--allow-tool", "lookup", "--url", "file:///tmp/foo"],
        vec!["--allow-tool", "lookup", "--url", "https://token@localhost"],
        vec![
            "--allow-tool",
            "lookup",
            "--url",
            "https://localhost",
            "--arg",
            "foo",
        ],
        vec![
            "--allow-tool",
            "lookup",
            "--command",
            "server",
            "--timeout",
            "0",
        ],
    ] {
        if let Ok(parsed) = Args::try_parse_from(
            ["mcp-handler", "-s", "input"]
                .into_iter()
                .chain(args.iter().copied()),
        ) {
            assert!(Server::new(&parsed).is_err(), "{args:?}");
        }
    }
}

#[test]
fn topics_must_be_distinct_and_cannot_feed_input() {
    for names in [
        ["mcp.done", "mcp.done"],
        ["input.done", "mcp.error"],
        ["Invalid", "mcp.error"],
    ] {
        assert!(Topics::new(&names.map(String::from), &["input.*".into()]).is_err());
    }
}

#[tokio::test]
async fn stdio_handshake_and_call_with_literal_arguments() -> TestResult {
    // A local line-oriented fixture, with no runtime beyond POSIX sh and sed.
    let script = r#"
        test "$1" = '--literal=two words' || exit 1
        while IFS= read -r line
        do
            case "$line" in
                *'"method":"initialize"'*)
                    result='{"protocolVersion":"2025-06-18","serverInfo":{"name":"mock","version":"1"},"capabilities":{"tools":{}}}' ;;
                *'"method":"tools/call"'*)
                    result='{"content":[{"type":"text","text":"stdio"}]}' ;;
                *) continue ;;
            esac
            id=$(printf '%s\n' "$line" | sed 's/.*"id":\([0-9][0-9]*\).*/\1/')
            printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$result"
        done
    "#;
    let args = Args::try_parse_from([
        "mcp-handler",
        "-s",
        "mcp.request",
        "--allow-tool",
        "lookup",
        "--timeout",
        "3000",
        "--command",
        "/bin/sh",
        "--arg=-c",
        "--arg",
        script,
        "--arg=fixture",
        "--arg=--literal=two words",
    ])?;
    let input = EmergentMessage::new("mcp.request").with_payload(call("answer"));
    let output = Handler::new(&args)?.handle(&input).await;
    assert_eq!(
        output.payload["content"][0]["text"], "stdio",
        "{}",
        output.payload
    );
    Ok(())
}
