//! One live counter per key. Deadlines use arrival time. Reported timestamps
//! come from the original envelopes, which can arrive out of order.

use crate::Args;
use emergent_client::{
    EmergentMessage,
    types::{CorrelationId, MessageId, Timestamp},
};
use keyed_handler::Path;
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    num::NonZeroU32,
    time::Duration,
};
use tokio::time::Instant;

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum Problem {
    MissingKey,
    InvalidKey,
    InvalidBreakdown,
    TopicTooLong,
    Capacity,
    BucketLimit,
    Late,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Reason {
    Idle,
    Final,
    Shutdown,
}

/// Keep the component types and boundaries, never a concatenated string.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
struct Fields(Vec<Value>);

impl Fields {
    fn read(paths: &[Path], payload: &Value, required: bool) -> Result<Self, Problem> {
        let mut values = Vec::with_capacity(paths.len());
        let mut remaining = 512usize;
        for path in paths {
            let value = match path.get(payload) {
                Ok(value) => value,
                Err(_) if required => return Err(Problem::MissingKey),
                Err(_) => &Value::Null,
            };
            match value {
                Value::String(s) if s.len() <= remaining => remaining -= s.len(),
                Value::Null | Value::Bool(_) | Value::Number(_) => {}
                _ if required => return Err(Problem::InvalidKey),
                _ => return Err(Problem::InvalidBreakdown),
            }
            values.push(value.clone());
        }
        Ok(Self(values))
    }

    fn key(paths: &[Path], input: &EmergentMessage) -> Result<Self, Problem> {
        if paths.is_empty() {
            let id = input.correlation_id.as_ref().ok_or(Problem::MissingKey)?;
            Ok(Self(vec![json!(id)]))
        } else {
            Self::read(paths, &input.payload, true)
        }
    }
}

#[derive(Serialize)]
struct Row {
    topic: String,
    values: Fields,
    count: u64,
}

struct Group {
    counts: BTreeMap<String, u64>,
    breakdown: Vec<Row>,
    skipped: u64,
    first: Timestamp,
    last: Timestamp,
    cause: MessageId,
    correlation: Option<CorrelationId>,
    deadline: Option<(Instant, Reason)>,
}

impl Group {
    fn new(input: &EmergentMessage) -> Self {
        Self {
            counts: BTreeMap::new(),
            breakdown: Vec::new(),
            skipped: 0,
            first: input.timestamp_ms,
            last: input.timestamp_ms,
            cause: input.id.clone(),
            correlation: input.correlation_id.clone(),
            deadline: None,
        }
    }

    /// Check both limits before changing either total.
    fn count(
        &mut self,
        input: &EmergentMessage,
        fields: Fields,
        limit: usize,
    ) -> Result<(), Problem> {
        let topic = input.message_type.as_str();
        if self.counts.len() >= limit && !self.counts.contains_key(topic) {
            return Err(Problem::BucketLimit);
        }
        if !fields.0.is_empty() {
            let full = self.breakdown.len() >= limit;
            let found = self
                .breakdown
                .iter_mut()
                .find(|row| row.topic == topic && row.values == fields);
            match found {
                Some(row) => row.count += 1,
                None if full => return Err(Problem::BucketLimit),
                None => self.breakdown.push(Row {
                    topic: topic.to_owned(),
                    values: fields,
                    count: 1,
                }),
            }
        }
        *self.counts.entry(topic.to_owned()).or_default() += 1;
        self.first = self.first.min(input.timestamp_ms);
        self.last = self.last.max(input.timestamp_ms);
        self.cause = input.id.clone();
        // Payload keys may deliberately group events from unrelated traces.
        if self.correlation != input.correlation_id {
            self.correlation = None;
        }
        Ok(())
    }

    fn summary(self, args: &Args, key: Fields, reason: Reason) -> EmergentMessage {
        let mut details = json!({
            "key": key,
            "counts": self.counts,
            "first_ms": self.first,
            "last_ms": self.last,
            "reason": reason,
            "skipped": self.skipped,
        });
        if !args.count_by.is_empty() {
            details["breakdown"] = json!(self.breakdown);
        }
        EmergentMessage::new(args.publish_as.as_str())
            .with_causation_from_message(&self.cause)
            .with_correlation_id_option(self.correlation.as_ref())
            .with_payload(json!({"tally": details}))
    }
}

fn millis(value: NonZeroU32) -> Duration {
    Duration::from_millis(value.get().into())
}

pub(crate) struct Tally<'a> {
    args: &'a Args,
    open: HashMap<Fields, Group>,
    // One current deadline per timed key, even when a busy key keeps moving.
    deadlines: BTreeMap<Instant, HashSet<Fields>>,
    closed: HashSet<Fields>,
    expiry: VecDeque<(Instant, Fields)>,
}

