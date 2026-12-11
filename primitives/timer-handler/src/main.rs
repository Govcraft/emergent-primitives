//! One durable timer per composite key.

use std::{num::NonZeroU64, process::ExitCode};

use clap::{Args as ClapArgs, Parser, ValueEnum};
use keyed_handler::{Action, Change, Common, Machine, Message, Output, Path, Result, run};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Arm, reset and cancel timers by key. Publish the arming payload when one fires.
#[derive(Debug, Parser)]
struct Args {
    #[command(flatten)]
    common: Common,

    /// Optional explicit subscription list. Must match all arm, reset and cancel topics.
    #[arg(short, long)]
    subscribe: Vec<String>,

    /// Start a timer from a message on this topic (repeatable)
    #[arg(long, required = true)]
    arm_on: Vec<String>,

    /// Extend an armed timer from a message on this topic (repeatable)
    #[arg(long)]
    reset_on: Vec<String>,

    /// Disarm a timer from a message on this topic (repeatable)
    #[arg(long)]
    cancel_on: Vec<String>,

    #[command(flatten)]
    schedule: Schedule,

    /// Publish the arming payload here at the deadline
    #[arg(long)]
    publish_as: String,

    /// Report resets and cancellations received after firing here
    #[arg(long)]
    late_as: Option<String>,

    /// How long to remember a fired key for late reports, in milliseconds
    #[arg(long, default_value = "86400000")]
    closed_ttl_ms: NonZeroU64,

    /// Report arms, resets, cancellations and missed deadlines dropped on restart here
    #[arg(long)]
    changed_as: Option<String>,

    /// Replace the active timer or leave it unchanged
    #[arg(long, value_enum, default_value = "restart")]
    on_rearm: Rearm,

