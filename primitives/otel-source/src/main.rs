//! Receive local OTLP/HTTP exports and publish projected records to Emergent.
mod config;
mod project;
mod server;
#[cfg(test)]
mod tests;
mod wire;

use clap::Parser;
use config::{Args, Config};
use emergent_client::EmergentSource;
use std::{env, sync::Arc, time::Duration};
use tokio::{
    net::TcpListener,
    signal::unix::{SignalKind, signal},
    sync::oneshot,
    time::timeout,
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = Config::from_env(Args::parse())?;
    let name = env::var("EMERGENT_NAME").unwrap_or_else(|_| "otel-source".to_owned());
    let listener = TcpListener::bind(config.address).await?;
    let source = Arc::new(EmergentSource::connect(&name).await?);
    let mut terminate = signal(SignalKind::terminate())?;
    let (stop, stopped) = oneshot::channel();
    let server = axum::serve(listener, server::router(config, source.clone()))
        .with_graceful_shutdown(async move {
            let _ = stopped.await;
        })
        .into_future();
    tokio::pin!(server);

    tokio::select! {
        result = &mut server => result?,
        _ = async {
            tokio::select! {
                _ = terminate.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
        } => {
            let _ = stop.send(());
            timeout(Duration::from_secs(15), server).await??;
        }
    }
    source.disconnect().await?;
    Ok(())
}
