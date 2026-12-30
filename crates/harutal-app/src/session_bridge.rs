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
    Command {
        command: SessionCommand,
        cancel: Option<CancelToken>,
    },
    Close(oneshot::Sender<Result<(), AgentError>>),
}

/// Owns the serialized actor worker and its UI event stream.
pub struct SessionBridge {
    sender: mpsc::UnboundedSender<BridgeCommand>,
    settings_sender: mpsc::UnboundedSender<ConfigV1>,
    receiver: mpsc::UnboundedReceiver<UiEvent>,
    task: JoinHandle<()>,
    cancel: Arc<Mutex<CancelToken>>,
    latest_cancel: Mutex<Option<CancelToken>>,
}

fn lock_cancel(cancel: &Arc<Mutex<CancelToken>>) -> std::sync::MutexGuard<'_, CancelToken> {
    cancel
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn cancel_now(cancel: &Arc<Mutex<CancelToken>>) {
    lock_cancel(cancel).cancel();
}

fn lock_latest(
    cancel: &Mutex<Option<CancelToken>>,
) -> std::sync::MutexGuard<'_, Option<CancelToken>> {
    cancel
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn cancel_latest(cancel: &Mutex<Option<CancelToken>>) {
    if let Some(token) = lock_latest(cancel).clone() {
        token.cancel();
    }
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
        let mut actor = actor;
        let wake_rx = actor.take_wake_receiver();
        let task = runtime.spawn(run_actor(
            actor,
            commands,
            wake_rx,
            event_sender,
            context,
            settings_receiver,
        ));
        Self {
            sender,
            settings_sender,
            receiver,
            task,
            cancel,
            latest_cancel: Mutex::new(None),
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
            command => {
                let cancel = matches!(
                    command,
                    SessionCommand::SendMessage { .. }
                        | SessionCommand::SendMessageWithSources { .. }
                        | SessionCommand::FullCompaction
                )
                .then(|| {
                    let token = CancelToken::new();
                    *lock_latest(&self.latest_cancel) = Some(token.clone());
                    token
                });
                self.sender
                    .send(BridgeCommand::Command { command, cancel })
                    .map_err(|_error| BridgeClosed)
            }
        }
    }

    /// Cancels immediately, then queues Stop for durable settlement.
    ///
    /// # Errors
    /// Returns [`BridgeClosed`] if the actor worker has already stopped.
    pub fn stop(&self) -> Result<(), BridgeClosed> {
        cancel_now(&self.cancel);
        cancel_latest(&self.latest_cancel);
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
        cancel_latest(&self.latest_cancel);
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
        cancel_latest(&self.latest_cancel);
        self.task.abort();
    }
}

/// Waits for one wake signal, disabling the wake arm once its sender channel closes.
async fn wait_wake(wake_rx: &mut Option<mpsc::UnboundedReceiver<()>>) -> bool {
    let Some(receiver) = wake_rx.as_mut() else {
        std::future::pending::<()>().await;
        return false;
    };
    let woke = receiver.recv().await.is_some();
    if !woke {
        *wake_rx = None;
    }
    woke
}

