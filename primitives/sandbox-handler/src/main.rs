//! Enter Acton's single-use child before starting Tokio or connecting to Emergent.
mod child;

use clap::Parser;
use emergent_client::EmergentHandler;
use sandbox_handler::{Args, Runner};
use tokio::signal::unix::{SignalKind, signal};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    acton_sandbox::run_if_sandbox_child(child::dispatch);
    let args = Args::parse();
    let subscriptions = args.subscribe.clone();
    let runner = Runner::new(args, std::env::current_exe()?)?;
    serve(runner, subscriptions)
}

#[tokio::main(flavor = "current_thread")]
async fn serve(
    runner: Runner,
    subscriptions: Vec<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    let name = std::env::var("EMERGENT_NAME").unwrap_or_else(|_| "sandbox_handler".to_owned());
    let mut engine = EmergentHandler::connect(&name).await?;
    let topics: Vec<_> = subscriptions.iter().map(String::as_str).collect();
    let mut messages = engine.subscribe(&topics).await?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    loop {
        let msg = tokio::select! {
            _ = terminate.recv() => break,
            _ = interrupt.recv() => break,
            msg = messages.next() => msg,
        };
        let Some(msg) = msg else { break };
        // Finish the active call before shutdown so Acton owns group cleanup.
        let outcome = runner.handle(&msg).await;
        if engine.publish_ack(outcome).await.is_err() {
            eprintln!("Failed to publish outcome for {}", msg.id());
        }
    }
    engine.disconnect().await?;
    Ok(())
}
