//! Exercise the real inference client against an ephemeral, loopback-only provider.

use acton_llm::StopReason;
use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::post};
use clap::Parser;
use llm_handler::{Args, Inference, Request};
use serde_json::{Value, json};
use tokio::{net::TcpListener, sync::mpsc, task::JoinHandle};

struct Provider {
    inference: Inference,
    requests: mpsc::UnboundedReceiver<Value>,
    server: JoinHandle<std::io::Result<()>>,
}

impl Provider {
    async fn start(status: StatusCode, reply: Value) -> std::io::Result<Self> {
        Self::with_response((status, [("retry-after", "7")], Json(reply))).await
    }

    async fn with_response(
        reply: impl IntoResponse + Clone + Send + Sync + 'static,
    ) -> std::io::Result<Self> {
        let socket = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/v1", socket.local_addr()?);
        let args = Args::try_parse_from([
            "llm-handler",
            "-s",
            "llm.requested",
            "--provider",
            "ollama",
            "--model",
            "demo",
            "--base-url",
            &url,
            "--timeout",
            "5000",
        ])
        .unwrap_or_else(|e| panic!("test configuration rejected: {e}"));
        let inference =
            Inference::new(&args).unwrap_or_else(|e| panic!("client setup failed: {e}"));
        let (record, requests) = mpsc::unbounded_channel();
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| async move {
                let _ = record.send(body);
                reply
            }),
        );
        let server = tokio::spawn(async move { axum::serve(socket, app).await });
        Ok(Self {
            inference,
            requests,
            server,
        })
    }

    fn only_request(&mut self) -> Value {
        let request = self
            .requests
            .try_recv()
            .unwrap_or_else(|e| panic!("missing request: {e}"));
        assert!(
            self.requests.is_empty(),
            "one event triggered multiple requests"
        );
        request
    }
}

impl Drop for Provider {
    fn drop(&mut self) {
        self.server.abort();
    }
}

#[tokio::test]
async fn prompt_produces_one_request_and_keeps_local_context_private() -> std::io::Result<()> {
    let mut provider = Provider::start(StatusCode::OK, json!({
        "id": "text",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "Lima"}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 10, "completion_tokens": 2, "prompt_tokens_details": {"cached_tokens": 4}}
    })).await?;
    let prompt = "Capital of Peru?";
    let response = provider
        .inference
        .request(&json!({
            "prompt": prompt,
            "context": {"trace": "local-only"},
            "budget": {"key":["private-account"]},
            "sampling": {"temperature": 0.25}
        }))
        .await
        .unwrap_or_else(|_| panic!("valid prompt failed"));
    let wire = provider.only_request();
    assert_eq!(wire["model"], "demo");
    assert_eq!(wire["stream"], false);
    assert_eq!(wire["messages"], json!([{"role":"user","content":prompt}]));
    assert_eq!(wire["temperature"], 0.25);
    assert!(!wire.to_string().contains("local-only"));
    assert!(!wire.to_string().contains("private-account"));
    assert_eq!(response.content, "Lima");
    assert_eq!(response.stop_reason, StopReason::EndTurn);
    assert!(response.tool_calls.is_empty());
    assert_eq!(response.usage.input_tokens, 6);
    assert_eq!(response.usage.cache_read_tokens, 4);
    assert_eq!(response.usage.output_tokens, 2);
    Ok(())
}