    /// Handle deadlines that elapsed during downtime
    #[arg(long, value_enum, default_value = "fire")]
    on_missed: Missed,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Rearm {
    Restart,
    Keep,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Missed {
    Fire,
    Drop,
}

#[derive(Debug, ClapArgs)]
#[group(required = true, multiple = false)]
struct Schedule {
    /// Fixed delay from each arm or reset, in milliseconds
    #[arg(long)]
    delay_ms: Option<u64>,

    /// JSON path to a delay in milliseconds on each arm or reset
    #[arg(long)]
    delay_field: Option<Path>,

    /// JSON path to an absolute Unix timestamp in milliseconds on each arm or reset
    #[arg(long)]
    at_field: Option<Path>,
}

impl Schedule {
    fn deadline(&self, message: &Message, now: u64) -> Result<u64> {
        let millis = |path: &Path| -> Result<u64> {
            path.get(&message.payload)?.as_u64().ok_or_else(|| {
                "timer field must contain a non-negative integer in milliseconds".into()
            })
        };
        let deadline = if let Some(path) = &self.at_field {
            Some(millis(path)?)
        } else {
            let delay = match &self.delay_field {
                Some(path) => millis(path)?,
                None => self.delay_ms.ok_or("missing delay")?,
            };
            now.checked_add(delay)
        };
        deadline.ok_or_else(|| "deadline exceeds the supported timestamp range".into())
    }
}

#[derive(Serialize, Deserialize)]
struct Arm {
    trigger: Message,
    armed_at_ms: u64,
    deadline_ms: u64,
    resets: u64,
}

#[derive(Serialize, Deserialize)]
enum Timer {
    Armed(Box<Arm>),
    Fired { fired_at_ms: u64 },
}

impl Arm {
    fn details(&self, key: &Value) -> Value {
        json!({
            "key": key,
            "armed_at_ms": self.armed_at_ms,
            "deadline_ms": self.deadline_ms,
            "resets": self.resets,
        })
    }
}

impl Args {
    fn report(&self, change: Change, message: &Message, event: &str, mut details: Value) -> Change {
        if let Some(topic) = &self.changed_as {
            details["event"] = json!(event);
            change.emit(Output::new(topic, message, details))
        } else {
            change
        }
    }

    fn fire(&self, key: &Value, arm: &Arm, now: u64, late: bool) -> Result<Change> {
        let change = if self.late_as.is_some() {
            let until = now.saturating_add(self.closed_ttl_ms.get());
            Change::put(
                serde_json::to_value(Timer::Fired { fired_at_ms: now })?,
                Some(until),
            )
        } else {
            Change::remove()
        };
        let mut details = arm.details(key);
        details["fired_at_ms"] = json!(now);
        details["late"] = json!(late);
        Ok(change.emit(Output::new(&self.publish_as, &arm.trigger, details)))
    }

    fn input(
        &self,
        key: &Value,
        timer: Option<Timer>,
        message: &Message,
        now: u64,
    ) -> Result<Change> {
        let topic = message.message_type.as_str();
        let (arm, event) = if self.arm_on.iter().any(|t| t == topic) {
            if matches!(self.on_rearm, Rearm::Keep) && matches!(timer, Some(Timer::Armed(_))) {
                return Ok(Change::keep());
            }
            let event = if matches!(timer, Some(Timer::Armed(_))) {
                "rearmed"
            } else {
                "armed"
            };
            (
                Box::new(Arm {
                    trigger: message.clone(),
                    armed_at_ms: now,
                    deadline_ms: self.schedule.deadline(message, now)?,
                    resets: 0,
                }),
                event,
            )
        } else {
            let cancel = self.cancel_on.iter().any(|t| t == topic);
            if !cancel && !self.reset_on.iter().any(|t| t == topic) {
                return Err(format!("unknown timer input topic {topic}").into());
            }
            let mut arm = match timer {
                Some(Timer::Armed(arm)) => arm,
                Some(Timer::Fired { fired_at_ms }) => {
                    let Some(late) = &self.late_as else {
                        return Ok(Change::keep());
                    };
                    return Ok(Change::keep().emit(Output::new(
                        late,
                        message,
                        json!({
                            "key": key, "fired_at_ms": fired_at_ms,
                            "event": if cancel { "late_cancel" } else { "late_reset" }
                        }),
                    )));
                }
                None => return Ok(Change::keep()),
            };
            if cancel {
                return Ok(self.report(Change::remove(), message, "cancelled", arm.details(key)));
            }
            arm.deadline_ms = arm.deadline_ms.max(self.schedule.deadline(message, now)?);
            arm.resets = arm
                .resets
                .checked_add(1)
                .ok_or("timer reset count overflow")?;
            (arm, "reset")
        };
        if arm.deadline_ms <= now {
            return self.fire(key, &arm, now, arm.deadline_ms < now);
        }
        let deadline = arm.deadline_ms;
        let details = arm.details(key);
        let value = serde_json::to_value(Timer::Armed(arm))?;
        Ok(self.report(Change::put(value, Some(deadline)), message, event, details))
    }
}

impl Machine for Args {
    fn common(&self) -> &Common {
        &self.common
    }

    fn kind(&self) -> &'static str {
        "timer"
    }

    fn inputs(&self) -> Vec<String> {
        self.arm_on
            .iter()
            .chain(&self.reset_on)
            .chain(&self.cancel_on)
            .cloned()
            .collect()
    }

    fn outputs(&self) -> Vec<String> {
        std::iter::once(&self.publish_as)
            .chain(&self.late_as)
            .chain(&self.changed_as)
            .cloned()
            .collect()
    }

    fn validate(&self) -> Result<()> {
        if [&self.common.error_as]
            .into_iter()
            .chain(&self.late_as)
            .chain(&self.changed_as)
            .any(|topic| topic == &self.publish_as)
        {
            return Err("--publish-as must differ from all diagnostic topics".into());
        }
        if !self.subscribe.is_empty() {
            let mut expected = self.inputs();
            let mut supplied = self.subscribe.clone();
            expected.sort();
            supplied.sort();
            if supplied != expected {
                return Err(
                    "--subscribe must match all --arm-on, --reset-on and --cancel-on topics".into(),
                );
            }
        }
        Ok(())
    }

    fn step(
        &self,
        key: &Value,
        state: Option<Value>,
        action: Action<'_>,
        now: u64,
    ) -> Result<Change> {
        let timer = state.map(serde_json::from_value).transpose()?;
        match action {
            Action::Input(message) => self.input(key, timer, message, now),
            Action::Due { missed } => match timer {
                Some(Timer::Armed(arm)) if missed && matches!(self.on_missed, Missed::Drop) => {
                    Ok(self.report(Change::remove(), &arm.trigger, "dropped", arm.details(key)))
                }
                Some(Timer::Armed(arm)) => self.fire(key, &arm, now, missed),
                Some(Timer::Fired { .. }) | None => Ok(Change::remove()),
            },
        }
    }
}

fn main() -> ExitCode {
    run(Args::parse())
}

#[cfg(test)]
mod tests;
