//! Wait for a count or a declared set of results per composite key.

mod machine;
#[cfg(test)]
mod tests;

use std::num::{NonZeroU64, NonZeroUsize};
use std::process::ExitCode;

use clap::{ArgGroup, Parser};
use keyed_handler::{Action, Change, Common, Machine, Path, Result, run};
use serde_json::{Value, json};

/// Join distinct results by key and publish partial results on a separate topic.
#[derive(Debug, Parser)]
#[command(version, about)]
#[command(group(ArgGroup::new("expectation").required(true).args(["expect", "expect_field", "arm_on"])))]
struct Args {
    #[command(flatten)]
    common: Common,

    /// Item topic. Repeat to join results from several topics.
    #[arg(short, long, required = true)]
    subscribe: Vec<String>,

    /// Dedupe by this item path within each key (default in count modes is the message ID).
    #[arg(long)]
    item_key: Option<Path>,

    /// Wait for this many distinct items.
    #[arg(long)]
    expect: Option<NonZeroUsize>,

    /// Read a positive count from each item and report disagreements.
    #[arg(long)]
    expect_field: Option<Path>,

    /// Topic declaring exactly which items to wait for.
    #[arg(long, requires_all = ["expect_items_field", "item_key"])]
    arm_on: Option<String>,

    /// Path to the array of distinct item keys on the arm message.
    #[arg(long, requires = "arm_on")]
    expect_items_field: Option<Path>,

    /// Wait this long from the arm or first counted item, in milliseconds.
    #[arg(long)]
    timeout_ms: NonZeroU64,

    /// Retain closed keys for this many milliseconds (defaults to --timeout-ms).
    #[arg(long)]
    closed_ttl_ms: Option<NonZeroU64>,

    /// Publish complete joins here.
    #[arg(long)]
    publish_as: String,

    /// Publish partial results here when the deadline passes.
    #[arg(long)]
    timeout_as: String,

    /// Report arrivals on closed keys here (defaults to --error-as).
    #[arg(long)]
    late_as: Option<String>,

    /// Report unexpected items and inconsistent expectations here (defaults to --error-as).
    #[arg(long)]
    conflict_as: Option<String>,

    /// Emit intermediate events as items are buffered, armed, or counted.
    #[arg(long)]
    changed_as: Option<String>,
}

impl Machine for Args {
    fn common(&self) -> &Common {
        &self.common
    }

    fn kind(&self) -> &'static str {
        "join"
    }

    fn inputs(&self) -> Vec<String> {
        self.subscribe.iter().chain(&self.arm_on).cloned().collect()
    }

    fn outputs(&self) -> Vec<String> {
        [&self.publish_as, &self.timeout_as]
            .into_iter()
            .chain(&self.late_as)
            .chain(&self.conflict_as)
            .chain(&self.changed_as)
            .cloned()
            .collect()
    }

    fn state_schema(&self) -> Value {
        json!({
            "item_key": self.item_key.as_ref().map(Path::source),
            "expect": self.expect,
            "expect_field": self.expect_field.as_ref().map(Path::source),
            "arm_on": self.arm_on,
            "expect_items_field": self.expect_items_field.as_ref().map(Path::source),
        })
    }

    fn validate(&self) -> Result<()> {
        if self.publish_as == self.timeout_as {
            return Err("--publish-as and --timeout-as must be different topics".into());
        }
        if [&self.common.error_as]
            .into_iter()
            .chain(&self.late_as)
            .chain(&self.conflict_as)
            .chain(&self.changed_as)
            .any(|topic| topic == &self.publish_as || topic == &self.timeout_as)
        {
            return Err(
                "keep diagnostics and intermediate events separate from join results".into(),
            );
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
        self.transition(key, state, action, now)
    }
}

fn main() -> ExitCode {
    run(Args::parse())
}
