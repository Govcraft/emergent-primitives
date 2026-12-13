//! Serve one MCP request per Emergent event.
mod request;
mod transport;

use clap::Parser;
use emergent_client::{EmergentHandler, EmergentMessage, types::MessageType};
use request::{Failure, Request, payload};
use std::{num::NonZeroU32, time::Duration};
use tokio::signal::unix::{SignalKind, signal};
use transport::Server;

#[derive(Parser)]
#[command(version, about)]
struct Args {
    /// Input topic, repeatable.
    #[arg(short, long, required = true)]
    subscribe: Vec<String>,
    /// Trusted MCP server executable (stdio).
    #[arg(long, conflicts_with = "url", required_unless_present = "url")]
    command: Option<String>,
    /// One literal server argument. Repeat as --arg=VALUE.
    #[arg(long, requires = "command", conflicts_with = "url")]
    arg: Vec<String>,
    /// Streamable HTTP endpoint.
    #[arg(long)]
    url: Option<reqwest::Url>,
    /// Environment variable containing an HTTP bearer token.
    #[arg(long, requires = "url", conflicts_with = "command")]
    auth_token_env: Option<String>,
    /// Exact tool name to allow for discovery and calls, repeatable.
    #[arg(long, required = true)]
    allow_tool: Vec<String>,
    /// Deadline in milliseconds including initialization.
    #[arg(short, long, default_value = "60000")]
    timeout: NonZeroU32,
    /// Success topic.
    #[arg(long, default_value = "mcp.completed")]
    publish_as: String,
    /// Failure topic.
    #[arg(short, long, default_value = "mcp.error")]
    error_as: String,
}

struct Topics {
    success: MessageType,
    error: MessageType,
}

impl Topics {
    fn new(names: &[String], subscriptions: &[String]) -> Result<Self, Failure> {
        let [success, error] = names else {
            return Err(Failure::config("Declare success and error topics"));
        };
        let parse = |name: &str| {
            let topic =
                MessageType::new(name).map_err(|_| Failure::config("Invalid output topic"))?;
            if subscriptions
                .iter()
                .any(|pattern| topic.matches_pattern(pattern))
            {
                return Err(Failure::config("An output topic matches a subscription"));
            }
            Ok(topic)
        };
        let success = parse(success)?;
        let error = parse(error)?;
        if success == error {
            return Err(Failure::config("Output topics must be distinct"));
        }
        Ok(Self { success, error })
    }
}

struct Handler {
    server: Server,
    topics: Topics,
    deadline: Duration,
}

impl Handler {
    fn new(args: &Args) -> Result<Self, Failure> {
        let names =
            exec_common::resolve_publish_types_from_env(&[&args.publish_as, &args.error_as]);
        Ok(Self {
            server: Server::new(args)?,
            topics: Topics::new(&names, &args.subscribe)?,
            deadline: Duration::from_millis(args.timeout.get().into()),
        })
    }

    async fn handle(&self, msg: &EmergentMessage) -> EmergentMessage {
        let result = match Request::parse(msg.payload(), &self.server.allowed) {
            Ok(request) => tokio::time::timeout(self.deadline, self.server.execute(request))
                .await
                .unwrap_or_else(|_| Err(Failure::new("timeout", "MCP deadline exceeded"))),
            Err(error) => Err(error),
        };
        let topic = if result.is_ok() {
            &self.topics.success
        } else {
            &self.topics.error
        };
        EmergentMessage::new(topic.as_str())
            .with_payload(payload(msg.payload(), result))
            .with_causation_id(msg.id())
            .with_correlation_id_option(msg.correlation_id.as_ref())
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    let handler = Handler::new(&args)?;
    let name = std::env::var("EMERGENT_NAME").unwrap_or_else(|_| "mcp_handler".into());
    let mut engine = EmergentHandler::connect(&name).await?;
    let topics: Vec<_> = args.subscribe.iter().map(String::as_str).collect();
    let mut messages = engine.subscribe(&topics).await?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    loop {
        let input = tokio::select! {
            _ = terminate.recv() => break,
            _ = interrupt.recv() => break,
            message = messages.next() => message,
        };
        let Some(msg) = input else { break };
        let output = handler.handle(&msg).await;
        if engine.publish_ack(output).await.is_err() {
            eprintln!("Failed to publish outcome for {}", msg.id());
        }
    }
    engine.disconnect().await?;
    Ok(())
}

#[cfg(test)]
mod tests;
