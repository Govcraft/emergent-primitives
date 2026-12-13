//! Store Emergent messages in a tamper-evident JSON Lines trail.

mod trail;

use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use acton_audit::{DEFAULT_REDACT_PATTERNS, Redactor};
use clap::Parser;
use emergent_client::{EmergentMessage, EmergentSink};
use serde_json::Value;
use tokio::signal::unix::{SignalKind, signal};

use trail::Trail;

/// Record redacted Emergent events in a hash chain, or verify one offline.
#[derive(Parser, Debug)]
#[command(version)]
struct Args {
    /// Path to the JSON Lines trail. The parent directory must exist.
    #[arg(long)]
    path: PathBuf,

    /// Message type to record (repeatable).
    #[arg(short, long, required_unless_present = "verify", value_parser = clap::builder::NonEmptyStringValueParser::new())]
    subscribe: Vec<String>,

    /// Additional case-insensitive key substring to redact (repeatable).
    #[arg(long, value_parser = clap::builder::NonEmptyStringValueParser::new())]
    redact_key: Vec<String>,

    /// Verify a stopped trail and print its head as JSON without connecting.
    #[arg(long, conflicts_with_all = ["subscribe", "redact_key"])]
    verify: bool,
}

fn redactor(extra: &[String]) -> Redactor {
    Redactor::new(
        DEFAULT_REDACT_PATTERNS
            .iter()
            .copied()
            .chain(["api-key", "private-key", "privatekey", "cookie"])
            .chain(extra.iter().map(String::as_str)),
    )
}

fn record(mut message: EmergentMessage, redactor: &Redactor) -> serde_json::Result<Value> {
    message.payload = redactor.redact(&message.payload);
    message.metadata = message.metadata.as_ref().map(|data| redactor.redact(data));
    serde_json::to_value(message)
}

async fn run(args: &Args) -> io::Result<()> {
    if args.verify {
        let head = trail::verify(&args.path)?;
        return writeln!(io::stdout().lock(), "{}", serde_json::to_string(&head)?);
    }

    let mut trail = Trail::open(&args.path)?;
    let redactor = redactor(&args.redact_key);
    let mut terminate = signal(SignalKind::terminate())?;
    let name = std::env::var("EMERGENT_NAME").unwrap_or_else(|_| "audit_sink".into());
    let mut sink = EmergentSink::connect(&name)
        .await
        .map_err(io::Error::other)?;
    let topics: Vec<_> = args.subscribe.iter().map(String::as_str).collect();
    let mut stream = sink.subscribe(&topics).await.map_err(io::Error::other)?;
    loop {
        let message = tokio::select! {
            _ = terminate.recv() => break,
            _ = tokio::signal::ctrl_c() => break,
            msg = stream.next() => match msg {
                Some(message) => message,
                None => break,
            },
        };
        // Finish the durable write before polling for shutdown or the next event.
        tokio::task::block_in_place(|| trail.append(record(message, &redactor)?))?;
    }
    sink.disconnect().await.map_err(io::Error::other)
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = Args::parse();
    match run(&args).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("audit-sink: {}: {err}", args.path.display());
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests;
