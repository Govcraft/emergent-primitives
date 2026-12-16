//! The operator owns the listener, publication topics and disclosure policy.
use clap::Parser;
use emergent_client::types::MessageType;
use std::{
    collections::BTreeSet,
    env, fmt,
    net::{IpAddr, SocketAddr},
};

#[derive(Parser)]
#[command(version, about)]
pub struct Args {
    /// Loopback IP address. Use a local collector or reverse proxy for remote senders.
    #[arg(long, default_value = "127.0.0.1")]
    host: IpAddr,
    /// Local OTLP/HTTP port.
    #[arg(long, default_value_t = 4318)]
    port: u16,
    /// Require a bearer token from this environment variable.
    #[arg(long)]
    bearer_token_env: Option<String>,
    /// Retain an exact scalar record attribute. Repeat per key. Defaults to none.
    #[arg(long)]
    attribute: Vec<String>,
    /// Retain an exact scalar resource attribute. Repeat per key. Defaults to none.
    #[arg(long)]
    resource_attribute: Vec<String>,
    /// Output topic for log records.
    #[arg(long, default_value = "otel.log")]
    log_as: MessageType,
    /// Output topic for spans.
    #[arg(long, default_value = "otel.span")]
    span_as: MessageType,
    /// Output topic for metric points.
    #[arg(long, default_value = "otel.metric")]
    metric_as: MessageType,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Signal {
    Logs,
    Traces,
    Metrics,
}

#[derive(Debug)]
pub struct ConfigError(&'static str);

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for ConfigError {}

/// Secret bytes never enter a log, error, URL, or event payload.
pub struct Token(Vec<u8>);

impl Token {
    fn load(value: Option<String>) -> Result<Self, ConfigError> {
        let text = value
            .filter(|s| !s.is_empty() && s.len() <= 4096 && s.bytes().all(|b| b.is_ascii_graphic()))
            .ok_or(ConfigError("bearer token missing or invalid"))?;
        Ok(Self(text.into_bytes()))
    }

    pub fn accepts(&self, provided: &[u8]) -> bool {
        use subtle::ConstantTimeEq;
        let Some(split) = provided.iter().position(|byte| *byte == b' ') else {
            return false;
        };
        provided[..split].eq_ignore_ascii_case(b"Bearer")
            && self.0.ct_eq(&provided[split + 1..]).into()
    }
}

#[derive(Default)]
pub struct Attributes {
    pub record: BTreeSet<String>,
    pub resource: BTreeSet<String>,
}

fn keys(list: Vec<String>) -> Result<BTreeSet<String>, ConfigError> {
    if list.len() > 32
        || list.iter().any(|key| {
            key.is_empty()
                || key.len() > 256
                || key.trim() != key
                || key.contains(char::is_control)
                || key.contains('*')
        })
    {
        return Err(ConfigError(
            "use at most 32 exact attribute keys of 1 to 256 bytes per list",
        ));
    }
    Ok(list.into_iter().collect())
}

pub struct Config {
    pub address: SocketAddr,
    pub token: Option<Token>,
    pub attributes: Attributes,
    logs: MessageType,
    traces: MessageType,
    metrics: MessageType,
}

impl Config {
    pub fn from_env(args: Args) -> Result<Self, ConfigError> {
        Self::resolve(args, |key| env::var(key).ok())
    }

    pub fn resolve(args: Args, get: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        if !args.host.is_loopback() || args.port == 0 {
            return Err(ConfigError("provide a loopback IP and nonzero port"));
        }
        let topics = BTreeSet::from([
            args.log_as.as_str(),
            args.span_as.as_str(),
            args.metric_as.as_str(),
        ]);
        if topics.len() != 3
            || topics
                .iter()
                .any(|t| t.starts_with("system.") || *t == "system")
        {
            return Err(ConfigError(
                "assign distinct application topics to logs, traces and metrics",
            ));
        }
        if let Some(declared) = get("EMERGENT_PUBLISHES")
            && (declared.split(',').count() != 3
                || declared.split(',').collect::<BTreeSet<_>>() != topics)
        {
            return Err(ConfigError(
                "declare exactly the three configured OTLP topics as publications",
            ));
        }
        let token = args
            .bearer_token_env
            .map(|key| {
                if key.is_empty() || key.contains('=') || key.contains('\0') {
                    return Err(ConfigError(
                        "invalid bearer token environment variable name",
                    ));
                }
                Token::load(get(&key))
            })
            .transpose()?;
        Ok(Self {
            address: SocketAddr::new(args.host, args.port),
            token,
            attributes: Attributes {
                record: keys(args.attribute)?,
                resource: keys(args.resource_attribute)?,
            },
            logs: args.log_as,
            traces: args.span_as,
            metrics: args.metric_as,
        })
    }

    pub fn topic(&self, signal: Signal) -> &str {
        match signal {
            Signal::Logs => self.logs.as_str(),
            Signal::Traces => self.traces.as_str(),
            Signal::Metrics => self.metrics.as_str(),
        }
    }
}
