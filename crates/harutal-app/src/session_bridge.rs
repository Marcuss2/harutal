//! Tokio session command dispatch, UI event forwarding, and repaint notifications.

use std::sync::{Arc, Mutex};

use egui::Context;
use harutal_agent::protocol::{AgentError, SessionCommand, SessionCommandHandler, UiEvent};
use harutal_config::schema::ConfigV1;
use harutal_core::traits::CancelToken;
use thiserror::Error;
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

/// The GUI command channel closed before the command could be submitted.
#[derive(Debug, Error)]
#[error("the session actor command channel is closed")]
pub struct BridgeClosed;

enum BridgeCommand {
    Command(SessionCommand),
    Close(oneshot::Sender<Result<(), AgentError>>),
}

/// Owns the serialized actor worker and its UI event stream.
pub struct SessionBridge {
    sender: mpsc::UnboundedSender<BridgeCommand>,
    settings_sender: mpsc::UnboundedSender<ConfigV1>,
    receiver: mpsc::UnboundedReceiver<UiEvent>,
    task: JoinHandle<()>,
    cancel: Arc<Mutex<CancelToken>>,
}

fn lock_cancel(cancel: &Arc<Mutex<CancelToken>>) -> std::sync::MutexGuard<'_, CancelToken> {
    cancel
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn cancel_now(cancel: &Arc<Mutex<CancelToken>>) {
    lock_cancel(cancel).cancel();
}

impl SessionBridge {
    /// Spawns a serialized actor on the supplied runtime.
    #[must_use]
    pub fn spawn<A>(
        actor: A,
        runtime: &Handle,
        context: Context,
        cancel: Arc<Mutex<CancelToken>>,
    ) -> Self
    where
        A: SessionCommandHandler + 'static,
    {
        let (sender, commands) = mpsc::unbounded_channel();
        let (settings_sender, settings_receiver) = mpsc::unbounded_channel();
        let (event_sender, receiver) = mpsc::unbounded_channel();
        let worker_cancel = Arc::clone(&cancel);
        let task = runtime.spawn(run_actor(
            actor,
            commands,
            event_sender,
            context,
            worker_cancel,
            settings_receiver,
        ));
        Self {
            sender,
            settings_sender,
            receiver,
            task,
            cancel,
        }
    }

    /// Queues one typed session command without blocking the GUI thread.
    ///
    /// # Errors
    /// Returns [`BridgeClosed`] if the actor worker has already stopped.
    pub fn send(&self, command: SessionCommand) -> Result<(), BridgeClosed> {
        match command {
            SessionCommand::UpdateSettings(config) => self
                .settings_sender
                .send(*config)
                .map_err(|_error| BridgeClosed),
            command => self
                .sender
                .send(BridgeCommand::Command(command))
                .map_err(|_error| BridgeClosed),
        }
    }

    /// Cancels immediately, then queues Stop for durable settlement.
    ///
    /// # Errors
    /// Returns [`BridgeClosed`] if the actor worker has already stopped.
    pub fn stop(&self) -> Result<(), BridgeClosed> {
        cancel_now(&self.cancel);
        self.send(SessionCommand::Stop)
    }

    /// Receives the next UI event without blocking the GUI thread.
    ///
    /// # Errors
    /// Returns [`mpsc::error::TryRecvError::Empty`] when no event is ready, or
    /// [`mpsc::error::TryRecvError::Disconnected`] after the actor worker exits.
    pub fn try_recv(&mut self) -> Result<UiEvent, mpsc::error::TryRecvError> {
        self.receiver.try_recv()
    }

    /// Receives the next UI event asynchronously.
    pub async fn recv(&mut self) -> Option<UiEvent> {
        self.receiver.recv().await
    }

    /// Closes the actor and waits for its worker to finish.
    ///
    /// # Errors
    /// Returns the actor's close error, or an invalid-state error if the worker
    /// cannot acknowledge the close command.
    pub async fn close(mut self) -> Result<(), AgentError> {
        cancel_now(&self.cancel);
        let (sender, receiver) = oneshot::channel();
        let result = match self.sender.send(BridgeCommand::Close(sender)) {
            Ok(()) => receiver.await.unwrap_or_else(|_| {
                Err(AgentError::InvalidState(
                    "session actor closed without a close acknowledgement".to_owned(),
                ))
            }),
            Err(_) => Err(AgentError::InvalidState(
                "session actor command channel is closed".to_owned(),
            )),
        };
        let _unused = (&mut self.task).await;
        result
    }
}

impl Drop for SessionBridge {
    fn drop(&mut self) {
        cancel_now(&self.cancel);
        self.task.abort();
    }
}

