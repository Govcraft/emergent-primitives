//! Emergent adapter for single-round inference.
use acton_llm::LLMClientResponse;
use clap::Parser;
use emergent_client::{EmergentHandler, EmergentMessage, types::MessageType};
use futures_util::{StreamExt, stream::FuturesUnordered};
use llm_handler::{Args, ConfigError, Failure, Inference, Request};
use serde_json::json;
use tokio::signal::unix::{SignalKind, signal};

struct Topics {
    completed: MessageType,
    error: MessageType,
    stream: Option<MessageType>,
}

impl Topics {
    fn new(args: &Args) -> Result<Self, ConfigError> {
        let mut defaults = vec![args.publish_as.as_str(), args.error_as.as_str()];
        if let Some(topic) = args.stream_as.as_deref() {
            defaults.push(topic);
        }
        if let Ok(declared) = std::env::var("EMERGENT_PUBLISHES")
            && (declared.split(',').count() != defaults.len()
                || declared.split(',').any(str::is_empty))
        {
            return Err(ConfigError(
                "Declare completion and error topics, plus a third topic only with --stream-as",
            ));
        }
        let names = exec_common::resolve_publish_types_from_env(&defaults);
        Self::validate(&names, &args.subscribe)
    }

    fn validate(names: &[String], subscriptions: &[String]) -> Result<Self, ConfigError> {
        let parse = |name: &String| {
            let topic =
                MessageType::new(name.as_str()).map_err(|_| ConfigError("Invalid output topic"))?;
            if subscriptions
                .iter()
                .any(|pattern| topic.matches_pattern(pattern))
            {
                return Err(ConfigError(
                    "An output topic matches this handler's subscription",
                ));
            }
            Ok(topic)
        };
        let [success, failure, rest @ ..] = names else {
            return Err(ConfigError("Declare both the completion and error topics"));
        };
        let completed = parse(success)?;
        let error = parse(failure)?;
        let stream = rest.first().map(parse).transpose()?;
        if completed == error
            || stream
                .as_ref()
                .is_some_and(|t| t == &completed || t == &error)
        {
            return Err(ConfigError("Output topics must be distinct"));
        }
        Ok(Self {
            completed,
            error,
            stream,
        })
    }
}

struct Handler {
    engine: EmergentHandler,
    inference: Inference,
    topics: Topics,
}

impl Handler {
    async fn handle(&self, msg: EmergentMessage) {
        let mut correlation = msg.correlation_id.clone();
        let mut stream_id = None;
        let result = match (Request::parse(msg.payload()), &self.topics.stream) {
            (Err(error), _) => Err(error),
            (Ok(request), None) => self.inference.send(&request).await,
            (Ok(request), Some(topic)) => {
                match self.engine.open_stream(topic.as_str(), Some(&msg)).await {
                    Ok(mut publisher) => {
                        correlation = Some(publisher.correlation_id().clone());
                        stream_id = Some(publisher.stream_id().to_string());
                        let result = self
                            .inference
                            .stream(&request, async |text| {
                                publisher
                                    .chunk(json!({"text":text}))
                                    .await
                                    .map_err(|_| Failure::delivery())
                            })
                            .await;
                        finish_stream(publisher, result).await
                    }
                    Err(_) => Err(Failure::delivery()),
                }
            }
        };
        let topic = if result.is_ok() {
            &self.topics.completed
        } else {
            &self.topics.error
        };
        let mut payload = self.inference.payload(msg.payload(), result);
        if let Some(id) = stream_id {
            payload["stream_id"] = json!(id);
        }
        let output = EmergentMessage::new(topic.as_str())
            .with_payload(payload)
            .with_causation_id(msg.id())
            .with_correlation_id_option(correlation.as_ref());

        if let Err(error) = self.engine.publish_ack(output).await {
            eprintln!("Failed to publish outcome for {}: {error}", msg.id());
        }
    }
}

async fn finish_stream(
    publisher: emergent_client::StreamPublisher,
    result: Result<LLMClientResponse, Failure>,
) -> Result<LLMClientResponse, Failure> {
    match result {
        Ok(reply) => {
            publisher.close().await.map_err(|_| Failure::delivery())?;
            Ok(reply)
        }
        Err(error) => {
            if let Err(e) = publisher.interrupt(error.kind).await {
                eprintln!("Failed to mark stream interrupted: {e}");
            }
            Err(error)
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();
    let topics = Topics::new(&args)?;
    let inference = Inference::new(&args)?;
    let name = std::env::var("EMERGENT_NAME").unwrap_or_else(|_| "llm_handler".to_owned());
    let mut engine = EmergentHandler::connect(&name).await?;
    let topics_refs: Vec<_> = args.subscribe.iter().map(String::as_str).collect();
    let mut messages = engine.subscribe(&topics_refs).await?;
    let handler = Handler {
        engine,
        inference,
        topics,
    };
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let limit = usize::from(args.max_concurrent.get());
    {
        // Pull only when there is capacity. Each slot includes terminal acknowledgement.
        let mut pending = FuturesUnordered::new();
        loop {
            tokio::select! {
                _ = terminate.recv() => break,
                _ = interrupt.recv() => break,
                Some(()) = pending.next(), if !pending.is_empty() => {},
                message = messages.next(), if pending.len() < limit => {
                    let Some(msg) = message else { break };
                    pending.push(handler.handle(msg));
                }
            }
        }
        while pending.next().await.is_some() {}
    }
    handler.engine.disconnect().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn topics_cannot_collide_or_feed_the_handler() {
        let subscriptions = ["input.*".into()];
        for names in [
            ["llm.done", "llm.done", "llm.tokens"],
            ["llm.done", "llm.error", "llm.error"],
            ["input.done", "llm.error", "llm.tokens"],
            ["llm.done", "llm.error", "Invalid"],
        ] {
            assert!(Topics::validate(&names.map(String::from), &subscriptions).is_err());
        }
        assert!(Topics::validate(&["llm.done".into(), "llm.error".into()], &subscriptions).is_ok());
    }
}
