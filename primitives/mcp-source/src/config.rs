//! Only the operator chooses the server, filter and output topics.
use acton_mcp::{
    EventMode, EventPlan, EventSubscription, McpServerConfig, WebhookConfig, plan_transport,
};
use clap::Parser;
use std::{
    net::SocketAddr,
    num::{NonZeroU32, NonZeroU64},
    path::PathBuf,
};

use crate::Topics;

#[derive(Parser)]
#[command(version, about)]
pub struct Args {
    /// Trusted MCP executable (stdio), mutually exclusive with --url.
    #[arg(long, required_unless_present = "url", conflicts_with = "url")]
    command: Option<String>,
    /// A literal argument for --command. Repeat as --arg=VALUE.
    #[arg(long, requires = "command")]
    arg: Vec<String>,
    /// Streamable HTTP(S) MCP endpoint without credentials, query or fragment.
    #[arg(long)]
    url: Option<reqwest::Url>,
    /// Environment variable holding an HTTP bearer token.
    #[arg(long, requires = "url")]
    auth_token_env: Option<String>,
    /// List the event catalog as JSON and exit, without connecting to Emergent.
    #[arg(long, conflicts_with_all = [
        "event", "mode", "arguments", "max_age_ms", "max_events", "poll_floor_ms",
        "cursor_file", "webhook_url", "webhook_listen", "webhook_ttl_ms",
        "publish_as", "gap_as", "error_as"
    ])]
    list_events: bool,
    /// Exact event name advertised by events/list, required for subscriptions.
    #[arg(long, required_unless_present = "list_events")]
    event: Option<String>,
    /// JSON object of subscription arguments.
    #[arg(long, default_value = "{}")]
    arguments: String,
    /// Delivery mode. Auto prefers push, then polling.
    #[arg(long, default_value="auto",value_parser=mode)]
    mode: EventMode,
    /// Maximum replay age on resumption, in milliseconds.
    #[arg(long)]
    max_age_ms: Option<u64>,
    /// Requested maximum number of events per poll.
    #[arg(long)]
    max_events: Option<NonZeroU32>,
    /// Minimum delay between polls when caught up, in milliseconds.
    #[arg(long, default_value = "1000")]
    poll_floor_ms: NonZeroU64,
    /// Private file for the last accepted cursor. Use one file per source.
    #[arg(long)]
    cursor_file: Option<PathBuf>,
    /// Public HTTPS callback URL for --mode webhook.
    #[arg(long, requires = "webhook_listen")]
    webhook_url: Option<String>,
    /// Loopback IP:port behind the TLS proxy, with the same request path.
    #[arg(long, requires = "webhook_url")]
    webhook_listen: Option<SocketAddr>,
    /// Suggested lifetime of a webhook registration, in milliseconds.
    #[arg(long, requires = "webhook_url")]
    webhook_ttl_ms: Option<NonZeroU64>,
    /// Output topic for events.
    #[arg(long, default_value = "mcp.event")]
    publish_as: String,
    /// Output topic for replay gaps.
    #[arg(long, default_value = "mcp.gap")]
    gap_as: String,
    /// Output topic for failures.
    #[arg(long, default_value = "mcp.error")]
    error_as: String,
}

fn mode(value: &str) -> Result<EventMode, &'static str> {
    match value {
        "auto" => Ok(EventMode::Auto),
        "push" => Ok(EventMode::Push),
        "poll" => Ok(EventMode::Poll),
        "webhook" => Ok(EventMode::Webhook),
        _ => Err("choose auto, push, poll or webhook"),
    }
}

impl Args {
    pub fn topics(&self) -> Result<Topics, &'static str> {
        let names = exec_common::resolve_publish_types_from_env(&[
            &self.publish_as,
            &self.gap_as,
            &self.error_as,
        ]);
        Topics::new(&names)
    }

    pub fn config(self, name: &str) -> Result<McpServerConfig, String> {
        let mut config = match (self.command, self.url) {
            (Some(command), None) => McpServerConfig::stdio(command).with_args(self.arg),
            (None, Some(url))
                if matches!(url.scheme(), "http" | "https")
                    && url.host().is_some()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.fragment().is_none()
                    && url.query().is_none() =>
            {
                McpServerConfig::http(url.as_str())
            }
            _ => {
                return Err(
                    "Set --command or an HTTP(S) --url without credentials, query or fragment"
                        .into(),
                );
            }
        };
        if let Some(env) = self.auth_token_env {
            config = config.with_auth_token_env(env);
        }
        plan_transport(name, &config, |var| std::env::var(var).ok())
            .map_err(|_| "Check the MCP command and bearer token environment variable")?;
        if self.list_events {
            return Ok(config);
        }
        let event = self.event.ok_or("Choose --event or --list-events")?;
        let mut sub = EventSubscription::new(event).with_mode(self.mode);
        sub.arguments = serde_json::from_str(&self.arguments)
            .map_err(|_| "Use a JSON object for --arguments")?;
        sub.max_age_ms = self.max_age_ms;
        sub.max_events = self.max_events;
        sub.poll_floor_ms = self.poll_floor_ms;
        sub.cursor_file = self.cursor_file;
        if let (Some(url), Some(listen)) = (self.webhook_url, self.webhook_listen) {
            sub.webhook = Some(WebhookConfig {
                url,
                listen,
                ttl_ms: self.webhook_ttl_ms,
            });
        }
        let config = config.with_event("source", sub);
        EventPlan::new(name, &config).map_err(|error| error.to_string())?;
        Ok(config)
    }
}
