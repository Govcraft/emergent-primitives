//! A read projection. Only get_event crosses the payload boundary.
use crate::{
    config::{Access, valid_text},
    fabric::Entry,
};
use chrono::{DateTime, SecondsFormat};
use emergent_client::{EmergentMessage, types::CorrelationId};
use rmcp::ErrorData;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

pub fn invalid_arguments() -> ErrorData {
    ErrorData::invalid_params("Invalid arguments for this operation", None)
}

pub fn digest(value: &Value) -> String {
    hex::encode(Sha256::digest(value.to_string().as_bytes()))
}

pub fn descriptor(name: &str) -> Value {
    json!({
        "name":name, "delivery":["push"],
        "description":"An approved Emergent event. Use get_event to read its untrusted payload.",
        "inputSchema":{
            "type":"object", "additionalProperties":false,
            "properties":{
                "correlation_id":{"type":"string","description":"Exact Emergent correlation ID."},
                "fields":{
                    "type":"object","maxProperties":16,
                    "description":"All pairs must match. Keys are top-level payload fields or JSON pointers such as /sender/domain.",
                    "additionalProperties":{"type":["string","boolean","number","null"]}
                }
            }
        },
        "payloadSchema":{
            "type":"object", "additionalProperties":false,
            "required":["topic","source","source_verified","correlation_id","causation_id","verified_agent"],
            "properties":{
                "topic":{"type":"string","const":name},
                "source":{"type":"string"},
                "source_verified":{"type":"boolean"},
                "correlation_id":{"type":["string","null"]},
                "causation_id":{"type":["string","null"]},
                "verified_agent":{
                    "type":["object","null"],"additionalProperties":false,
                    "required":["uri","issuer","token_id"],
                    "properties":{"uri":{"type":"string"},"issuer":{"type":"string"},"token_id":{"type":"string"}}
                }
            }
        }
    })
}

// Read only the broker-reserved field. Never promote a claimed URI from the
// payload, or echo arbitrary keys from metadata, even on the fetch path.
fn provenance(message: &EmergentMessage) -> Option<Value> {
    let agent = message.metadata.as_ref()?.get("verified_agent")?;
    let text = |key: &str| agent.get(key)?.as_str().filter(|s| valid_text(s));
    let issuer = text("issuer")?;
    let uri = text("uri")?;
    let (authority, subject) = uri.strip_prefix("agent://")?.split_once('/')?;
    if issuer != authority || subject.is_empty() {
        return None;
    }
    Some(json!({"uri":uri,"issuer":issuer,"token_id":text("token_id")?}))
}

pub fn occurrence(entry: &Entry) -> Result<Value, ErrorData> {
    let message = &entry.message;
    let time = i64::try_from(message.timestamp_ms.as_millis())
        .ok()
        .and_then(DateTime::from_timestamp_millis)
        .ok_or_else(|| ErrorData::internal_error("Invalid event timestamp", None))?;
    Ok(json!({
        "eventId":message.id, "name":message.message_type,
        "timestamp":time.to_rfc3339_opts(SecondsFormat::Millis, true),
        "data":{
            "topic":message.message_type, "source":message.source,"source_verified":entry.source_verified,
            "correlation_id":message.correlation_id, "causation_id":message.causation_id,
            "verified_agent":if entry.source_verified {provenance(message)} else {None}
        }
    }))
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Filter {
    #[serde(default)]
    fields: BTreeMap<String, Value>,
    #[serde(default, deserialize_with = "present_correlation")]
    correlation_id: Option<CorrelationId>,
}

fn present_correlation<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<CorrelationId>, D::Error> {
    CorrelationId::deserialize(d).map(Some)
}

impl Filter {
    pub fn matches(&self, message: &EmergentMessage) -> bool {
        self.correlation_id
            .as_ref()
            .is_none_or(|id| message.correlation_id.as_ref() == Some(id))
            && self.fields.iter().all(|(key, target)| {
                let found = if key.starts_with('/') {
                    message.payload.pointer(key)
                } else {
                    message.payload.get(key)
                };
                found == Some(target)
            })
    }

    fn valid(&self) -> bool {
        self.fields.len() <= 16
            && self.fields.iter().all(|(key, value)| {
                valid_text(key)
                    && !value.is_object()
                    && !value.is_array()
                    && value.as_str().is_none_or(|s| s.len() <= 1024)
            })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Subscription {
    pub name: String,
    #[serde(default)]
    pub arguments: Filter,
    pub cursor: Option<String>,
    pub max_age_ms: Option<u64>,
    pub heartbeat_ms: Option<u64>,
}

impl Subscription {
    pub fn parse(params: Option<Value>, access: &Access) -> Result<Self, ErrorData> {
        // Serde also accepts positional arrays for structs. An empty array
        // must not silently become an unconstrained filter.
        let params = params
            .filter(Value::is_object)
            .ok_or_else(invalid_arguments)?;
        if params
            .get("arguments")
            .is_some_and(|args| !args.is_object())
        {
            return Err(invalid_arguments());
        }
        let subscription: Self = serde_json::from_value(params).map_err(|_| invalid_arguments())?;
        if !access.topics.contains(&subscription.name) {
            return Err(ErrorData::new(
                rmcp::model::ErrorCode(-32023),
                "Event not found",
                None,
            ));
        }
        if !subscription.arguments.valid() || subscription.heartbeat_ms == Some(0) {
            return Err(invalid_arguments());
        }
        Ok(subscription)
    }

    pub fn scope(&self, access: &Access) -> String {
        digest(&json!([
            access.name,
            access.principal,
            self.name,
            self.arguments
        ]))
    }
}

/// Stable across a restart, scoped to the endpoint, topic and filter.
/// The cursor is a position, never a grant. All reads are authorized anew.
pub struct Cursor<'a> {
    pub store: &'a str,
    pub sequence: u64,
}

impl<'a> Cursor<'a> {
    pub fn parse(token: &'a str, scope: &str) -> Result<Self, ErrorData> {
        let mut parts = token.split(':');
        let store = parts
            .next()
            .filter(|s| !s.is_empty())
            .ok_or_else(invalid_arguments)?;
        let binding = parts.next().ok_or_else(invalid_arguments)?;
        let sequence = parts
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|&seq| i64::try_from(seq).is_ok())
            .ok_or_else(invalid_arguments)?;
        if parts.next().is_some() || binding != scope {
            return Err(invalid_arguments());
        }
        Ok(Self { store, sequence })
    }
    pub fn encode(&self, scope: &str) -> String {
        format!("{}:{}:{}", self.store, scope, self.sequence)
    }
}