impl<'a> Tally<'a> {
    pub(crate) fn new(args: &'a Args) -> Self {
        Self {
            args,
            open: HashMap::new(),
            deadlines: BTreeMap::new(),
            closed: HashSet::new(),
            expiry: VecDeque::new(),
        }
    }

    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        let close = self.deadlines.first_key_value().map(|(at, _)| *at);
        let forget = self.expiry.front().map(|(at, _)| *at);
        close.into_iter().chain(forget).min()
    }

    pub(crate) fn advance(&mut self, now: Instant) -> Vec<EmergentMessage> {
        let mut output = Vec::new();
        while let Some(entry) = self.deadlines.first_entry() {
            if *entry.key() > now {
                break;
            }
            for key in entry.remove() {
                if let Some(group) = self.open.remove(&key)
                    && let Some((_, reason)) = group.deadline
                {
                    output.push(group.summary(self.args, key.clone(), reason));
                    self.closed.insert(key.clone());
                    self.expiry
                        .push_back((now + millis(self.args.closed_ttl_ms), key));
                }
            }
        }
        while self
            .expiry
            .front()
            .is_some_and(|(at, _)| *at <= now || self.expiry.len() > self.args.max_groups.get())
        {
            if let Some((_, key)) = self.expiry.pop_front() {
                self.closed.remove(&key);
            }
        }
        output
    }

    pub(crate) fn observe(
        &mut self,
        now: Instant,
        input: &EmergentMessage,
    ) -> Vec<EmergentMessage> {
        let mut outputs = self.advance(now);
        let final_event = self.args.close_on.as_ref() == Some(&input.message_type);
        if let Err(kind) = self.record(now, input, final_event) {
            outputs.push(
                EmergentMessage::new(self.args.error_as.as_str())
                    .with_causation_from_message(&input.id)
                    .with_correlation_id_option(input.correlation_id.as_ref())
                    .with_payload(json!({"tally":{"kind":kind,"source":input.id}})),
            );
        }
        if final_event && self.args.grace_ms.is_none() {
            outputs.extend(self.advance(now));
        }
        outputs
    }

    fn record(
        &mut self,
        now: Instant,
        input: &EmergentMessage,
        final_event: bool,
    ) -> Result<(), Problem> {
        let key = Fields::key(&self.args.key, input)?;
        if self.closed.contains(&key) {
            return Err(Problem::Late);
        }
        if self.open.len() >= self.args.max_groups.get() && !self.open.contains_key(&key) {
            return Err(Problem::Capacity);
        }
        let values = if input.message_type.as_str().len() > 256 {
            Err(Problem::TopicTooLong)
        } else {
            Fields::read(&self.args.count_by, &input.payload, false)
        };
        let counted = values.and_then(|fields| {
            self.open
                .entry(key.clone())
                .or_insert_with(|| Group::new(input))
                .count(input, fields, self.args.max_buckets.get().into())
        });
        if let Err(problem) = counted {
            if let Some(group) = self.open.get_mut(&key) {
                group.skipped += 1;
                // A saturated counter must still release its key on the final
                // signal, even when it cannot add the final topic to its totals.
                if final_event {
                    self.arm(now, key, true);
                }
            }
            return Err(problem);
        }
        self.arm(now, key, final_event);
        Ok(())
    }

    fn arm(&mut self, now: Instant, key: Fields, final_event: bool) {
        let Some(group) = self.open.get_mut(&key) else {
            return;
        };
        match group.deadline {
            Some((_, Reason::Final)) => return,
            Some((at, _)) => {
                if let Some(keys) = self.deadlines.get_mut(&at) {
                    keys.remove(&key);
                    if keys.is_empty() {
                        self.deadlines.remove(&at);
                    }
                }
            }
            None => {}
        }
        group.deadline = if final_event {
            Some((
                now + self.args.grace_ms.map(millis).unwrap_or_default(),
                Reason::Final,
            ))
        } else {
            self.args.idle_ms.map(|ms| (now + millis(ms), Reason::Idle))
        };
        if let Some((at, _)) = group.deadline {
            self.deadlines.entry(at).or_default().insert(key);
        }
    }

    pub(crate) fn shutdown(self) -> impl Iterator<Item = EmergentMessage> + 'a {
        self.open
            .into_iter()
            .map(move |(key, group)| group.summary(self.args, key, Reason::Shutdown))
    }
}
