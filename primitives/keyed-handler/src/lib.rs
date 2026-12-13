//! Shared state machine boundary for the durable Emergent handlers.
use std::{fmt::Debug, path::PathBuf, process::ExitCode};

pub use emergent_client::EmergentMessage as Message;
use serde_json::Value;

mod config;
mod error;
mod path;
mod runtime;
mod store;
mod transition;
pub use error::HandlerError;
pub use path::Path;

/// Result of a handler transition or runtime operation.
pub type Result<T> = std::result::Result<T, HandlerError>;

/// Options shared by the durable handler CLIs.
#[derive(clap::Args, Clone, Debug)]
pub struct Common {
    /// Composite key component, in order. Repeat for each payload path.
    #[arg(long, required = true)]
    pub key: Vec<Path>,
    /// SQLite file for this instance. Defaults to the user's state directory.
    #[arg(long)]
    pub state: Option<PathBuf>,
    /// Topic for invalid inputs, including missing or null keys.
    #[arg(long, default_value = "handler.error")]
    pub error_as: String,
}

/// One reason to evaluate a key.
#[derive(Clone, Copy, Debug)]
pub enum Action<'a> {
    /// An incoming event.
    Input(&'a Message),
    /// The stored deadline has elapsed.
    Due {
        /// True for deadlines already due on startup.
        missed: bool,
    },
}

/// How to update a single persistent record.
#[derive(Debug, PartialEq)]
pub enum State {
    /// Leave the record and its recency unchanged.
    Keep,
    /// Write a value and its optional absolute deadline in Unix milliseconds.
    Put(Value, Option<u64>),
    /// Delete the record.
    Remove,
}

/// One atomic update, including all outgoing events.
#[derive(Debug)]
pub struct Change {
    /// Change to the key being processed.
    pub state: State,
    /// Events to submit in order after commit.
    pub outputs: Vec<Output>,
}

impl Change {
    fn new(state: State) -> Self {
        Self {
            state,
            outputs: Vec::new(),
        }
    }

    /// Keep the record, for example when reporting an invalid arrival.
    pub fn keep() -> Self {
        Self::new(State::Keep)
    }
    /// Replace the record and its deadline.
    pub fn put(value: Value, deadline: Option<u64>) -> Self {
        Self::new(State::Put(value, deadline))
    }
    /// Delete the record and cancel its deadline.
    pub fn remove() -> Self {
        Self::new(State::Remove)
    }
    /// Append an event to this transaction.
    #[must_use]
    pub fn emit(mut self, output: Output) -> Self {
        self.outputs.push(output);
        self
    }
}

/// Information needed to construct a correlated outbound message.
#[derive(Debug)]
pub struct Output {
    /// Configured publication topic.
    pub topic: String,
    /// Event that caused this transition.
    pub trigger: Message,
    /// Metadata to place under the reserved handler field.
    pub details: Value,
}

impl Output {
    /// Construct a publication from the triggering event and transition details.
    pub fn new(topic: &str, trigger: &Message, details: Value) -> Self {
        Self {
            topic: topic.to_owned(),
            trigger: trigger.clone(),
            details,
        }
    }
}

/// A deterministic transition. Time is supplied as Unix milliseconds.
/// Invalid inputs go to the error topic. Store and delivery errors stop the handler.
pub trait Machine: Debug + Send + Sync + 'static {
    /// Shared options for this instance.
    fn common(&self) -> &Common;
    /// Reserved payload field and durable record type.
    fn kind(&self) -> &'static str;
    /// All subscribed topics, including control messages.
    fn inputs(&self) -> Vec<String>;
    /// All publication topics except the shared error topic.
    fn outputs(&self) -> Vec<String>;
    /// Check role assignments before opening the database.
    fn validate(&self) -> Result<()> {
        Ok(())
    }
    /// Configuration fields that must match on restart.
    fn state_schema(&self) -> Value {
        Value::Null
    }
    /// Record input IDs with each committed transition to ignore redelivery.
    /// Opt in only when permanent receipts are part of the storage policy.
    fn remember_inputs(&self) -> bool {
        false
    }
    /// Optional least-recently-used capacity bound.
    fn max_keys(&self) -> Option<usize> {
        None
    }
    /// Evaluate the current record at the supplied wall time.
    fn step(
        &self,
        key: &Value,
        state: Option<Value>,
        action: Action<'_>,
        now: u64,
    ) -> Result<Change>;
}

/// Run one configured handler until disconnection, shutdown or failure.
pub fn run(machine: impl Machine) -> ExitCode {
    match runtime::run(machine) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("handler failed: {error}");
            ExitCode::FAILURE
        }
    }
}
