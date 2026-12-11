//! One transition for one key. The shared runtime delivers due actions before
//! any input at the deadline, including after a restart.

use std::collections::HashSet;
use std::num::{NonZeroU64, NonZeroUsize};

use keyed_handler::{Action, Change, Message, Output, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::Args;

#[derive(Serialize, Deserialize, Eq, PartialEq, Hash)]
struct ItemKey(Value);

impl ItemKey {
    fn parse(value: &Value) -> Result<Self> {
        match value {
            Value::String(_) | Value::Number(_) | Value::Bool(_) => Ok(Self(value.clone())),
            _ => Err("item keys must be non-null JSON scalars".into()),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Item {
    key: ItemKey,
    // A buffered item can become a conflict once its declaration arrives.
    message: Message,
}

#[derive(Serialize, Deserialize)]
enum Expectation {
    Pending,
    Count(NonZeroUsize),
    Declared {
        keys: Vec<ItemKey>,
        arm: Box<Message>,
    },
}

#[derive(Serialize, Deserialize)]
struct Bucket {
    expectation: Expectation,
    items: Vec<Item>,
    deadline: u64,
}

#[derive(Serialize, Deserialize)]
enum Row {
    Open(Bucket),
    Closed,
}

fn deadline(now: u64, delay: NonZeroU64) -> Result<u64> {
    now.checked_add(delay.get())
        .ok_or_else(|| "join deadline exceeds the supported timestamp range".into())
}

impl Bucket {
    fn expected(&self) -> Option<usize> {
        match &self.expectation {
            Expectation::Pending => None,
            Expectation::Count(count) => Some(count.get()),
            Expectation::Declared { keys, .. } => Some(keys.len()),
        }
    }

    fn origin(&self) -> Result<&Message> {
        match &self.expectation {
            Expectation::Declared { arm, .. } => Ok(arm),
            _ => self
                .items
                .first()
                .map(|item| &item.message)
                .ok_or_else(|| "stored join has no initiating message".into()),
        }
    }

    fn result(&self, key: &Value, timed_out: bool) -> Value {
        let results: Vec<_> = self
            .items
            .iter()
            .map(|item| item.message.payload())
            .collect();
        let mut details = json!({
            "key": key, "expected": self.expected(), "received": results.len(),
            "results": results, "timed_out": timed_out,
        });
        if let Expectation::Declared { keys, .. } = &self.expectation {
            let seen: HashSet<_> = self.items.iter().map(|i| &i.key).collect();
            details["missing"] = json!(
                keys.iter()
                    .filter(|k| !seen.contains(k))
                    .collect::<Vec<_>>()
            );
        }
        details
    }
}

impl Args {
    pub(super) fn transition(
        &self,
        key: &Value,
        state: Option<Value>,
        action: Action<'_>,
        now: u64,
    ) -> Result<Change> {
        let row = state.map(serde_json::from_value).transpose()?;
        match (row, action) {
            (Some(Row::Closed), Action::Input(msg)) => Ok(Change::keep().emit(Output::new(
                self.late_as.as_deref().unwrap_or(&self.common.error_as),
                msg,
                json!({"key": key, "reason": "closed"}),
            ))),
            (Some(Row::Open(bucket)), Action::Due { missed }) => {
                if matches!(bucket.expectation, Expectation::Pending) {
                    // A missing declaration is a producer error. No join was armed.
                    let mut change = Change::remove();
                    for item in &bucket.items {
                        change
                            .outputs
                            .push(self.conflict(key, &item.message, "missing_arm"));
                    }
                    Ok(change)
                } else {
                    let mut details = bucket.result(key, true);
                    details["late"] = json!(missed);
                    self.close(
                        now,
                        Output::new(&self.timeout_as, bucket.origin()?, details),
                    )
                }
            }
            (_, Action::Due { .. }) => Ok(Change::remove()),
            (row, Action::Input(msg)) => {
                let bucket = match row {
                    Some(Row::Open(bucket)) => bucket,
                    _ => Bucket {
                        expectation: Expectation::Pending,
                        items: vec![],
                        deadline: deadline(now, self.timeout_ms)?,
                    },
                };
                if self.arm_on.as_deref() == Some(msg.message_type.as_str()) {
                    self.arm(key, bucket, msg, now)
                } else {
                    self.item(key, bucket, msg, now)
                }
            }
        }
    }

    fn conflict(&self, key: &Value, msg: &Message, reason: &str) -> Output {
        Output::new(
            self.conflict_as.as_deref().unwrap_or(&self.common.error_as),
            msg,
            json!({"key": key, "reason": reason}),
        )
    }

    fn arm(&self, key: &Value, mut bucket: Bucket, msg: &Message, now: u64) -> Result<Change> {
        let keys = self
            .expect_items_field
            .as_ref()
            .ok_or("missing --expect-items-field")?
            .get(msg.payload())?
            .as_array()
            .ok_or("expected an array of item keys")?
            .iter()
            .map(ItemKey::parse)
            .collect::<Result<Vec<_>>>()?;
        let declared: HashSet<_> = keys.iter().collect();
        if declared.len() != keys.len() {
            return Err("expected item keys must be distinct".into());
        }
        if let Expectation::Declared { keys: previous, .. } = &bucket.expectation {
            return if previous.len() == keys.len() && previous.iter().all(|k| declared.contains(k))
            {
                Ok(Change::keep())
            } else {
                Ok(Change::keep().emit(self.conflict(key, msg, "different_set")))
            };
        }
        let mut conflicts = Vec::new();
        bucket.items.retain(|item| {
            let expected = declared.contains(&item.key);
            if !expected {
                conflicts.push(self.conflict(key, &item.message, "unexpected_item"));
            }
            expected
        });
        bucket.expectation = Expectation::Declared {
            keys,
            arm: Box::new(msg.clone()),
        };
        bucket.deadline = deadline(now, self.timeout_ms)?;
        let mut change = self.accept(key, bucket, msg, now, "armed")?;
        change.outputs.splice(..0, conflicts);
        Ok(change)
    }

    fn item(&self, key: &Value, mut bucket: Bucket, msg: &Message, now: u64) -> Result<Change> {
        let item_key = match &self.item_key {
            Some(path) => ItemKey::parse(path.get(msg.payload())?)?,
            None => ItemKey(json!(msg.id())),
        };
        let count = match &self.expect_field {
            Some(path) => Some(
                path.get(msg.payload())?
                    .as_u64()
                    .and_then(|v| usize::try_from(v).ok())
                    .and_then(NonZeroUsize::new)
                    .ok_or("expected a positive integer item count")?,
            ),
            None => self.expect,
        };
        match (&bucket.expectation, count) {
            (Expectation::Pending, Some(n)) => bucket.expectation = Expectation::Count(n),
            (Expectation::Count(previous), Some(n)) if *previous != n => {
                return Ok(Change::keep().emit(self.conflict(key, msg, "different_count")));
            }
            (Expectation::Declared { keys, .. }, _) if !keys.contains(&item_key) => {
                return Ok(Change::keep().emit(self.conflict(key, msg, "unexpected_item")));
            }
            _ => {}
        }
        if bucket.items.iter().any(|item| item.key == item_key) {
            return Ok(Change::keep());
        }
        bucket.items.push(Item {
            key: item_key,
            message: msg.clone(),
        });
        let event = if bucket.expected().is_some() {
            "received"
        } else {
            "buffered"
        };
        self.accept(key, bucket, msg, now, event)
    }

    fn accept(
        &self,
        key: &Value,
        bucket: Bucket,
        msg: &Message,
        now: u64,
        event: &str,
    ) -> Result<Change> {
        // All admitted items are distinct, and in declared mode each belongs
        // to the expected set, so equality proves exact membership.
        if bucket.expected() == Some(bucket.items.len()) {
            return self.close(
                now,
                Output::new(&self.publish_as, msg, bucket.result(key, false)),
            );
        }
        let output = self.changed_as.as_ref().map(|topic| Output::new(topic, msg, json!({
            "key": key, "event": event, "received": bucket.items.len(), "expected": bucket.expected(),
        })));
        let deadline = bucket.deadline;
        let state = serde_json::to_value(Row::Open(bucket))?;
        let mut change = Change::put(state, Some(deadline));
        change.outputs.extend(output);
        Ok(change)
    }

    fn close(&self, now: u64, output: Output) -> Result<Change> {
        // Never lose a completed result if retention overflows the timestamp.
        let ttl = self.closed_ttl_ms.unwrap_or(self.timeout_ms);
        let expires = now.saturating_add(ttl.get());
        let state = serde_json::to_value(Row::Closed)?;
        Ok(Change::put(state, Some(expires)).emit(output))
    }
}