async fn run_actor<A>(
    mut actor: A,
    mut commands: mpsc::UnboundedReceiver<BridgeCommand>,
    events: mpsc::UnboundedSender<UiEvent>,
    context: Context,
    cancel: Arc<Mutex<CancelToken>>,
    settings: mpsc::UnboundedReceiver<ConfigV1>,
) where
    A: SessionCommandHandler + 'static,
{
    let settings = Arc::new(Mutex::new(settings));
    while let Some(command) = commands.recv().await {
        match command {
            BridgeCommand::Command(command) => {
                if lock_cancel(&cancel).is_cancelled() && command != SessionCommand::Stop {
                    *lock_cancel(&cancel) = CancelToken::new();
                }
                let (live_sender, mut live_receiver) = mpsc::unbounded_channel();
                let output = events.clone();
                let repaint = context.clone();
                let forward = tokio::spawn(async move {
                    while let Some(event) = live_receiver.recv().await {
                        if output.send(event).is_err() {
                            break;
                        }
                        repaint.request_repaint();
                    }
                });
                let settings = Arc::clone(&settings);
                let result = actor
                    .handle_with_events(command, live_sender, Some(settings))
                    .await;
                let _unused = forward.await;
                if let Err(error) = result
                    && events.send(UiEvent::command_error(&error)).is_err()
                {
                    return;
                }
                context.request_repaint();
            }
            BridgeCommand::Close(acknowledge) => {
                let result = actor.handle(SessionCommand::Close).await;
                let (result, closing_events) = match result {
                    Ok(events) => (Ok(()), events),
                    Err(error) => (Err(error), Vec::new()),
                };
                for event in closing_events {
                    let _ignored = events.send(event);
                }
                context.request_repaint();
                let _ignored = acknowledge.send(result);
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::Pin;

    use harutal_agent::protocol::CommandErrorKind;
    use harutal_agent::protocol::SessionStatus;
    use harutal_agent::protocol::StreamChannel;
    use harutal_core::error::{CompactionError, ToolError};
    use harutal_core::ids::{StepId, TurnId};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    struct EchoActor;

    struct NoopActor;

    impl SessionCommandHandler for NoopActor {
        fn handle<'a>(
            &'a mut self,
            command: SessionCommand,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<UiEvent>, AgentError>> + Send + 'a>> {
            Box::pin(async move {
                if command == SessionCommand::Close {
                    return Ok(Vec::new());
                }
                Err(AgentError::Tool(ToolError::Compaction(
                    CompactionError::Noop {
                        reason: "nothing eligible".to_owned(),
                    },
                )))
            })
        }

        fn close<'a>(
            &'a mut self,
        ) -> Pin<Box<dyn Future<Output = Result<(), AgentError>> + Send + 'a>> {
            Box::pin(async { Ok(()) })
        }
    }

    impl SessionCommandHandler for EchoActor {
        fn handle<'a>(
            &'a mut self,
            command: SessionCommand,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<UiEvent>, AgentError>> + Send + 'a>> {
            Box::pin(async move {
                Ok(match command {
                    SessionCommand::Stop => vec![UiEvent::StatusChanged(SessionStatus::Idle)],
                    SessionCommand::Close => vec![UiEvent::StatusChanged(SessionStatus::Closed)],
                    _ => vec![UiEvent::StatusChanged(SessionStatus::RunningTurn)],
                })
            })
        }

        fn close<'a>(
            &'a mut self,
        ) -> Pin<Box<dyn Future<Output = Result<(), AgentError>> + Send + 'a>> {
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test]
    async fn forwards_events_and_cancels_stop_immediately() {
        let runtime = tokio::runtime::Handle::current();
        let egui = Context::default();
        let cancel = Arc::new(Mutex::new(CancelToken::new()));
        let mut bridge = SessionBridge::spawn(EchoActor, &runtime, egui, Arc::clone(&cancel));
        bridge.send(SessionCommand::FullCompaction).unwrap();
        assert_eq!(
            bridge.recv().await,
            Some(UiEvent::StatusChanged(SessionStatus::RunningTurn))
        );
        bridge.stop().unwrap();
        assert!(lock_cancel(&cancel).is_cancelled());
        assert_eq!(
            bridge.recv().await,
            Some(UiEvent::StatusChanged(SessionStatus::Idle))
        );
        bridge.close().await.unwrap();
    }

    #[tokio::test]
    async fn preserves_typed_noop_compaction_errors() {
        let runtime = tokio::runtime::Handle::current();
        let cancel = Arc::new(Mutex::new(CancelToken::new()));
        let mut bridge = SessionBridge::spawn(NoopActor, &runtime, Context::default(), cancel);
        bridge.send(SessionCommand::FullCompaction).unwrap();
        assert!(matches!(
            bridge.recv().await,
            Some(UiEvent::CommandError {
                kind: CommandErrorKind::NoopCompaction,
                ..
            })
        ));
        bridge.close().await.unwrap();
    }

    struct SlowActor;

    impl SessionCommandHandler for SlowActor {
        fn handle<'a>(
            &'a mut self,
            _command: SessionCommand,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<UiEvent>, AgentError>> + Send + 'a>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn handle_with_events<'a>(
            &'a mut self,
            _command: SessionCommand,
            events: mpsc::UnboundedSender<UiEvent>,
            _settings: Option<Arc<Mutex<mpsc::UnboundedReceiver<ConfigV1>>>>,
        ) -> Pin<Box<dyn Future<Output = Result<(), AgentError>> + Send + 'a>> {
            Box::pin(async move {
                events
                    .send(UiEvent::StreamDelta {
                        turn_id: TurnId::from_u128(1),
                        step_id: StepId::from_u128(2),
                        channel: StreamChannel::Text,
                        text: "live".to_owned(),
                    })
                    .map_err(|error| {
                        AgentError::InvalidState(format!("live send failed: {error}"))
                    })?;
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                Ok(())
            })
        }

        fn close<'a>(
            &'a mut self,
        ) -> Pin<Box<dyn Future<Output = Result<(), AgentError>> + Send + 'a>> {
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test]
    async fn requests_repaint_for_each_live_event_before_completion() {
        let runtime = tokio::runtime::Handle::current();
        let egui = Context::default();
        let repaints = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&repaints);
        egui.set_request_repaint_callback(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        let cancel = Arc::new(Mutex::new(CancelToken::new()));
        let mut bridge = SessionBridge::spawn(SlowActor, &runtime, egui, cancel);
        bridge.send(SessionCommand::FullCompaction).unwrap();
        assert!(matches!(
            bridge.recv().await,
            Some(UiEvent::StreamDelta { .. })
        ));
        assert!(repaints.load(Ordering::SeqCst) > 0);
        bridge.close().await.unwrap();
    }
}
