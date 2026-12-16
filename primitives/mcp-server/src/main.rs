//! Managed Emergent handler and local stdio transport for one MCP session.
mod catalog;
mod config;
mod events;
mod fabric;
mod local;
mod relay;
mod server;
mod tools;

use clap::Parser;
use config::{Access, Args, invalid};
use fabric::Fabric;
use local::Endpoint;
use std::{io, sync::Arc, time::Duration};
use tokio::{
    signal::unix::{SignalKind, signal},
    sync::watch,
    task::JoinSet,
    time::timeout,
};

const MAX_SESSIONS: usize = 32;

#[tokio::main(flavor = "current_thread")]
async fn main() -> io::Result<()> {
    let args = Args::parse();
    if args.stdio {
        return relay::run(&args.socket, args.checkpoint.as_deref()).await;
    }
    let access = Access::managed(
        args.principal
            .ok_or_else(|| invalid("missing --principal"))?,
    )?;
    let mut terminate = signal(SignalKind::terminate())?;
    let endpoint = Endpoint::open(args.socket).await?;
    let (change, changes) = watch::channel(());
    let (stop, stopping) = watch::channel(());
    let (fabric, mut messages) = Fabric::connect(access, changes).await?;
    let fabric = Arc::new(fabric);
    let mut sessions = JoinSet::new();
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    loop {
        tokio::select! {
            _ = terminate.recv() => break,
            _ = &mut ctrl_c => break,
            message = messages.next() => match message {
                Some(message) if message.message_type.as_str() != "system.shutdown" => {
                    change.send_replace(());
                },
                _ => break,
            },
            accepted = endpoint.listener.accept(), if sessions.len() < MAX_SESSIONS => {
                let (stream,_) = accepted?;
                if stream.peer_cred()?.uid() == rustix::process::geteuid().as_raw() {
                    sessions.spawn(server::serve(fabric.clone(),stream,stopping.clone()));
                }
            },
            result = sessions.join_next(), if !sessions.is_empty() => {
                if let Some(Err(e)) = result {
                    eprintln!("MCP session failed: {e}");
                }
            }
        }
    }
    drop(endpoint);
    stop.send_replace(());
    let _ = timeout(Duration::from_secs(5), async {
        while sessions.join_next().await.is_some() {}
    })
    .await;
    Ok(())
}

#[cfg(test)]
mod tests;
