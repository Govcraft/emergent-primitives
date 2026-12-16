//! Live threshold crossings for ordinary messages or indexed SDK streams.

mod handler;
mod window;

use clap::Parser;
use emergent_client::{
    ClientError, EmergentHandler, EmergentMessage, MessageStream, StreamEvent, StreamSubscriber,
    types::MessageType,
};
use handler::Handler;
use keyed_handler::Path;
use std::{
    env, fmt,
    num::NonZeroU32,
    process::ExitCode,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::time::Instant;

#[derive(Debug, Parser)]
#[command(version, about)]
struct Args {
    /// Exact input topic.
    #[arg(short, long)]
    subscribe: MessageType,
    /// Scalar group path, repeated in order for a composite key.
    #[arg(long, required = true)]
    key: Vec<Path>,
    /// Count each distinct value at this path once per group and window.
    #[arg(long)]
    item_key: Option<Path>,
    #[command(flatten)]
    rule: window::Rule,
    /// Path to a batch array, such as .frames. Otherwise count a single item or a whole array.
    #[arg(long)]
    items: Option<Path>,
    /// Consume indexed SDK streams only, with this idle timeout in milliseconds.
    #[arg(long)]
    stream_timeout_ms: Option<NonZeroU32>,
    /// Output topic for rising crossings.
    #[arg(long)]
    publish_as: MessageType,
    /// Output topic for invalid inputs and stream discontinuities.
    #[arg(long, default_value = "handler.error")]
    error_as: MessageType,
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

impl Args {
    fn validate(&self) -> Result<(), Error> {
        if self.subscribe == self.publish_as
            || self.subscribe == self.error_as
            || self.publish_as == self.error_as
        {
            return Err(Error("input, crossing and error topics must differ".into()));
        }
        for (variable, topic) in [
            ("EMERGENT_SUBSCRIBES", &self.subscribe),
            ("EMERGENT_PUBLISHES", &self.publish_as),
            ("EMERGENT_PUBLISHES", &self.error_as),
        ] {
            if let Ok(csv) = env::var(variable)
                && !csv.split(',').any(|s| s == topic.as_str())
            {
                return Err(Error(format!("declare {topic} in {variable}")));
            }
        }
        Ok(())
    }
}

enum Input {
    Ordinary(MessageStream),
    Indexed(StreamSubscriber),
}

enum Event {
    Ordinary(EmergentMessage),
    Indexed(StreamEvent),
}

impl Input {
    async fn next(&mut self) -> Option<Event> {
        match self {
            Self::Ordinary(messages) => messages.next().await.map(Event::Ordinary),
            Self::Indexed(streams) => streams.next().await.map(Event::Indexed),
        }
    }
}

/// Anchor epoch milliseconds once. Changes to the wall clock cannot replay a
/// boundary or reverse queue order. Sleep against the same monotonic origin.
struct Clock {
    start: Instant,
    epoch_ms: u64,
}

impl Clock {
    fn new() -> Result<Self, Error> {
        let start = Instant::now();
        let epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| Error(e.to_string()))?;
        Ok(Self {
            start,
            epoch_ms: epoch.as_millis() as u64,
        })
    }

    fn now(&self) -> u64 {
        self.epoch_ms + self.start.elapsed().as_millis() as u64
    }

    async fn wait(&self, next: Option<u64>) {
        match next {
            None => std::future::pending().await,
            Some(at) => {
                tokio::time::sleep_until(self.start + Duration::from_millis(at - self.epoch_ms))
                    .await
            }
        }
    }
}

async fn serve(args: Args) -> Result<(), Error> {
    args.validate()?;
    let name = env::var("EMERGENT_NAME").unwrap_or_else(|_| "threshold-handler".into());
    let mut client = EmergentHandler::connect(&name).await?;
    let messages = client.subscribe([args.subscribe.as_str()]).await?;
    let mut input = match args.stream_timeout_ms {
        Some(ms) => Input::Indexed(StreamSubscriber::new(
            messages,
            Duration::from_millis(ms.get().into()),
        )),
        None => Input::Ordinary(messages),
    };
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|e| Error(e.to_string()))?;
    let clock = Clock::new()?;
    let mut handler = Handler::new(args);
    loop {
        let event = tokio::select! {
            _ = term.recv() => break,
            _ = clock.wait(handler.next_deadline()) => None,
            incoming = input.next() => match incoming {
                Some(event) => Some(event),
                None => break,
            },
        };
        for output in handler.process(clock.now(), event) {
            client.publish_ack(output).await?;
        }
    }
    client.disconnect().await?;
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    match serve(Args::parse()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("threshold-handler failed: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests;
