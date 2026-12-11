//! Demo source and audit sink for the keyed handler example topology.
use emergent_client::{EmergentSink, EmergentSource, types::CorrelationId};
use keyed_handler::Message;
use serde_json::json;
use std::env;

#[tokio::main(worker_threads = 2)]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let name = env::var("EMERGENT_NAME")?;
    if name == "audit" {
        let mut sink = EmergentSink::connect(&name).await?;
        let topics = env::var("EMERGENT_SUBSCRIBES")?;
        let mut stream = sink
            .subscribe(topics.split(',').collect::<Vec<_>>())
            .await?;
        while let Some(message) = stream.next().await {
            println!("{}", serde_json::to_string(&message)?);
        }
        return Ok(());
    }
    let source = EmergentSource::connect(&name).await?;
    let correlation = CorrelationId::new();
    let id = env::var("DEMO_RUN").unwrap_or_else(|_| correlation.to_string());
    let event = |topic, shard: &str| -> Result<_, Box<dyn std::error::Error + Send + Sync>> {
        Ok(Message::try_new(topic)?
            .with_correlation_id(correlation.clone())
            .with_payload(json!({
                "run_id": id, "stage_id": "build", "shard_id": shard,
                "shard_ids": ["fast", "slow"]
            })))
    };
    // Deliver one result twice, before the splitter's declaration. The
    // second worker reports progress once, then falls silent.
    for (topic, shard) in [
        ("shard.opened", "fast"),
        ("shard.finished", "fast"),
        ("shard.finished", "fast"),
        ("stage.split", ""),
        ("shard.opened", "slow"),
        ("shard.progress", "slow"),
    ] {
        source.publish_ack(event(topic, shard)?).await?;
    }
    // A separate run has no workers. Only the timeout route should see it.
    source
        .publish_ack(Message::try_new("stage.split")?.with_payload(json!({
            "run_id": format!("{id}-empty"), "stage_id": "build", "shard_ids": ["missing"]
        })))
        .await?;
    source.disconnect().await?;
    Ok(())
}
