//! The actor serializes inputs, deadline wakes and publish receipts. The IPC
//! edge admits one input at a time and acknowledges one outbox row at a time.
use std::{
    env,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use acton_reactive::prelude::*;
use emergent_client::{EmergentHandler, MessageStream};
use tokio::{
    signal::unix::{SignalKind, signal},
    sync::mpsc,
};

use crate::{HandlerError, Machine, Message, Result, config, transition::Processor};

#[derive(Clone, Debug)]
enum Command {
    Start,
    Input(Box<Message>),
    Wake,
    Published(i64),
}

#[derive(Debug)]
enum Effect {
    Ready,
    Publish(i64, Box<Message>),
}

#[derive(Debug)]
struct Session {
    processor: Processor,
    alarm: Option<(u64, ScheduledSend)>,
    publishing: bool,
    waiting: bool,
}

fn now_ms() -> Result<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| HandlerError::Runtime(e.to_string()))?
        .as_millis()
        .try_into()
        .map_err(|_| HandlerError::Runtime("clock out of range".into()))
}

impl Session {
    fn schedule(&mut self, handle: &ActorHandle, next: Option<u64>) -> Result<()> {
        if self.alarm.as_ref().map(|(at, _)| *at) == next {
            return Ok(());
        }
        if let Some((_, alarm)) = self.alarm.take() {
            alarm.cancel();
        }
        if let Some(at) = next {
            // Recheck wall time after clock changes or suspend.
            let delay = Duration::from_millis(at.saturating_sub(now_ms()?).min(60_000));
            self.alarm = Some((at, handle.send_after(Command::Wake, delay)));
        }
        Ok(())
    }

    fn apply(&mut self, command: &Command, handle: &ActorHandle) -> Result<Option<Effect>> {
        let now = now_ms()?;
        match command {
            Command::Start => self.waiting = true,
            Command::Input(message) => {
                self.waiting = true;
                self.processor.expire(now, false)?;
                self.processor.input(message, now)?;
            }
            Command::Published(id) => {
                self.processor.store.ack(*id)?;
                self.publishing = false;
            }
            Command::Wake => {
                if let Some((_, alarm)) = self.alarm.take() {
                    alarm.cancel();
                }
            }
        }
        let next = self
            .processor
            .expire(now, matches!(command, Command::Start))?;
        self.schedule(handle, next)?;
        if !self.publishing {
            if let Some((id, message)) = self.processor.store.pending()? {
                self.publishing = true;
                return Ok(Some(Effect::Publish(id, Box::new(message))));
            }
            if std::mem::take(&mut self.waiting) {
                return Ok(Some(Effect::Ready));
            }
        }
        Ok(None)
    }
}

#[derive(Default, Debug)]
struct Owner(Option<Session>);

async fn drive(
    handle: ActorHandle,
    handler: &EmergentHandler,
    mut stream: MessageStream,
    mut effects: mpsc::Receiver<Result<Effect>>,
) -> Result<()> {
    let mut stop = signal(SignalKind::terminate())?;
    let mut ready = false;
    handle.send(Command::Start).await;
    loop {
        tokio::select! {
            biased;
            _ = stop.recv() => return Ok(()),
            effect = effects.recv() => match effect.ok_or("state actor stopped")?? {
                Effect::Ready => ready = true,
                Effect::Publish(id, message) => {
                    handler.publish_ack(*message).await?;
                    handle.send(Command::Published(id)).await;
                }
            },
            input = stream.next(), if ready => {
                let Some(message) = input else { return Ok(()); };
                ready = false;
                handle.send(Command::Input(Box::new(message))).await;
            }
        }
    }
}

#[tokio::main(worker_threads = 2)]
pub(super) async fn run(machine: impl Machine) -> Result<()> {
    let name = env::var("EMERGENT_NAME").unwrap_or_else(|_| format!("{}-handler", machine.kind()));
    let processor = config::prepare(machine, &name)?;
    let mut handler = EmergentHandler::connect(&name).await?;
    let stream = handler.subscribe(processor.machine.inputs()).await?;
    let mut app = ActonApp::launch_async().await;
    let mut actor = app.new_actor::<Owner>();
    actor.model.0 = Some(Session {
        processor,
        alarm: None,
        publishing: false,
        waiting: false,
    });
    let (tx, rx) = mpsc::channel(2);
    actor
        .mutate_on::<Command>(move |actor, ctx| {
            let handle = actor.handle().clone();
            let tx = tx.clone();
            let effect = tokio::task::block_in_place(|| {
                actor
                    .model
                    .0
                    .as_mut()
                    .ok_or_else(|| "missing state owner".into())
                    .and_then(|session| session.apply(ctx.message(), &handle))
                    .transpose()
            });
            Reply::pending(async move {
                if let Some(effect) = effect {
                    let _ = tx.send(effect).await;
                }
            })
        })
        .before_stop(|actor| {
            if let Some(session) = &actor.model.0
                && let Some((_, alarm)) = &session.alarm
            {
                alarm.cancel();
            }
            Reply::ready()
        });
    let result = drive(actor.start().await, &handler, stream, rx).await;
    let shutdown = app.shutdown_all().await;
    let disconnect = handler.disconnect().await;
    result?;
    shutdown.map_err(|e| HandlerError::Runtime(e.to_string()))?;
    disconnect?;
    Ok(())
}
