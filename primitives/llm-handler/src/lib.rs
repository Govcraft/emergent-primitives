//! One provider request per event. Tool use and retry decisions belong to subscribers.

mod config;
mod request;
pub use config::{Args, ConfigError, Provider};
pub use request::Request;

use acton_llm::{
    LLMClient, LLMClientResponse, LLMError, LLMErrorKind, LLMEventStream, LLMStreamEvent,
    StopReason,
};
use futures_util::StreamExt;
use serde::Serialize;
use serde_json::{Value, json};
use std::{fmt, sync::Arc, time::Duration};

/// Public diagnostics never contain a provider's response body, headers, or request.
#[derive(Debug, Serialize)]
pub struct Failure {
    /// Stable category for downstream routing.
    pub kind: &'static str,
    /// A bounded, non-sensitive explanation.
    pub message: &'static str,
    /// Whether a subscriber could reasonably attempt this request again.
    pub retryable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
}

impl Failure {
    fn new(kind: &'static str, message: &'static str, retryable: bool) -> Self {
        Self {
            kind,
            message,
            retryable,
            retry_after_ms: None,
            status: None,
        }
    }

    fn invalid(message: &'static str) -> Self {
        Self::new("invalid_request", message, false)
    }

    /// The SDK could not deliver an output frame.
    pub fn delivery() -> Self {
        Self::new("delivery", "Could not publish a stream frame", false)
    }

    fn timeout() -> Self {
        Self::new("timeout", "Inference deadline exceeded", true)
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message)
    }
}
impl std::error::Error for Failure {}

impl From<LLMError> for Failure {
    fn from(error: LLMError) -> Self {
        use LLMErrorKind as Kind;
        let (kind, message) = match &error.kind {
            Kind::AuthenticationFailed { .. } => ("auth", "Provider rejected credentials"),
            Kind::InvalidRequest { .. } => ("invalid_request", "Provider rejected the request"),
            Kind::RateLimited { .. } => ("rate_limited", "Provider rate limit reached"),
            Kind::ModelOverloaded { .. } => ("overloaded", "Model is overloaded"),
            Kind::Timeout { .. } => return Self::timeout(),
            Kind::Network { .. } => ("transport", "Provider request failed"),
            Kind::ParseError { .. } => ("bad_response", "Invalid provider response"),
            Kind::StreamError { .. } => ("stream", "Provider stream failed"),
            Kind::ApiError { .. } => ("api", "Provider returned an HTTP error"),
            _ => ("provider", "Provider could not complete the request"),
        };
        let mut failure = Self::new(kind, message, error.is_retriable());
        failure.retry_after_ms = error
            .retry_after()
            .map(|delay| u64::try_from(delay.as_millis()).unwrap_or(u64::MAX));
        if let Kind::ApiError { status_code, .. } = error.kind {
            failure.status = Some(status_code);
        }
        failure
    }
}

/// Reusable provider transport. No conversation or agent state is retained.
pub struct Inference {
    client: Arc<dyn LLMClient>,
    timeout: Duration,
    provider: Provider,
    model: String,
}

impl Inference {
    /// Validate the operator's settings and build the HTTP client once.
    pub fn new(args: &Args) -> Result<Self, ConfigError> {
        let config = args.config()?;
        let client = acton_llm::build_client(&config)
            .map_err(|_| ConfigError("Cannot initialize model client"))?;
        Ok(Self {
            client,
            timeout: args.timeout(),
            provider: args.provider,
            model: config.model,
        })
    }

    /// Parse and dispatch a single non-streaming request.
    pub async fn request(&self, input: &Value) -> Result<LLMClientResponse, Failure> {
        self.send(&Request::parse(input)?).await
    }

    /// Dispatch an already validated request.
    pub async fn send(&self, request: &Request) -> Result<LLMClientResponse, Failure> {
        let call = self.client.send_request(
            &request.messages,
            request.tools.as_deref(),
            request.sampling.as_ref(),
            request.tool_choice.as_ref(),
        );
        let response = tokio::time::timeout(self.timeout, call)
            .await
            .map_err(|_| Failure::timeout())??;
        validate(response)
    }

    /// Forward text as it arrives and retain complete tool calls and usage for the terminal event.
    pub async fn stream(
        &self,
        request: &Request,
        on_token: impl AsyncFnMut(String) -> Result<(), Failure>,
    ) -> Result<LLMClientResponse, Failure> {
        tokio::time::timeout(self.timeout, async {
            let stream = self
                .client
                .send_streaming_request(
                    &request.messages,
                    request.tools.as_deref(),
                    request.sampling.as_ref(),
                    request.tool_choice.as_ref(),
                )
                .await?;
            collect(stream, on_token).await
        })
        .await
        .map_err(|_| Failure::timeout())?
    }

    /// Only explicit context is copied back. Prompt history and provider configuration stay out.
    pub fn payload(&self, input: &Value, result: Result<LLMClientResponse, Failure>) -> Value {
        let mut payload = match result {
            Ok(reply) => json!({"text":reply.content, "tool_calls":reply.tool_calls,
                "stop_reason":reply.stop_reason,"usage":reply.usage}),
            Err(error) => json!({"error":error}),
        };
        payload["model"] = json!(self.model);
        payload["provider"] = json!(self.provider);
        if let Some(context) = input.get("context") {
            payload["context"] = context.clone();
        }
        payload
    }
}

fn validate(response: LLMClientResponse) -> Result<LLMClientResponse, Failure> {
    if response.stop_reason == StopReason::Error
        || (response.stop_reason == StopReason::ToolUse && response.tool_calls.is_empty())
    {
        return Err(Failure::new(
            "bad_response",
            "Missing or invalid provider result",
            false,
        ));
    }
    Ok(response)
}

async fn collect(
    mut stream: LLMEventStream,
    mut on_token: impl AsyncFnMut(String) -> Result<(), Failure>,
) -> Result<LLMClientResponse, Failure> {
    let mut content = String::new();
    let mut tool_calls = Vec::new();
    while let Some(event) = stream.next().await {
        match event? {
            LLMStreamEvent::Start { .. } => {}
            LLMStreamEvent::Token { text } => {
                content.push_str(&text);
                on_token(text).await?;
            }
            LLMStreamEvent::ToolCall { tool_call } => tool_calls.push(tool_call),
            LLMStreamEvent::End { stop_reason, usage } => {
                return validate(LLMClientResponse {
                    content,
                    tool_calls,
                    stop_reason,
                    usage,
                });
            }
            LLMStreamEvent::Error { .. } => {
                return Err(Failure::new("stream", "Provider stream failed", false));
            }
        }
    }
    Err(Failure::new(
        "stream",
        "Provider stream ended without a result",
        true,
    ))
}
