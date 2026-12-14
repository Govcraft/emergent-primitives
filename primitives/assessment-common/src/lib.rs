//! Shared message boundary for stateless, independent assessments.
use emergent_client::{EmergentHandler, EmergentMessage, types::MessageType};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{collections::HashSet, env, fmt, process::ExitCode};

mod norms;
pub use norms::{Modality, run_norm};

/// Invalid input, configuration or delivery failure.
#[derive(Debug)]
pub struct Error(pub String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Error {}

/// A failed assessment cannot authorize an action.
pub type Result<T> = std::result::Result<T, Error>;

/// Read deployment-controlled configuration once, before subscribing.
pub fn read(path: &std::path::Path) -> Result<String> {
    std::fs::read_to_string(path).map_err(|e| Error(format!("{}: {e}", path.display())))
}

/// Hash length-delimited source documents in order for replay provenance.
pub fn revision(inputs: &[&str]) -> String {
    let mut digest = Sha256::new();
    for input in inputs {
        digest.update((input.len() as u64).to_be_bytes());
        digest.update(input.as_bytes());
    }
    format!("{:x}", digest.finalize())
}

/// Scope supplied by the trusted event producer. Other fields pass through.
#[derive(Debug, Deserialize)]
pub struct Input {
    /// Entity performing the action.
    pub principal: String,
    /// Operation being assessed.
    pub action: String,
    /// Target of the action.
    pub resource: String,
    /// Facts available for this assessment.
    #[serde(default)]
    pub context: Map<String, Value>,
}

impl Input {
    /// Decode an event without interpreting any results supplied by its sender.
    pub fn parse(payload: &Value) -> Result<Self> {
        if !payload.is_object() {
            return Err(Error("expected an object".into()));
        }
        let input = Self::deserialize(payload).map_err(|e| Error(e.to_string()))?;
        for field in [&input.principal, &input.action, &input.resource] {
            if field.trim().is_empty() || field.trim() != field {
                return Err(Error(
                    "principal, action and resource must be nonempty and trimmed".into(),
                ));
            }
        }
        Ok(input)
    }
}

/// A topic selected by the configured evaluator plus evidence for this finding.
pub struct Finding {
    /// Destination, selected only from local configuration.
    pub topic: String,
    /// Structured result in the reserved assessment field.
    pub details: Value,
}

/// Independent decision procedure over one event.
pub trait Assessor {
    /// Stable type used as a join item key.
    fn kind(&self) -> &'static str;
    /// Topics to listen on.
    fn inputs(&self) -> &[String];
    /// Possible results, excluding invalid inputs.
    fn outputs(&self) -> Vec<&str>;
    /// Topic for invalid requests.
    fn error_as(&self) -> &str;
    /// Classify this event without dispatching the action.
    fn evaluate(&self, input: &Input) -> Result<Option<Finding>>;
}

fn declared(variable: &str, topics: &[&str]) -> Result<()> {
    if let Ok(csv) = env::var(variable) {
        for topic in topics {
            if !csv.split(',').any(|name| name == *topic) {
                return Err(Error(format!("declare {topic:?} in {variable}")));
            }
        }
    }
    Ok(())
}

fn validate(assessor: &impl Assessor) -> Result<()> {
    let mut seen = HashSet::new();
    for topic in assessor
        .inputs()
        .iter()
        .map(String::as_str)
        .chain(assessor.outputs())
        .chain([assessor.error_as()])
    {
        MessageType::new(topic).map_err(|e| Error(e.to_string()))?;
        if !seen.insert(topic) || topic.contains('*') {
            return Err(Error(format!(
                "assign distinct, exact topics, found {topic:?}"
            )));
        }
    }
    Ok(())
}

fn route(a: &impl Assessor, msg: &EmergentMessage) -> Result<Option<EmergentMessage>> {
    let result = Input::parse(&msg.payload).and_then(|input| a.evaluate(&input));
    let mut finding = match result {
        Ok(Some(f)) => f,
        Ok(None) => return Ok(None),
        Err(e) => Finding {
            topic: a.error_as().to_owned(),
            details: json!({"verdict":"error","reason":e.to_string()}),
        },
    };
    finding.details["kind"] = json!(a.kind());
    finding.details["source"] = json!(msg.id());
    let mut payload = msg.payload.as_object().cloned().unwrap_or_default();
    payload.insert("assessment".into(), finding.details);
    let output = EmergentMessage::try_new(&finding.topic)
        .map_err(|e| Error(e.to_string()))?
        .with_causation_from_message(&msg.id)
        .with_correlation_id_option(msg.correlation_id.as_ref())
        .with_payload(Value::Object(payload));
    Ok(Some(output))
}

#[tokio::main(flavor = "current_thread")]
async fn serve(a: impl Assessor) -> Result<()> {
    validate(&a)?;
    let inputs: Vec<_> = a.inputs().iter().map(String::as_str).collect();
    declared("EMERGENT_SUBSCRIBES", &inputs)?;
    let mut outputs = a.outputs();
    outputs.push(a.error_as());
    declared("EMERGENT_PUBLISHES", &outputs)?;
    let name = env::var("EMERGENT_NAME").unwrap_or_else(|_| format!("{}-handler", a.kind()));
    let client_error = |e: emergent_client::ClientError| Error(e.to_string());
    let mut handler = EmergentHandler::connect(&name)
        .await
        .map_err(client_error)?;
    let mut stream = handler
        .subscribe(a.inputs().to_vec())
        .await
        .map_err(client_error)?;
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|e| Error(e.to_string()))?;
    loop {
        tokio::select! {
            _ = term.recv() => break,
            incoming = stream.next() => {
                let Some(msg) = incoming else { break };
                if let Some(out) = route(&a, &msg)? {
                    handler.publish_ack(out).await.map_err(client_error)?;
                }
            }
        }
    }
    handler.disconnect().await.map_err(client_error)
}

/// Start one handler or fail before connecting on invalid policy.
pub fn run(assessor: Result<impl Assessor>) -> ExitCode {
    match assessor.and_then(serve) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("handler failed: {e}");
            ExitCode::FAILURE
        }
    }
}
