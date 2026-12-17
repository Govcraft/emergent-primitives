//! Count live events across topics per correlation ID or composite key.

mod tally;
#[cfg(test)]
mod tests;

use clap::Parser;
use emergent_client::{
    ClientError, EmergentHandler, EmergentMessage, TopicKind, classify_topic, topic_matches,
    types::MessageType,
};
use keyed_handler::Path;
use std::{
    env, fmt,
    fs::{File, OpenOptions},
    io::{self, Write},
    num::{NonZeroU8, NonZeroU32, NonZeroUsize},
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
    process::ExitCode,
};
use tally::Tally;
use tokio::time::Instant;

#[derive(Debug, Parser)]
#[command(version, about)]
struct Args {
    /// Input topic or trailing wildcard. Repeat for each subscription.
    #[arg(short, long, required = true)]
    subscribe: Vec<String>,
    /// Group by these payload paths in order, instead of the envelope correlation ID.
    #[arg(long)]
    key: Vec<Path>,
    /// Also split each topic by these payload paths in order. Missing values become null.
    #[arg(long)]
    count_by: Vec<Path>,
    /// Count this exact subscribed topic as the final event for its key.
    #[arg(long)]
    close_on: Option<MessageType>,
    /// Keep counting for this many milliseconds after the first final event.
    #[arg(long, requires = "close_on")]
    grace_ms: Option<NonZeroU32>,
    /// Close after this many quiet milliseconds unless a final event has arrived.
    #[arg(long)]
    idle_ms: Option<NonZeroU32>,
    /// Remember closed keys for this many milliseconds to report late events.
    #[arg(long, default_value = "60000")]
    closed_ttl_ms: NonZeroU32,
    /// Maximum open groups and, separately, recently closed keys.
    #[arg(long, default_value = "1024")]
    max_groups: NonZeroUsize,
    /// Maximum distinct topics and, separately, breakdown rows per group (1-255).
    #[arg(long, default_value = "128")]
    max_buckets: NonZeroU8,
    /// Topic for each closed group's summary.
    #[arg(long, default_value = "tally.closed")]
    publish_as: MessageType,
    /// Topic for invalid, late or excess inputs.
    #[arg(long, default_value = "handler.error")]
    error_as: MessageType,
    /// Append each acknowledged summary payload as one JSON line to this file.
    #[arg(long)]
    jsonl: Option<PathBuf>,
}

#[derive(Debug)]
struct Error(String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

impl From<ClientError> for Error {
    fn from(error: ClientError) -> Self {
        Self(error.to_string())
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self(error.to_string())
    }
}

impl Args {
    fn validate(&self, inputs: Option<&str>, outputs: Option<&str>) -> Result<(), Error> {
        if self.key.len() > 8 || self.count_by.len() > 8 {
            return Err(Error(
                "use at most eight --key and eight --count-by paths".into(),
            ));
        }
        for topic in &self.subscribe {
            let kind = classify_topic(topic).map_err(|e| Error(e.to_string()))?;
            // A pattern prefix has to admit at least one concrete message type.
            let sample = match kind {
                TopicKind::Exact => topic.clone(),
                TopicKind::Pattern => topic.replace('*', "x"),
            };
            MessageType::new(sample).map_err(|e| Error(e.to_string()))?;
            if topic == "system.shutdown" {
                return Err(Error(
                    "the SDK handles system.shutdown automatically".into(),
                ));
            }
            if !declared(inputs, topic) {
                return Err(Error(format!("declare {topic} in EMERGENT_SUBSCRIBES")));
            }
        }
        let subscribed = |topic: &MessageType| {
            self.subscribe
                .iter()
                .any(|pattern| topic_matches(pattern, topic.as_str()))
        };
        if self
            .close_on
            .as_ref()
            .is_some_and(|topic| !subscribed(topic) || topic.as_str() == "system.shutdown")
        {
            return Err(Error("--close-on must name a subscribed event".into()));
        }
        if self.publish_as == self.error_as
            || subscribed(&self.publish_as)
            || subscribed(&self.error_as)
        {
            return Err(Error(
                "keep both outputs distinct and outside all subscriptions".into(),
            ));
        }
        for topic in [&self.publish_as, &self.error_as] {
            if !declared(outputs, topic.as_str()) {
                return Err(Error(format!("declare {topic} in EMERGENT_PUBLISHES")));
            }
        }
        Ok(())
    }
}

fn declared(csv: Option<&str>, topic: &str) -> bool {
    csv.is_none_or(|list| {
        list.split(',')
            .any(|pattern| topic_matches(pattern.trim(), topic))
    })
}

async fn wait(deadline: Option<Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

async fn deliver(
    publish: impl AsyncFnOnce(EmergentMessage) -> Result<(), ClientError>,
    mirror: Option<&mut File>,
    output: EmergentMessage,
    summary: &MessageType,
) -> Result<(), Error> {
    let pending = match mirror {
        Some(file) if output.message_type == *summary => {
            let mut line = serde_json::to_vec(&output.payload).map_err(io::Error::other)?;
            line.push(b'\n');
            Some((file, line))
        }
        _ => None,
    };
    publish(output).await?;
    if let Some((file, line)) = pending {
        file.write_all(&line)?;
    }
    Ok(())
}

async fn serve(args: Args) -> Result<(), Error> {
    args.validate(
        env::var("EMERGENT_SUBSCRIBES").ok().as_deref(),
        env::var("EMERGENT_PUBLISHES").ok().as_deref(),
    )?;
    let mut mirror = args
        .jsonl
        .as_ref()
        .map(|path| {
            OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .open(path)
        })
        .transpose()?;
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let name = env::var("EMERGENT_NAME").unwrap_or_else(|_| "tally-handler".into());
    let mut client = EmergentHandler::connect(&name).await?;
    let mut messages = client.subscribe(args.subscribe.clone()).await?;
    let publish = |message| client.publish_ack(message);
    let mut tally = Tally::new(&args);
    loop {
        let output = tokio::select! {
            _ = term.recv() => break,
            _ = wait(tally.next_deadline()) => tally.advance(Instant::now()),
            incoming = messages.next() => match incoming {
                Some(input) => tally.observe(Instant::now(), &input),
                None => break,
            }
        };
        for message in output {
            deliver(publish, mirror.as_mut(), message, &args.publish_as).await?;
        }
    }
    for message in tally.shutdown() {
        deliver(publish, mirror.as_mut(), message, &args.publish_as).await?;
    }
    client.disconnect().await?;
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    match serve(Args::parse()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("tally-handler failed: {error}");
            ExitCode::FAILURE
        }
    }
}
