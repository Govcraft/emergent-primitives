//! One durable duty per business key and action scope.
use clap::Parser;
use keyed_handler::{Action, Change, Common, Machine, Message, Output, Result, run};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::HashSet, num::NonZeroU64, process::ExitCode};

/// Track a duty from its trusted trigger to evidence, release or missed deadline.
#[derive(Debug, Parser)]
#[command(version)]
struct Args {
    #[command(flatten)]
    common: Common,
    /// A trusted event creates this duty.
    #[arg(long)]
    open_on: String,
    /// Trusted evidence of actual completion.
    #[arg(long)]
    fulfill_on: String,
    /// A competent authority releases the duty.
    #[arg(long)]
    release_on: Option<String>,
    /// Report the status for this proposal without changing the duty.
    #[arg(long)]
    check_on: Option<String>,
    /// Duration from opening in milliseconds.
    #[arg(long)]
    within_ms: NonZeroU64,
    /// Topic for a new duty.
    #[arg(long, default_value = "obligation.opened")]
    opened_as: String,
    /// Topic for status assessments.
    #[arg(long, default_value = "obligation.assessed")]
    assessed_as: String,
    /// Topic for on-time evidence.
    #[arg(long, default_value = "obligation.fulfilled")]
    fulfilled_as: String,
    /// Topic for duties released by the configured authority.
    #[arg(long, default_value = "obligation.released")]
    released_as: String,
    /// Topic for first evidence received after a missed deadline.
    #[arg(long, default_value = "obligation.late")]
    late_as: String,
    /// Topic for a missed deadline.
    #[arg(long, default_value = "obligation.violated")]
    violated_as: String,
}

#[derive(Clone, Copy, Serialize, Deserialize, Debug, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Status {
    Required,
    Fulfilled,
    Released,
    Overdue,
    Late,
}

#[derive(Serialize, Deserialize, Debug)]
struct Duty {
    opening: Message,
    due_ms: u64,
    status: Status,
}

impl Duty {
    fn details(&self, trigger: &Message, now: u64) -> Value {
        json!({"kind":"obligation","verdict":self.status,"source":trigger.id(),
            "opened_by":self.opening.id(),"due_ms":self.due_ms,"at_ms":now})
    }

    fn record(&self, topic: &str, trigger: &Message, now: u64) -> Result<Change> {
        let deadline = (self.status == Status::Required).then_some(self.due_ms);
        Ok(
            Change::put(serde_json::to_value(self)?, deadline).emit(Output::new(
                topic,
                trigger,
                self.details(trigger, now),
            )),
        )
    }
}

impl Args {
    fn scoped(mut self) -> Result<Self> {
        for field in [".principal", ".action", ".resource"] {
            if !self.common.key.iter().any(|p| p.source() == field) {
                self.common.key.push(field.parse()?);
            }
        }
        Ok(self)
    }

    fn input(&self, duty: Option<Duty>, msg: &Message, now: u64) -> Result<Change> {
        for field in ["principal", "action", "resource"] {
            if !msg.payload[field]
                .as_str()
                .is_some_and(|v| !v.is_empty() && v.trim() == v)
            {
                return Err(format!("expected a nonempty {field} string").into());
            }
        }
        let topic = msg.message_type.as_str();
        if Some(topic) == self.check_on.as_deref() {
            let details = duty.map_or_else(
                || json!({"kind":"obligation","verdict":"no_match","source":msg.id(),"at_ms":now}),
                |d| d.details(msg, now),
            );
            return Ok(Change::keep().emit(Output::new(&self.assessed_as, msg, details)));
        }
        if topic == self.open_on {
            if duty.is_some() {
                return Err("duty already exists, use a new key for a new duty".into());
            }
            let due_ms = now
                .checked_add(self.within_ms.get())
                .filter(|t| i64::try_from(*t).is_ok())
                .ok_or("deadline out of range")?;
            return Duty {
                opening: msg.clone(),
                due_ms,
                status: Status::Required,
            }
            .record(&self.opened_as, msg, now);
        }
        let Some(mut d) = duty else {
            return Err("no duty for this key and scope".into());
        };
        let (status, output) = match (d.status, topic) {
            (Status::Required, t) if t == self.fulfill_on => {
                (Status::Fulfilled, &self.fulfilled_as)
            }
            (Status::Overdue, t) if t == self.fulfill_on => (Status::Late, &self.late_as),
            (Status::Required, t) if Some(t) == self.release_on.as_deref() => {
                (Status::Released, &self.released_as)
            }
            _ => return Err("duty is closed or transition is invalid".into()),
        };
        d.status = status;
        d.record(output, msg, now)
    }
}

impl Machine for Args {
    fn common(&self) -> &Common {
        &self.common
    }
    fn kind(&self) -> &'static str {
        "assessment"
    }
    fn inputs(&self) -> Vec<String> {
        [&self.open_on, &self.fulfill_on]
            .into_iter()
            .chain(&self.release_on)
            .chain(&self.check_on)
            .cloned()
            .collect()
    }
    fn outputs(&self) -> Vec<String> {
        let mut topics = vec![
            self.opened_as.clone(),
            self.fulfilled_as.clone(),
            self.violated_as.clone(),
            self.late_as.clone(),
        ];
        if self.check_on.is_some() {
            topics.push(self.assessed_as.clone());
        }
        if self.release_on.is_some() {
            topics.push(self.released_as.clone());
        }
        topics
    }
    fn validate(&self) -> Result<()> {
        let topics = self.outputs();
        let mut used = HashSet::new();
        if topics
            .iter()
            .chain([&self.common.error_as])
            .any(|t| !used.insert(t) || t.contains('*'))
            || self.inputs().iter().any(|t| t.contains('*'))
        {
            return Err("use distinct outputs and exact topics".into());
        }
        Ok(())
    }
    fn remember_inputs(&self) -> bool {
        true
    }
    fn state_schema(&self) -> Value {
        json!({"type":"obligation-v1","within_ms":self.within_ms,"inputs":self.inputs(),"release_on":self.release_on,"outputs":self.outputs()})
    }
    fn step(
        &self,
        _key: &Value,
        state: Option<Value>,
        action: Action<'_>,
        now: u64,
    ) -> Result<Change> {
        let duty: Option<Duty> = state.map(serde_json::from_value).transpose()?;
        match action {
            Action::Input(msg) => self.input(duty, msg, now),
            Action::Due { missed } => {
                let mut d = duty.ok_or("missing obligation at deadline")?;
                if d.status != Status::Required || d.due_ms > now {
                    return Err("invalid obligation deadline".into());
                }
                d.status = Status::Overdue;
                let mut details = d.details(&d.opening, now);
                details["on_restart"] = json!(missed);
                Ok(
                    Change::put(serde_json::to_value(&d)?, None).emit(Output::new(
                        &self.violated_as,
                        &d.opening,
                        details,
                    )),
                )
            }
        }
    }
}

fn main() -> ExitCode {
    match Args::parse().scoped() {
        Ok(args) => run(args),
        Err(err) => {
            eprintln!("handler failed: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests;
