//! One long-lived, operator-configured SEP-3415 subscription per source.
mod config;

use acton_mcp::{
    ConfigConnector, EventError, EventUpdate, McpConnector, McpErrorKind, McpEvent, McpService,
    RunningEvents,
};
use clap::Parser;
use config::Args;
use emergent_client::{
    EmergentMessage, EmergentSource,
    helpers::{ShutdownReceiver, run_source},
    types::MessageType,
};
use serde_json::json;
use std::{sync::Arc, time::Duration};
use tokio::time::sleep;

struct Topics {
    event: MessageType,
    gap: MessageType,
    error: MessageType,
}

impl Topics {
    fn new(names: &[String]) -> Result<Self, &'static str> {
        let [event, gap, error] = names else {
            return Err("Declare event, gap and error topics");
        };
        let parse = |name: &str| MessageType::new(name).map_err(|_| "Invalid output topic");
        let (event, gap, error) = (parse(event)?, parse(gap)?, parse(error)?);
        if event == gap || event == error || gap == error {
            return Err("Output topics must be distinct");
        }
        Ok(Self { event, gap, error })
    }

    // In particular, data.topic, data.type and data.correlation_id are just
    // fields inside the data object. They cannot modify the Emergent envelope.
    fn message(&self, name: &str, update: EventUpdate) -> EmergentMessage {
        let (topic, payload) = match update {
            EventUpdate::Occurrence(event) => {
                let mut payload = json!({
                    "name":name, "event_id":event.event_id,
                    "timestamp":event.timestamp, "data":event.data
                });
                if let Some(cursor) = event.cursor {
                    payload["cursor"] = cursor.into();
                }
                if let Some(meta) = event.meta {
                    payload["_meta"] = meta.into();
                }
                (&self.event, payload)
            }
            EventUpdate::Gap => (&self.gap, json!({"name":name,"truncated":true})),
            EventUpdate::Error { error, retryable } => (
                &self.error,
                json!({
                    "name":name, "error":error, "retryable":retryable
                }),
            ),
            _ => (
                &self.error,
                json!({"name":name,"error":"unknown_update","retryable":false}),
            ),
        };
        EmergentMessage::new(topic.as_str()).with_payload(payload)
    }
}

struct Publisher {
    source: EmergentSource,
    topics: Topics,
}

impl Publisher {
    async fn forward(&self, event: McpEvent) -> bool {
        let msg = self.topics.message(&event.name, event.update);
        self.source.publish_ack(msg).await.is_ok()
    }

    async fn startup_failure(
        &self,
        name: &str,
        error: EventError,
        retryable: bool,
    ) -> Result<(), String> {
        let msg = self
            .topics
            .message(name, EventUpdate::Error { error, retryable });
        self.source
            .publish_ack(msg)
            .await
            .map_err(|_| "Could not publish the MCP failure".to_string())
    }
}

async fn open(
    connector: &ConfigConnector,
    publisher: Arc<Publisher>,
) -> Result<(McpService, RunningEvents), EventError> {
    let plan = connector.events().ok_or(EventError::InvalidParams)?;
    let service = connector
        .connect()
        .await
        .map_err(|error| match error.kind() {
            McpErrorKind::EventDiscovery { error, .. } => *error,
            McpErrorKind::InvalidConfig { .. } => EventError::InvalidParams,
            _ => EventError::Disconnected,
        })?;
    let result = plan
        .start(&service, move |event| {
            let publisher = publisher.clone();
            async move { publisher.forward(event).await }
        })
        .await;
    match result {
        Ok(running) => Ok((service, running)),
        Err(error) => {
            let _ = service.cancel().await;
            Err(error)
        }
    }
}

async fn run(
    connector: ConfigConnector,
    event_name: String,
    publisher: Arc<Publisher>,
    mut shutdown: ShutdownReceiver,
) -> Result<(), String> {
    // The engine sends SIGTERM and the SDK watches for an IPC disconnect.
    // Interactive runs should also unregister callbacks on Ctrl+C.
    let stop = async move {
        tokio::select! {
            _ = shutdown.changed() => {},
            _ = tokio::signal::ctrl_c() => {},
        }
    };
    tokio::pin!(stop);
    let mut failures = 0;
    loop {
        let opened = tokio::select! {
            biased;
            _ = &mut stop => return Ok(()),
            result = open(&connector, publisher.clone()) => result,
        };
        match opened {
            Ok((service, mut events)) => {
                let started = tokio::time::Instant::now();
                let failure = tokio::select! {
                    biased;
                    _ = &mut stop => None,
                    failure = events.failure() => Some(failure.unwrap_or(EventError::Delivery)),
                };
                events.shutdown().await;
                let _ = service.cancel().await;
                // The worker already reported the terminal update. A closed
                // transport needs a new session, with the same checkpoint.
                match failure {
                    None => return Ok(()),
                    Some(EventError::Disconnected) => {
                        if started.elapsed() >= Duration::from_secs(60) {
                            failures = 0;
                        }
                    }
                    Some(error) => return Err(error.to_string()),
                }
            }
            Err(error) => {
                let retry = error.is_retryable();
                publisher.startup_failure(&event_name, error, retry).await?;
                if !retry {
                    return Err(error.to_string());
                }
            }
        }
        let delay = Duration::from_secs(1 << failures.min(5));
        failures = u32::saturating_add(failures, 1);
        tokio::select! {
            _ = &mut stop => return Ok(()),
            _ = sleep(delay) => {}
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    let name = std::env::var("EMERGENT_NAME").unwrap_or_else(|_| "mcp-source".into());
    let topics = args.topics();
    let config = args.config(&name)?;
    let Some(subscription) = config.events.get("source") else {
        let connector = ConfigConnector::new(&name, config).with_event_discovery();
        let service = connector.connect().await?;
        let result = acton_mcp::events::list_events(service.peer()).await;
        let _ = service.cancel().await;
        let events = result?;
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({"events":events}))?
        );
        return Ok(());
    };
    let topics = topics?;
    let event_name = subscription.name.clone();
    let connector = ConfigConnector::new(&name, config);
    run_source(Some(&name), move |source, shutdown| {
        run(
            connector,
            event_name,
            Arc::new(Publisher { source, topics }),
            shutdown,
        )
    })
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests;
