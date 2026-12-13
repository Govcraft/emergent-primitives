//! Startup configuration. Events cannot choose an endpoint, model or credential.
use acton_llm::ProviderConfig;
use clap::{Parser, ValueEnum};
use serde::Serialize;
use std::{
    fmt,
    num::{NonZeroU16, NonZeroU32},
    time::Duration,
};
use url::Url;

#[derive(Debug, Clone, Copy, ValueEnum, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Provider {
    Ollama,
    Openai,
    Anthropic,
    OpenaiCompatible,
}

#[derive(Parser)]
#[command(version, about = "Run one model inference per event")]
pub struct Args {
    /// Input topic. Repeat to subscribe to more topics.
    #[arg(short, long, required = true)]
    pub subscribe: Vec<String>,
    /// Model provider.
    #[arg(long, value_enum, default_value = "ollama")]
    pub provider: Provider,
    /// Model name as accepted by the provider.
    #[arg(long)]
    pub model: String,
    /// API root, including /v1 for OpenAI-compatible servers.
    #[arg(long)]
    pub base_url: Option<Url>,
    /// Maximum output tokens per request.
    #[arg(long, default_value = "4096")]
    pub max_tokens: NonZeroU32,
    /// Whole inference deadline in milliseconds.
    #[arg(short, long, default_value = "120000")]
    pub timeout: NonZeroU32,
    /// Maximum number of requests in flight.
    #[arg(long, default_value = "1")]
    pub max_concurrent: NonZeroU16,
    /// Topic for complete responses, including requested tool calls.
    #[arg(long, default_value = "llm.completed")]
    pub publish_as: String,
    /// Topic for failed requests.
    #[arg(short, long, default_value = "llm.error")]
    pub error_as: String,
    /// Enable incremental text frames on this separate SDK stream topic.
    #[arg(long)]
    pub stream_as: Option<String>,
}

#[derive(Debug)]
pub struct ConfigError(pub &'static str);

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for ConfigError {}

impl Args {
    pub(crate) fn timeout(&self) -> Duration {
        Duration::from_millis(self.timeout.get().into())
    }

    pub(crate) fn config(&self) -> Result<ProviderConfig, ConfigError> {
        let model = self.model.trim();
        if model.is_empty() {
            return Err(ConfigError("--model must not be blank"));
        }
        let base = self.base_url.as_ref().map(validate_base).transpose()?;
        let credential = |var: &str| std::env::var(var).ok().filter(|key| !key.trim().is_empty());
        let mut config = match self.provider {
            Provider::Ollama => ProviderConfig::ollama(model),
            Provider::Openai => ProviderConfig::openai(
                credential("OPENAI_API_KEY").ok_or(ConfigError("Set OPENAI_API_KEY for openai"))?,
            ),
            Provider::Anthropic => ProviderConfig::anthropic(
                credential("ANTHROPIC_API_KEY")
                    .ok_or(ConfigError("Set ANTHROPIC_API_KEY for anthropic"))?,
            ),
            Provider::OpenaiCompatible => {
                let url = base.ok_or(ConfigError("openai-compatible requires --base-url"))?;
                ProviderConfig::openai_compatible(url, model)
                    .with_api_key(credential("LLM_API_KEY").unwrap_or_default())
            }
        };
        if let Some(url) = base {
            config = config.with_base_url(url);
        }
        // The outer deadline classifies timeouts even when the transport reports
        // them as network errors. The client timeout only serves as a backstop.
        Ok(config
            .with_model(model)
            .with_max_tokens(self.max_tokens.get())
            .with_timeout(self.timeout() + Duration::from_secs(1)))
    }
}

fn validate_base(url: &Url) -> Result<&str, ConfigError> {
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(ConfigError(
            "--base-url must be an HTTP(S) root without credentials, query or fragment",
        ));
    }
    Ok(url.as_str().trim_end_matches('/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_roots_exclude_credentials_and_url_suffixes() -> Result<(), Box<dyn std::error::Error>> {
        for url in [
            "file:///tmp",
            "https://user:secret@example.org",
            "https://example.org/?key=test",
            "http://localhost/#part",
        ] {
            assert!(validate_base(&Url::parse(url)?).is_err());
        }
        assert_eq!(
            validate_base(&Url::parse("http://localhost:11434/v1/")?)?,
            "http://localhost:11434/v1"
        );
        Ok(())
    }

    #[test]
    fn compatible_server_requires_an_explicit_endpoint() -> Result<(), clap::Error> {
        let args = Args::try_parse_from([
            "llm-handler",
            "-s",
            "llm.requested",
            "--model",
            "demo",
            "--provider",
            "openai-compatible",
        ])?;
        assert!(args.config().is_err());
        Ok(())
    }
}