#[tokio::test]
async fn tool_call_is_returned_without_a_follow_up_request() -> std::io::Result<()> {
    let mut provider = Provider::start(
        StatusCode::OK,
        json!({
            "id": "tools",
            "choices": [{"index": 0, "message": {
                "role": "assistant", "content": null,
                "tool_calls": [{"id": "call_1", "type": "function",
                    "function": {"name": "weather", "arguments": r#"{"city":"Lima"}"#}
                }]
            }, "finish_reason": "stop"}]
        }),
    )
    .await?;
    let schema = json!({"type":"object", "properties":{"city":{"type":"string"}}});
    let response = provider.inference.request(&json!({
        "messages": [{"role":"system","content":"Use tools."}, {"role":"user","content":"Weather in Lima?"}],
        "tools":[{"name":"weather","description":"Weather by city","input_schema":schema}],
        "tool_choice":"any"
    })).await.unwrap_or_else(|_| panic!("tool request failed"));
    let wire = provider.only_request();
    assert_eq!(wire["messages"][0]["role"], "system");
    assert_eq!(wire["tools"][0]["function"]["parameters"], schema);
    assert_eq!(wire["tool_choice"], "required");
    assert_eq!(response.stop_reason, StopReason::ToolUse);
    let [call] = response.tool_calls.as_slice() else {
        panic!("expected a single tool call")
    };
    assert_eq!(call.id, "call_1");
    assert_eq!(call.name, "weather");
    assert_eq!(call.arguments, json!({"city":"Lima"}));
    Ok(())
}

#[tokio::test]
async fn rate_limit_exposes_retry_delay_without_retrying() -> std::io::Result<()> {
    let mut provider = Provider::start(
        StatusCode::TOO_MANY_REQUESTS,
        json!({
            "error":{"message":"private diagnostic"}
        }),
    )
    .await?;
    let Err(failure) = provider.inference.request(&json!({"prompt":"Hello"})).await else {
        panic!("rate limiting should fail this request")
    };
    provider.only_request();
    let event = json!(failure);
    assert_eq!(event["kind"], "rate_limited");
    assert_eq!(event["retryable"], true);
    assert_eq!(event["retry_after_ms"], 7000);
    assert!(!event.to_string().contains("private diagnostic"));
    Ok(())
}

#[tokio::test]
async fn provider_echoed_credentials_are_excluded_from_the_failure() -> std::io::Result<()> {
    let mut provider = Provider::start(
        StatusCode::UNAUTHORIZED,
        json!({
            "error":{"type":"invalid_api_key","message":"bad bearer token secret-marker"}
        }),
    )
    .await?;
    let Err(failure) = provider.inference.request(&json!({"prompt":"Hello"})).await else {
        panic!("authentication error should fail this request")
    };
    provider.only_request();
    let event = json!(failure);
    assert_eq!(event["retryable"], false);
    assert_eq!(event["kind"], "auth");
    assert!(!event.to_string().contains("secret-marker"));
    Ok(())
}

#[tokio::test]
async fn invalid_prompt_fails_before_contacting_the_provider() -> std::io::Result<()> {
    let provider = Provider::start(StatusCode::OK, json!({})).await?;
    let result = provider.inference.request(&json!({"messages":[]})).await;
    assert!(result.is_err());
    assert!(provider.requests.is_empty());
    Ok(())
}

#[tokio::test]
async fn stream_forwards_tokens_and_collects_final_usage_on_the_same_request() -> std::io::Result<()>
{
    let sse = r#"data: {"choices":[{"index":0,"delta":{"content":"Li"}}]}

data: {"choices":[{"index":0,"delta":{"content":"ma"},"finish_reason":"stop"}]}

data: {"choices":[],"usage":{"prompt_tokens":7,"completion_tokens":2}}

data: [DONE]

"#;
    let mut provider =
        Provider::with_response(([("content-type", "text/event-stream")], sse)).await?;
    let request =
        Request::parse(&json!({"prompt":"Capital of Peru?"})).map_err(std::io::Error::other)?;
    let mut tokens = Vec::new();
    let response = provider
        .inference
        .stream(&request, async |text| {
            tokens.push(text);
            Ok(())
        })
        .await
        .map_err(std::io::Error::other)?;
    assert_eq!(provider.only_request()["stream"], true);
    assert_eq!(tokens, ["Li", "ma"]);
    assert_eq!(response.content, "Lima");
    assert_eq!(response.stop_reason, StopReason::EndTurn);
    assert_eq!(response.usage.total_tokens(), 9);
    Ok(())
}

#[tokio::test]
async fn stream_ending_mid_response_cannot_be_mistaken_for_completion() -> std::io::Result<()> {
    let sse = r#"data: {"choices":[{"index":0,"delta":{"content":"partial"}}]}

"#;
    let mut provider =
        Provider::with_response(([("content-type", "text/event-stream")], sse)).await?;
    let request = Request::parse(&json!({"prompt":"Hello"})).map_err(std::io::Error::other)?;
    let mut tokens = Vec::new();
    let Err(failure) = provider
        .inference
        .stream(&request, async |text| {
            tokens.push(text);
            Ok(())
        })
        .await
    else {
        panic!("truncated stream should fail this request")
    };
    assert_eq!(provider.only_request()["stream"], true);
    assert_eq!(tokens, ["partial"]);
    assert_eq!(failure.kind, "stream");
    Ok(())
}
