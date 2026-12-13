//! Bind one trusted command to a named tool. Each accepted call gets a fresh process.
use acton_sandbox::{HardeningMode, ProcessSandbox, ProcessSandboxConfig, SandboxError};
use clap::Parser;
use emergent_client::{EmergentMessage, types::MessageType};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::{
    fmt,
    num::NonZeroU32,
    path::{Path, PathBuf},
    time::Duration,
};

/// Operator settings for a single tool.
#[derive(Parser)]
#[command(
    version,
    about = "Run a fixed JSON tool in a new sandbox for each call"
)]
pub struct Args {
    /// Input topic. Repeat to subscribe to more topics.
    #[arg(short, long, required = true)]
    pub subscribe: Vec<String>,
    /// Exact name of the only tool accepted by this handler.
    #[arg(long)]
    tool: String,
    /// Wall-clock timeout in milliseconds.
    #[arg(short, long, default_value = "30000")]
    timeout: NonZeroU32,
    /// Maximum bytes of stdout per invocation (1 to 1048576).
    #[arg(long, default_value = "1048576", value_parser = clap::value_parser!(u32).range(1..=1048576))]
    max_output_bytes: u32,
    /// Output topic for valid JSON results.
    #[arg(long, default_value = "sandbox.completed")]
    publish_as: String,
    /// Output topic for rejected calls and execution failures.
    #[arg(short, long, default_value = "sandbox.error")]
    error_as: String,
    /// Absolute executable path followed by any fixed arguments.
    #[arg(last = true, required = true, num_args = 1..)]
    command: Vec<String>,
}

/// A static configuration diagnostic safe to report at startup.
#[derive(Debug)]
pub struct ConfigError(&'static str);

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for ConfigError {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Call<'a> {
    id: &'a str,
    name: &'a str,
    arguments: Map<String, Value>,
    #[serde(rename = "context")]
    _context: Option<serde::de::IgnoredAny>,
}

struct Failure {
    kind: &'static str,
    message: &'static str,
}

impl From<SandboxError> for Failure {
    fn from(error: SandboxError) -> Self {
        // acton-sandbox 0.1 exposes only strings. Never publish raw diagnostics.
        let (kind, message) = match error.into_message().as_str() {
            "output_limit" => ("output_limit", "Tool exceeded the stdout limit"),
            "invalid_output" => ("invalid_output", "Expected one JSON value on stdout"),
            "tool_failed" => ("tool_failed", "Tool failed to start or complete"),
            text if text.starts_with("sandbox execution exceeded timeout") => {
                ("timeout", "Sandbox deadline exceeded")
            }
            _ => ("sandbox", "Sandbox could not complete the call"),
        };
        Self { kind, message }
    }
}

/// Validated configuration and immutable sandbox policy.
pub struct Runner {
    sandbox: ProcessSandbox,
    tool: String,
    command: Vec<String>,
    max_output_bytes: u32,
    completed: MessageType,
    error: MessageType,
}

impl Runner {
    /// Validate settings and route outcomes using the engine's published topics.
    pub fn new(args: Args, executable: PathBuf) -> Result<Self, ConfigError> {
        let outputs =
            exec_common::resolve_publish_types_from_env(&[&args.publish_as, &args.error_as]);
        Self::with_topics(args, executable, &outputs)
    }

    fn with_topics(
        args: Args,
        executable: PathBuf,
        outputs: &[String],
    ) -> Result<Self, ConfigError> {
        if args.tool.trim().is_empty() {
            return Err(ConfigError("--tool must not be blank"));
        }
        if args
            .command
            .first()
            .is_none_or(|exe| !Path::new(exe).is_absolute())
        {
            return Err(ConfigError("Specify an absolute executable path after --"));
        }
        let [completed, error] = outputs else {
            return Err(ConfigError("Declare completion and error topics"));
        };
        let topic = |s: &str| {
            let topic = MessageType::new(s).map_err(|_| ConfigError("Invalid output topic"))?;
            if args
                .subscribe
                .iter()
                .any(|pattern| topic.matches_pattern(pattern))
            {
                return Err(ConfigError("Output topic matches a subscription"));
            }
            Ok(topic)
        };
        let completed = topic(completed)?;
        let error = topic(error)?;
        if completed == error {
            return Err(ConfigError("Output topics must be distinct"));
        }
        let config = ProcessSandboxConfig {
            timeout: Duration::from_millis(args.timeout.get().into()),
            hardening: HardeningMode::Enforce,
            env_allowlist: vec!["LANG".into()],
            ..Default::default()
        };
        Ok(Self {
            sandbox: ProcessSandbox::new(executable, config),
            tool: args.tool,
            command: args.command,
            max_output_bytes: args.max_output_bytes,
            completed,
            error,
        })
    }

    async fn execute(&self, input: &Value) -> Result<Value, Failure> {
        let invalid = Failure {
            kind: "invalid_request",
            message: "Expected id, name, object arguments and optional context",
        };
        if !input.is_object() {
            return Err(invalid);
        }
        let Ok(call) = Call::deserialize(input) else {
            return Err(invalid);
        };
        if call.id.trim().is_empty() {
            return Err(invalid);
        }
        if call.name != self.tool {
            return Err(Failure {
                kind: "unknown_tool",
                message: "Tool name does not match the configured tool",
            });
        }
        // The event is nested under stdin. No merging or substitution into argv.
        let job = json!({"command": self.command, "max_output_bytes": self.max_output_bytes, "stdin": call.arguments});
        Ok(self.sandbox.execute(&self.tool, job).await?)
    }

    /// Produce one terminal message. Only explicit context and tool metadata pass through.
    pub async fn handle(&self, msg: &EmergentMessage) -> EmergentMessage {
        let input = msg.payload();
        let (topic, mut payload) = match self.execute(input).await {
            Ok(result) => (&self.completed, json!({"result":result})),
            Err(failure) => (
                &self.error,
                json!({"error":{
                    "kind":failure.kind,"message":failure.message,"retryable":false
                }}),
            ),
        };
        payload["name"] = json!(self.tool);
        if let Some(id) = input.get("id").and_then(Value::as_str) {
            payload["id"] = json!(id);
        }
        if let Some(context) = input.get("context") {
            payload["context"] = context.clone();
        }
        EmergentMessage::new(topic.as_str())
            .with_payload(payload)
            .with_causation_id(msg.id())
            .with_correlation_id_option(msg.correlation_id.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_ambiguous_topics_and_untrusted_paths() {
        for (tool, executable, names) in [
            ("echo", "/bin/cat", ["ok", "ok"]),
            ("echo", "/bin/cat", ["input.done", "failure"]),
            ("echo", "/bin/cat", ["ok", "Invalid"]),
            (" ", "/bin/cat", ["ok", "failure"]),
            ("echo", "cat", ["ok", "failure"]),
        ] {
            let args =
                Args::parse_from(["handler", "-s", "input.*", "--tool", tool, "--", executable]);
            assert!(Runner::with_topics(args, PathBuf::new(), &names.map(String::from)).is_err());
        }
    }

    #[test]
    fn reject_disabled_limits_and_missing_command() {
        let base = ["handler", "-s", "calls", "--tool", "echo"];
        assert!(Args::try_parse_from(base).is_err());
        for pair in [
            ["--timeout", "0"],
            ["--max-output-bytes", "0"],
            ["--max-output-bytes", "1048577"],
        ] {
            assert!(
                Args::try_parse_from(base.into_iter().chain(pair).chain(["--", "/bin/cat"]))
                    .is_err()
            );
        }
    }
}
