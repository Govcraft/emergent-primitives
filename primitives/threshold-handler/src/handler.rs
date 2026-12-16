//! Decode a complete frame before applying it. Propagate provenance without
//! retaining the full input payload in memory for the life of a key.

use crate::{
    Args, Error, Event,
    window::{Crossing, Detector, Sample, Trigger},
};
use emergent_client::{
    EmergentMessage, StreamEvent, StreamId,
    types::{CorrelationId, MessageId},
};
use keyed_handler::Path;
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Clone)]
struct Context {
    id: MessageId,
    correlation: Option<CorrelationId>,
    stream_index: Option<u64>,
    item_index: Option<usize>,
}

fn scalar(path: &Path, item: &Value) -> Result<Value, Error> {
    let value = path.get(item).map_err(|e| Error(e.to_string()))?;
    match value {
        Value::Bool(_) | Value::Number(_) | Value::String(_) => Ok(value.clone()),
        _ => Err(Error(format!("expected a scalar at {}", path.source()))),
    }
}

impl Args {
    fn samples(
        &self,
        message: &EmergentMessage,
        stream_index: Option<u64>,
    ) -> Result<Vec<(Sample, Context)>, Error> {
        if stream_index.is_none()
            && message
                .metadata
                .as_ref()
                .is_some_and(|meta| meta.get("stream").is_some())
        {
            return Err(Error("indexed frames require --stream-timeout-ms".into()));
        }
        let sample = |item: &Value, item_index| {
            let key = self
                .key
                .iter()
                .map(|path| scalar(path, item))
                .collect::<Result<_, _>>()?;
            let contributor = self
                .item_key
                .as_ref()
                .map(|path| scalar(path, item))
                .transpose()?;
            let context = Context {
                id: message.id.clone(),
                correlation: message.correlation_id.clone(),
                stream_index,
                item_index,
            };
            Ok((Sample { key, contributor }, context))
        };
        let batch = match &self.items {
            Some(path) => path
                .get(&message.payload)
                .map_err(|e| Error(e.to_string()))?,
            None => &message.payload,
        };
        if let Some(items) = batch.as_array() {
            items
                .iter()
                .enumerate()
                .map(|(index, item)| {
                    sample(item, Some(index))
                        .map_err(|e: Error| Error(format!("item {index}: {e}")))
                })
                .collect()
        } else if let Some(path) = &self.items {
            Err(Error(format!("expected an array at {}", path.source())))
        } else {
            Ok(vec![sample(batch, None)?])
        }
    }

    fn output(&self, stream: Option<&StreamId>, hit: Crossing<Context>) -> EmergentMessage {
        let width = self.rule.width();
        let mut details = json!({
            "key": &*hit.key,
            "current": hit.current,
            "previous": hit.previous,
            "previous_start_ms": hit.end_ms.saturating_sub(2 * width),
            "current_start_ms": hit.end_ms.saturating_sub(width),
            "end_ms": hit.end_ms,
            "trigger": match hit.trigger { Trigger::Input => "input", Trigger::Expiry => "expiry" },
            "source": hit.context.id,
        });
        if let Some(item) = hit.context.item_index {
            details["item_index"] = json!(item);
        }
        if let Some(id) = stream {
            details["stream_id"] = json!(id.as_str());
            details["index"] = json!(hit.context.stream_index);
        }
        EmergentMessage::new(self.publish_as.as_str())
            .with_causation_from_message(&hit.context.id)
            .with_correlation_id_option(hit.context.correlation.as_ref())
            .with_payload(json!({"threshold": details}))
    }

    fn error(
        &self,
        stream: Option<&StreamId>,
        message: Option<&EmergentMessage>,
        mut details: Value,
    ) -> EmergentMessage {
        let mut error = EmergentMessage::new(self.error_as.as_str());
        if let Some(id) = stream {
            details["stream_id"] = json!(id.as_str());
        }
        if let Some(input) = message {
            details["source"] = json!(input.id);
            error = error
                .with_causation_from_message(&input.id)
                .with_correlation_id_option(input.correlation_id.as_ref());
        }
        error.with_payload(json!({"threshold": details}))
    }
}

pub(crate) struct Handler {
    args: Args,
    runs: BTreeMap<Option<StreamId>, Detector<Context>>,
}

impl Handler {
    pub fn new(args: Args) -> Self {
        Self {
            args,
            runs: BTreeMap::new(),
        }
    }

    pub fn next_deadline(&self) -> Option<u64> {
        self.runs.values().filter_map(Detector::next_deadline).min()
    }

    /// Advance all active runs, including idle ones, before the input at now.
    pub fn process(&mut self, now: u64, event: Option<Event>) -> Vec<EmergentMessage> {
        let mut out = Vec::new();
        self.runs.retain(|id, run| {
            out.extend(
                run.advance(now)
                    .into_iter()
                    .map(|hit| self.args.output(id.as_ref(), hit)),
            );
            run.next_deadline().is_some()
        });
        match event {
            None => {}
            Some(Event::Ordinary(message)) => self.input(now, None, None, message, &mut out),
            Some(Event::Indexed(StreamEvent::Chunk {
                stream_id,
                index,
                message,
            })) => {
                self.input(now, Some(stream_id), Some(index), message, &mut out);
            }
            Some(Event::Indexed(event)) => {
                let stream = Some(event.stream_id().clone());
                self.runs.remove(&stream);
                let mut message = None;
                let details = match &event {
                    StreamEvent::Gap {
                        expected, received, ..
                    } => json!({
                        "kind": "gap", "expected": expected, "received": received,
                    }),
                    StreamEvent::Timeout { expected, .. } => json!({
                        "kind": "timeout", "expected": expected,
                    }),
                    StreamEvent::End {
                        error: Some(error),
                        message: input,
                        ..
                    } => {
                        message = input.as_ref();
                        json!({"kind": "interrupted", "reason": error})
                    }
                    _ => return out,
                };
                out.push(self.args.error(stream.as_ref(), message, details));
            }
        }
        out
    }

    fn input(
        &mut self,
        now: u64,
        stream: Option<StreamId>,
        index: Option<u64>,
        message: EmergentMessage,
        out: &mut Vec<EmergentMessage>,
    ) {
        let samples = match self.args.samples(&message, index) {
            Ok(items) if items.is_empty() => return,
            Ok(items) => items,
            Err(error) => {
                if stream.is_some() {
                    self.runs.remove(&stream);
                }
                out.push(self.args.error(
                    stream.as_ref(),
                    Some(&message),
                    json!({"kind":"invalid_input", "reason":error.to_string()}),
                ));
                return;
            }
        };
        let run = self
            .runs
            .entry(stream.clone())
            .or_insert_with(|| Detector::new(self.args.rule));
        out.extend(
            run.ingest(now, samples)
                .into_iter()
                .map(|hit| self.args.output(stream.as_ref(), hit)),
        );
    }
}
