//! Forward the first occurrence of each key within a fixed window.

use std::{num::NonZeroUsize, process::ExitCode};

use clap::Parser;
use keyed_handler::{Action, Change, Common, Machine, Message, Output, Result, run};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Forward the first occurrence of each key within a fixed window.
#[derive(Debug, Parser)]
struct Args {
    #[command(flatten)]
    common: Common,

    /// Candidate input topic (repeatable)
    #[arg(short, long, required = true)]
    subscribe: Vec<String>,

    /// Remember a key for this many milliseconds from first sight, or 0 until forgotten or evicted
    #[arg(long)]
    ttl_ms: u64,

    /// Forward the first occurrence of each key here
    #[arg(long)]
    publish_as: String,

    /// Report duplicates here (silent by default)
    #[arg(long)]
    duplicate_as: Option<String>,

    /// Clear the key in a message on this topic (repeatable)
    #[arg(long)]
    forget_on: Vec<String>,

    /// Report forgotten and expired keys here
    #[arg(long)]
    changed_as: Option<String>,

    /// Evict the least recently used key when this many keys are remembered
    #[arg(long, default_value = "100000")]
    max_keys: NonZeroUsize,
}

#[derive(Serialize, Deserialize)]
struct Seen {
    first_at_ms: u64,
    expires_at_ms: Option<u64>,
    // Only expiry notifications need the original payload after the first publication.
    expiry_trigger: Option<Message>,
}

impl Seen {
    fn event(&self, topic: &str, trigger: &Message, key: &Value, event: &str) -> Output {
        Output::new(
            topic,
            trigger,
            json!({
                "event": event,
                "key": key,
                "first_at_ms": self.first_at_ms,
                "expires_at_ms": self.expires_at_ms,
            }),
        )
    }
}

impl Machine for Args {
    fn common(&self) -> &Common {
        &self.common
    }

    fn kind(&self) -> &'static str {
        "once"
    }

    fn inputs(&self) -> Vec<String> {
        self.subscribe
            .iter()
            .chain(&self.forget_on)
            .cloned()
            .collect()
    }

    fn outputs(&self) -> Vec<String> {
        std::iter::once(&self.publish_as)
            .chain(&self.duplicate_as)
            .chain(&self.changed_as)
            .cloned()
            .collect()
    }

    fn validate(&self) -> Result<()> {
        if [&self.common.error_as]
            .into_iter()
            .chain(&self.duplicate_as)
            .chain(&self.changed_as)
            .any(|topic| topic == &self.publish_as)
        {
            return Err("--publish-as must differ from all diagnostic topics".into());
        }
        Ok(())
    }

    fn max_keys(&self) -> Option<usize> {
        Some(self.max_keys.get())
    }

    fn step(
        &self,
        key: &Value,
        state: Option<Value>,
        action: Action<'_>,
        now: u64,
    ) -> Result<Change> {
        let seen: Option<Seen> = state.map(serde_json::from_value).transpose()?;
        let message = match action {
            Action::Due { .. } => {
                if let (Some(seen), Some(topic)) = (seen, &self.changed_as)
                    && let Some(trigger) = &seen.expiry_trigger
                {
                    return Ok(Change::remove().emit(seen.event(topic, trigger, key, "expired")));
                }
                return Ok(Change::remove());
            }
            Action::Input(message) => message,
        };

        if self
            .forget_on
            .iter()
            .any(|topic| topic == message.message_type.as_str())
        {
            return Ok(match (seen, &self.changed_as) {
                (Some(seen), Some(topic)) => {
                    Change::remove().emit(seen.event(topic, message, key, "forgotten"))
                }
                (Some(_), None) => Change::remove(),
                (None, _) => Change::keep(),
            });
        }

        if let Some(seen) = seen {
            // A duplicate touches LRU recency, but never extends the original window.
            let change = Change::put(serde_json::to_value(&seen)?, seen.expires_at_ms);
            return Ok(match &self.duplicate_as {
                Some(topic) => change.emit(seen.event(topic, message, key, "duplicate")),
                None => change,
            });
        }

        let expires_at_ms = match self.ttl_ms {
            0 => None,
            ttl => Some(
                now.checked_add(ttl)
                    .ok_or("--ttl-ms puts expiry beyond the supported timestamp range")?,
            ),
        };
        let first = Seen {
            first_at_ms: now,
            expires_at_ms,
            expiry_trigger: (expires_at_ms.is_some() && self.changed_as.is_some())
                .then(|| message.clone()),
        };
        Ok(
            Change::put(serde_json::to_value(&first)?, expires_at_ms).emit(first.event(
                &self.publish_as,
                message,
                key,
                "first",
            )),
        )
    }
}

fn main() -> ExitCode {
    run(Args::parse())
}

#[cfg(test)]
mod tests;
