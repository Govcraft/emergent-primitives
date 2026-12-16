//! The normal subscription wakes readers. Only the broker's private replay
//! reply advances a cursor, even if an IPC push was dropped during a burst.
use crate::config::{Access, required};
use acton_reactive::ipc::{IpcClient, IpcClientConfig, IpcEnvelope, IpcResponse, protocol::Format};
use emergent_client::{
    EmergentMessage, EmergentSink, MessageStream,
    types::{CorrelationId, MessageId},
};
use rmcp::ErrorData;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{io, path::Path, time::Duration};
use tokio::{sync::watch, time::timeout};

#[derive(Deserialize)]
pub struct Entry {
    pub sequence: u64,
    pub source_verified: bool,
    pub message: EmergentMessage,
}

#[derive(Deserialize)]
pub struct Page {
    pub store_id: String,
    pub head: u64,
    pub evicted_through: u64,
    pub events: Vec<Entry>,
    pub more: bool,
}

pub struct Fabric {
    pub access: Access,
    broker: IpcClient,
    pub changes: watch::Receiver<()>,
}

pub fn unavailable() -> ErrorData {
    ErrorData::internal_error("Emergent replay unavailable", None)
}

impl Fabric {
    pub async fn connect(
        access: Access,
        changes: watch::Receiver<()>,
    ) -> io::Result<(Self, MessageStream)> {
        let socket = required("EMERGENT_SOCKET")?;
        let broker = IpcClient::connect_with_config(
            Path::new(&socket),
            IpcClientConfig {
                format: Format::MessagePack,
                ..IpcClientConfig::default()
            },
        )
        .await
        .map_err(io::Error::other)?;
        // Fail before the handler signals readiness if the engine cannot
        // enforce the grant or has no durable replay support.
        query(&broker, json!({"topics": access.topics})).await
            .map_err(|_| io::Error::other("EventReplay unavailable. Check the engine version and [engine].replay_readers grant"))?;
        let stream = EmergentSink::messages(&access.name, access.topics.clone())
            .await
            .map_err(io::Error::other)?;
        Ok((
            Self {
                access,
                broker,
                changes,
            },
            stream,
        ))
    }

    pub async fn publish(&self, message: EmergentMessage) -> Result<(), ErrorData> {
        // This is the SDK's acknowledged publish envelope. Use the raw
        // response here because publish_ack in 0.16 drops the error code.
        let message = message
            .try_with_source(&self.access.name)
            .map_err(|_| unavailable())?;
        let reply = request(&self.broker, "EmergentMessage", json!({"inner": message}))
            .await
            .ok_or_else(|| {
                ErrorData::internal_error(
                    "Emergent did not acknowledge the publish. Delivery is uncertain",
                    None,
                )
            })?;
        if !reply.success || reply.error.is_some() || reply.error_code.is_some() {
            return Err(ErrorData::internal_error(
                "Emergent rejected the publish",
                None,
            ));
        }
        Ok(())
    }

    pub async fn scan(&self, topic: &str, after: Option<u64>) -> Result<Page, ErrorData> {
        let mut body = json!({"topics":[topic]});
        if let Some(sequence) = after {
            body["after"] = sequence.into();
        }
        let page = query(&self.broker, body).await?;
        if page
            .events
            .iter()
            .any(|row| row.message.message_type.as_str() != topic)
        {
            return Err(unavailable());
        }
        Ok(page)
    }

    pub async fn get(&self, id: &MessageId) -> Result<Entry, ErrorData> {
        let page = query(&self.broker, json!({"topics":self.access.topics,"id":id})).await?;
        page.events
            .into_iter()
            .find(|row| &row.message.id == id && self.allowed(&row.message))
            .ok_or_else(|| ErrorData::invalid_params("No visible event with this ID", None))
    }

    pub async fn trace(
        &self,
        correlation: &CorrelationId,
        after: Option<u64>,
    ) -> Result<Page, ErrorData> {
        let mut body = json!({"topics":self.access.topics,"correlation_id":correlation});
        if let Some(sequence) = after {
            body["after"] = sequence.into();
        }
        let page = query(&self.broker, body).await?;
        if page.events.iter().any(|row| {
            !self.allowed(&row.message) || row.message.correlation_id.as_ref() != Some(correlation)
        }) {
            return Err(unavailable());
        }
        Ok(page)
    }

    fn allowed(&self, message: &EmergentMessage) -> bool {
        self.access
            .topics
            .iter()
            .any(|t| t == message.message_type.as_str())
    }
}

/// Acton rejects RATE_LIMITED frames before dispatch. Retry only that
/// response, with a fresh transport ID and the same Emergent message ID.
/// Losing a reply, even at the deadline, must never repeat a proposal.
async fn request(client: &IpcClient, kind: &str, body: Value) -> Option<IpcResponse> {
    timeout(Duration::from_secs(5), async {
        let mut pause = Duration::from_millis(12);
        loop {
            let frame = IpcEnvelope::new_request("message_broker", kind, body.clone());
            let reply = client.request(frame).await.ok()?;
            if reply.success || reply.error_code.as_deref() != Some("RATE_LIMITED") {
                return Some(reply);
            }
            tokio::time::sleep(pause).await;
            pause = (pause * 2).min(Duration::from_millis(250));
        }
    })
    .await
    .ok()?
}

async fn query(client: &IpcClient, body: Value) -> Result<Page, ErrorData> {
    let reply = request(client, "EventReplay", body)
        .await
        .ok_or_else(unavailable)?;
    if !reply.success || reply.error.is_some() || reply.error_code.is_some() {
        return Err(unavailable());
    }
    let page: Page = serde_json::from_value(reply.payload.ok_or_else(unavailable)?)
        .map_err(|_| unavailable())?;
    if page.store_id.is_empty()
        || page.evicted_through > page.head
        || (page.more && page.events.is_empty())
        || page.events.iter().any(|e| e.sequence > page.head)
        || page
            .events
            .windows(2)
            .any(|pair| pair[0].sequence >= pair[1].sequence)
    {
        return Err(unavailable());
    }
    Ok(page)
}
