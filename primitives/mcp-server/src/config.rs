//! Authority comes from the operator and the engine's declarations, never MCP arguments.
use clap::Parser;
use emergent_client::types::{MessageType, PrimitiveName};
use std::{collections::BTreeSet, env, io, path::PathBuf};

pub const PROPOSED: &str = "action.proposed";
pub const SUBSCRIBED: &str = "agent.subscribed";
pub const UNSUBSCRIBED: &str = "agent.unsubscribed";
pub const DELIVERED: &str = "agent.delivered";
pub const DISCONNECTED: &str = "agent.disconnected";
pub const OUTPUTS: [&str; 5] = [PROPOSED, SUBSCRIBED, UNSUBSCRIBED, DELIVERED, DISCONNECTED];

#[derive(Parser)]
#[command(version, about)]
pub struct Args {
    /// Private Unix socket shared by the managed handler and local stdio clients.
    #[arg(long)]
    pub socket: PathBuf,
    /// Relay one MCP stdio session to the managed handler.
    #[arg(long, conflicts_with = "principal")]
    pub stdio: bool,
    /// Operator-assigned Cedar principal for this endpoint, e.g. Agent::"reviewer".
    #[arg(long, required_unless_present = "stdio")]
    pub principal: Option<String>,
    /// Private per-client file to resume matching streams after a clear or restart.
    #[arg(long, requires = "stdio", conflicts_with = "principal")]
    pub checkpoint: Option<PathBuf>,
}

pub struct Access {
    pub name: String,
    pub principal: String,
    pub topics: Vec<String>,
}

pub fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, reason)
}

pub fn required(name: &'static str) -> io::Result<String> {
    env::var(name).map_err(|_| invalid("run as an Emergent handler or use --stdio"))
}

pub fn valid_text(text: &str) -> bool {
    !text.is_empty() && text.len() <= 512 && text.trim() == text && !text.contains(char::is_control)
}

impl Access {
    pub fn managed(principal: String) -> io::Result<Self> {
        Self::new(
            required("EMERGENT_NAME")?,
            principal,
            &required("EMERGENT_SUBSCRIBES")?,
            &required("EMERGENT_PUBLISHES")?,
        )
    }

    pub fn new(
        name: String,
        principal: String,
        subscriptions: &str,
        publications: &str,
    ) -> io::Result<Self> {
        PrimitiveName::new(&name).map_err(|_| invalid("invalid handler name"))?;
        if !valid_text(&principal) {
            return Err(invalid("provide a non-empty --principal"));
        }
        if publications.split(',').collect::<BTreeSet<_>>() != BTreeSet::from(OUTPUTS) {
            return Err(invalid(
                "declare only action.proposed, agent.subscribed, agent.unsubscribed, agent.delivered and agent.disconnected as publications",
            ));
        }
        let topics: BTreeSet<_> = subscriptions.split(',').collect();
        if topics.len() > 64
            || topics.iter().any(|&topic| {
                topic.len() > 128
                    || MessageType::new(topic).is_err()
                    || !topic.contains('.')
                    || topic.starts_with("system.")
                    || topic == "mail.received"
                    || OUTPUTS.contains(&topic)
            })
        {
            return Err(invalid(
                "declare 1 to 64 exact, post-policy subscriptions, excluding raw mail, system and bridge outputs",
            ));
        }
        Ok(Self {
            name,
            principal,
            topics: topics.into_iter().map(str::to_owned).collect(),
        })
    }
}
