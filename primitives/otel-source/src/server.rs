//! Authenticated, bounded OTLP intake and ordered broker acknowledgements.
use crate::{
    config::{Config, Signal},
    project::project,
    wire::{Encoding, ExportError, MAX_BODY, inflate},
};
use axum::{
    Extension, Router,
    body::to_bytes,
    extract::{Request, State},
    http::{HeaderMap, header},
    response::Response,
    routing::post,
};
use emergent_client::{ClientError, EmergentMessage, EmergentSource};
use serde_json::Value;
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::Semaphore,
    time::{Instant, sleep, timeout, timeout_at},
};

pub const MAX_EXPORTS: usize = 4;
const BODY_TIMEOUT: Duration = Duration::from_secs(5);
const PUBLISH_TIMEOUT: Duration = Duration::from_secs(8);

pub trait Publisher: Send + Sync + 'static {
    fn publish(
        &self,
        message: EmergentMessage,
    ) -> impl Future<Output = Result<(), ClientError>> + Send;
}

impl Publisher for EmergentSource {
    async fn publish(&self, message: EmergentMessage) -> Result<(), ClientError> {
        self.publish_ack(message).await
    }
}

struct Receiver<P> {
    config: Config,
    publisher: Arc<P>,
    capacity: Arc<Semaphore>,
}

pub fn router<P: Publisher>(config: Config, publisher: Arc<P>) -> Router {
    Router::new()
        .route("/v1/logs", post(export::<P>).layer(Extension(Signal::Logs)))
        .route(
            "/v1/traces",
            post(export::<P>).layer(Extension(Signal::Traces)),
        )
        .route(
            "/v1/metrics",
            post(export::<P>).layer(Extension(Signal::Metrics)),
        )
        .fallback(|headers: HeaderMap| async move { route_error(ExportError::NotFound, &headers) })
        .method_not_allowed_fallback(|headers: HeaderMap| async move {
            route_error(ExportError::WrongMethod, &headers)
        })
        .with_state(Arc::new(Receiver {
            config,
            publisher,
            capacity: Arc::new(Semaphore::new(MAX_EXPORTS)),
        }))
}

fn route_error(error: ExportError, headers: &HeaderMap) -> Response {
    let encoding = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| Encoding::parse(value).ok())
        .unwrap_or(Encoding::Json);
    error.response(encoding)
}

async fn export<P: Publisher>(
    State(receiver): State<Arc<Receiver<P>>>,
    Extension(signal): Extension<Signal>,
    request: Request,
) -> Response {
    let mut types = request.headers().get_all(header::CONTENT_TYPE).iter();
    let Some(encoding) = types.next().and_then(|value| Encoding::parse(value).ok()) else {
        return ExportError::Unsupported.response(Encoding::Json);
    };
    if types.next().is_some() {
        return ExportError::Unsupported.response(encoding);
    }
    match receive(receiver, signal, encoding, request).await {
        Ok(rejected) => encoding.success(signal, rejected),
        Err(error) => error.response(encoding),
    }
}

fn check_headers(config: &Config, headers: &HeaderMap) -> Result<bool, ExportError> {
    if let Some(token) = &config.token {
        let mut auth = headers.get_all(header::AUTHORIZATION).iter();
        if !auth
            .next()
            .is_some_and(|value| token.accepts(value.as_bytes()))
            || auth.next().is_some()
        {
            return Err(ExportError::Unauthorized);
        }
    }
    let mut encodings = headers.get_all(header::CONTENT_ENCODING).iter();
    match (encodings.next(), encodings.next()) {
        (None, None) => Ok(false),
        (Some(value), None) if value.as_bytes().eq_ignore_ascii_case(b"identity") => Ok(false),
        (Some(value), None) if value.as_bytes().eq_ignore_ascii_case(b"gzip") => Ok(true),
        _ => Err(ExportError::Unsupported),
    }
}

async fn receive<P: Publisher>(
    receiver: Arc<Receiver<P>>,
    signal: Signal,
    encoding: Encoding,
    request: Request,
) -> Result<usize, ExportError> {
    let gzip = check_headers(&receiver.config, request.headers())?;
    let slot = receiver
        .capacity
        .clone()
        .try_acquire_owned()
        .map_err(|_| ExportError::Busy)?;
    let bytes = timeout(BODY_TIMEOUT, to_bytes(request.into_body(), MAX_BODY))
        .await
        .map_err(|_| ExportError::TimedOut)?
        .map_err(|_| ExportError::TooLarge)?;

    // The permit follows the blocking task so even a cancelled HTTP request
    // cannot leave an unaccounted decompression worker behind.
    let policy = receiver.clone();
    let (_slot, events) = tokio::task::spawn_blocking(move || {
        let inflated;
        let data = if gzip {
            inflated = inflate(&bytes)?;
            inflated.as_slice()
        } else {
            &bytes
        };
        project(signal, encoding, data, &policy.config.attributes).map(|events| (slot, events))
    })
    .await
    .map_err(|_| ExportError::Unavailable)??;
    deliver(&*receiver.publisher, receiver.config.topic(signal), events).await
}

/// Only a definite pre-admission rate-limit rejection is safe to retry.
/// The SDK currently exposes the broker's retry hint as error text.
fn retry_delay(error: ClientError) -> Option<Duration> {
    let ClientError::PublishFailed(message) = error else {
        return None;
    };
    let delay = message
        .strip_prefix("Rate limit exceeded, retry after ")?
        .strip_suffix("ms")?
        .parse::<u64>()
        .ok()?;
    Some(Duration::from_millis(delay.saturating_add(1)).min(PUBLISH_TIMEOUT))
}

async fn acknowledged(
    publisher: &impl Publisher,
    message: EmergentMessage,
) -> Result<(), ExportError> {
    while let Err(error) = publisher.publish(message.clone()).await {
        sleep(retry_delay(error).ok_or(ExportError::Unavailable)?).await;
    }
    Ok(())
}

async fn deliver(
    publisher: &impl Publisher,
    topic: &str,
    events: Vec<Value>,
) -> Result<usize, ExportError> {
    let deadline = Instant::now() + PUBLISH_TIMEOUT;
    let total = events.len();
    for (accepted, payload) in events.into_iter().enumerate() {
        let message = EmergentMessage::try_new(topic)
            .map_err(|_| ExportError::Unavailable)?
            .with_payload(payload);
        if !matches!(
            timeout_at(deadline, acknowledged(publisher, message)).await,
            Ok(Ok(()))
        ) {
            // OTLP exporters may retry a 503. Once a prefix is acknowledged,
            // report only the unacknowledged suffix as partial success.
            return if accepted == 0 {
                Err(ExportError::Unavailable)
            } else {
                Ok(total - accepted)
            };
        }
    }
    Ok(0)
}