async fn run_actor<A>(
    mut actor: A,
    mut commands: mpsc::UnboundedReceiver<BridgeCommand>,
    mut wake_rx: Option<mpsc::UnboundedReceiver<()>>,
    events: mpsc::UnboundedSender<UiEvent>,
    context: Context,
    settings: mpsc::UnboundedReceiver<ConfigV1>,
) where
    A: SessionCommandHandler + 'static,
{
    let settings = Arc::new(Mutex::new(settings));
    enum BridgeEvent {
        Command(BridgeCommand),
        Wake,
        Closed,
    }
    loop {
        let event = tokio::select! {
            biased;
            command = commands.recv() => match command {
                Some(command) => Some(BridgeEvent::Command(command)),
                None => Some(BridgeEvent::Closed),
            },
            woke = wait_wake(&mut wake_rx) => woke.then_some(BridgeEvent::Wake),
        };
        let Some(event) = event else {
            continue;
        };
        match event {
            BridgeEvent::Closed => return,
            BridgeEvent::Wake => {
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
                    .handle_with_cancel(
                        SessionCommand::DeliverInbound,
                        None,
                        live_sender,
                        Some(settings),
                    )
                    .await;
                let _unused = forward.await;
                if let Err(error) = result
                    && events.send(UiEvent::command_error(&error)).is_err()
                {
                    return;
                }
                context.request_repaint();
            }
            BridgeEvent::Command(BridgeCommand::Command {
                command,
                cancel: bound,
            }) => {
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
                    .handle_with_cancel(command, bound, live_sender, Some(settings))
                    .await;
                let _unused = forward.await;
                if let Err(error) = result
                    && events.send(UiEvent::command_error(&error)).is_err()
                {
                    return;
                }
                context.request_repaint();
            }
            BridgeEvent::Command(BridgeCommand::Close(acknowledge)) => {
                let result = actor.handle(SessionCommand::Close).await;
                let (result, closing_events) = match result {
                    Ok(closing) => (Ok(()), closing),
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

    struct AsyncGate {
        entered: tokio::sync::Semaphore,
        release: tokio::sync::Semaphore,
    }

    impl AsyncGate {
        fn new() -> Self {
            Self {
                entered: tokio::sync::Semaphore::new(0),
                release: tokio::sync::Semaphore::new(0),
            }
        }

        async fn block(&self) {
            self.entered.add_permits(1);
            let permit = self.release.acquire().await.expect("release gate opens");
            permit.forget();
        }

        async fn wait_entered(&self) {
            let permit = self.entered.acquire().await.expect("gate was entered");
            permit.forget();
        }

        fn release(&self) {
            self.release.add_permits(1);
        }
    }

    struct BoundActor {
        gate: Arc<AsyncGate>,
        calls: Arc<AtomicUsize>,
        block_send: bool,
        block_rename: bool,
    }

    impl SessionCommandHandler for BoundActor {
        fn handle<'a>(
            &'a mut self,
            command: SessionCommand,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<UiEvent>, AgentError>> + Send + 'a>> {
            Box::pin(async move {
                Ok(if command == SessionCommand::Close {
                    vec![UiEvent::StatusChanged(SessionStatus::Closed)]
                } else {
                    Vec::new()
                })
            })
        }

        fn handle_with_cancel<'a>(
            &'a mut self,
            command: SessionCommand,
            cancel: Option<CancelToken>,
            events: mpsc::UnboundedSender<UiEvent>,
            _settings: Option<Arc<Mutex<mpsc::UnboundedReceiver<ConfigV1>>>>,
        ) -> Pin<Box<dyn Future<Output = Result<(), AgentError>> + Send + 'a>> {
            Box::pin(async move {
                match command {
                    SessionCommand::SendMessage { .. }
                    | SessionCommand::SendMessageWithSources { .. } => {
                        let token = cancel.ok_or_else(|| {
                            AgentError::InvalidState(
                                "bridge did not bind a Send cancellation token".to_owned(),
                            )
                        })?;
                        if self.block_send {
                            self.gate.block().await;
                        }
                        if !token.is_cancelled() {
                            self.calls.fetch_add(1, Ordering::SeqCst);
                        }
                        let _ignored = events.send(UiEvent::StatusChanged(SessionStatus::Idle));
                        Ok(())
                    }
                    SessionCommand::RenameSession { .. } => {
                        if self.block_rename {
                            self.gate.block().await;
                        }
                        Ok(())
                    }
                    _ => Ok(()),
                }
            })
        }

        fn close<'a>(
            &'a mut self,
        ) -> Pin<Box<dyn Future<Output = Result<(), AgentError>> + Send + 'a>> {
            Box::pin(async { Ok(()) })
        }
    }

    async fn expect_status(bridge: &mut SessionBridge, expected: SessionStatus) {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                match bridge.recv().await {
                    Some(UiEvent::StatusChanged(status)) if status == expected => break,
                    Some(_) => {}
                    None => panic!("session bridge closed before {expected:?}"),
                }
            }
        })
        .await
        .expect("expected status event arrives");
    }

    fn send(text: &str) -> SessionCommand {
        SessionCommand::SendMessage {
            text: text.to_owned(),
            images: Vec::new(),
        }
    }

    #[tokio::test]
    async fn stop_immediately_after_send_cancels_bound_turn_and_next_send_is_fresh() {
        let runtime = tokio::runtime::Handle::current();
        let gate = Arc::new(AsyncGate::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let actor = BoundActor {
            gate: Arc::clone(&gate),
            calls: Arc::clone(&calls),
            block_send: true,
            block_rename: false,
        };
        let cancel = Arc::new(Mutex::new(CancelToken::new()));
        let mut bridge =
            SessionBridge::spawn(actor, &runtime, Context::default(), Arc::clone(&cancel));
        bridge.send(send("first")).unwrap();
        gate.wait_entered().await;
        bridge.stop().unwrap();
        bridge.stop().unwrap();
        assert!(lock_cancel(&cancel).is_cancelled());
        gate.release();
        expect_status(&mut bridge, SessionStatus::Idle).await;
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        gate.release();
        bridge.send(send("second")).unwrap();
        expect_status(&mut bridge, SessionStatus::Idle).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "an old Stop must not cancel the fresh Send"
        );
        bridge.close().await.unwrap();
    }

    #[tokio::test]
    async fn stop_before_send_dequeue_cancels_the_queued_send() {
        let runtime = tokio::runtime::Handle::current();
        let gate = Arc::new(AsyncGate::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let actor = BoundActor {
            gate: Arc::clone(&gate),
            calls: Arc::clone(&calls),
            block_send: false,
            block_rename: true,
        };
        let cancel = Arc::new(Mutex::new(CancelToken::new()));
        let mut bridge =
            SessionBridge::spawn(actor, &runtime, Context::default(), Arc::clone(&cancel));
        bridge
            .send(SessionCommand::RenameSession {
                title: "hold the actor".to_owned(),
            })
            .unwrap();
        gate.wait_entered().await;
        bridge.send(send("queued before stop")).unwrap();
        bridge.stop().unwrap();
        gate.release();
        expect_status(&mut bridge, SessionStatus::Idle).await;
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        bridge.send(send("fresh after stop")).unwrap();
        expect_status(&mut bridge, SessionStatus::Idle).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        bridge.close().await.unwrap();
    }

    #[tokio::test]
    async fn stopping_one_session_bridge_leaves_another_session_running() {
        let runtime = tokio::runtime::Handle::current();
        let gate = Arc::new(AsyncGate::new());
        let calls_first = Arc::new(AtomicUsize::new(0));
        let calls_second = Arc::new(AtomicUsize::new(0));
        let first_actor = BoundActor {
            gate: Arc::clone(&gate),
            calls: Arc::clone(&calls_first),
            block_send: true,
            block_rename: false,
        };
        let second_actor = BoundActor {
            gate: Arc::new(AsyncGate::new()),
            calls: Arc::clone(&calls_second),
            block_send: false,
            block_rename: false,
        };
        let cancel_first = Arc::new(Mutex::new(CancelToken::new()));
        let cancel_second = Arc::new(Mutex::new(CancelToken::new()));
        let mut first = SessionBridge::spawn(
            first_actor,
            &runtime,
            Context::default(),
            Arc::clone(&cancel_first),
        );
        let mut second = SessionBridge::spawn(
            second_actor,
            &runtime,
            Context::default(),
            Arc::clone(&cancel_second),
        );
        first.send(send("first session")).unwrap();
        gate.wait_entered().await;
        second.send(send("second session")).unwrap();
        expect_status(&mut second, SessionStatus::Idle).await;
        assert_eq!(calls_second.load(Ordering::SeqCst), 1);

        first.stop().unwrap();
        assert!(lock_cancel(&cancel_first).is_cancelled());
        assert!(!lock_cancel(&cancel_second).is_cancelled());
        gate.release();
        expect_status(&mut first, SessionStatus::Idle).await;
        assert_eq!(calls_first.load(Ordering::SeqCst), 0);
        assert_eq!(calls_second.load(Ordering::SeqCst), 1);
        first.close().await.unwrap();
        second.close().await.unwrap();
    }
}
