//! Managed background connection and watch loop for interactive clients.
//!
//! [`SessionHandle`] runs [`Reconnect`] and [`Driver`] on Tokio, keeps the
//! current live [`Client`] accessible
//! for direct RPCs, and pushes sequenced [`SessionEvent`] updates to a caller
//! callback (such as a GUI `AppHandle`).

use tokio::sync::{mpsc, watch};

use crate::{
    Client, Driver, Endpoint, Error, Reconnect,
    core::{Change, SessionId, Ticket},
    protocol::{
        Environment, Harness, Hello, ListEnvironments, ListHarnesses, Snapshot, ThreadId,
        ThreadSnapshot, WorkspaceSnapshot,
    },
};

/// Active connection handles valid for [`Self::session`].
#[derive(Debug, Clone)]
pub struct LiveConnection {
    pub session: SessionId,
    pub client: Client,
    pub same_host: bool,
    pub environment: String,
}

/// Sequenced lifecycle and push events emitted by a [`SessionHandle`].
#[derive(Debug)]
pub enum SessionEvent {
    /// Resolved server endpoint string (emitted once at startup).
    Endpoint(String),
    /// A new connection completed its handshake and restored baseline watches.
    Connected {
        session: SessionId,
        hello: Hello,
        same_host: bool,
        environments: Vec<Environment>,
        harnesses: Vec<Harness>,
        workspace: Snapshot<WorkspaceSnapshot>,
        thread: Option<(ThreadId, Box<ThreadSnapshot>)>,
    },
    /// One sequenced workspace, thread, or git change from the active session.
    Change {
        session: SessionId,
        /// Generation tag for thread/git watch baselines (`Ticket::default()`
        /// for push deltas).
        generation: Ticket,
        change: Change,
    },
    /// Switching the active thread watch failed with a non-disconnect error.
    WatchThreadFailed {
        session: SessionId,
        thread: ThreadId,
        previous: Option<ThreadId>,
        generation: Ticket,
        error: Error,
    },
    /// Switching the active git watch failed with a non-disconnect error.
    WatchGitFailed {
        session: SessionId,
        thread: ThreadId,
        generation: Ticket,
        error: Error,
    },
    /// Connection attempt failed or an established session dropped.
    Disconnected { error: Error, was_connected: bool },
    /// Configuration or runtime startup error before dialing.
    Fatal(String),
}

enum Control {
    WatchThread(ThreadId, Ticket),
    UnwatchThread,
    WatchGit(ThreadId, Ticket),
    UnwatchGit,
    SwitchEnvironment {
        environment: String,
        thread: Option<ThreadId>,
    },
    Reconnect,
}

/// Handle to a background [`Driver`] + [`Reconnect`] loop.
#[derive(Clone)]
pub struct SessionHandle {
    /// The loop this handle drives; `None` when detached.
    attached: Option<Attached>,
    /// The connection the session loop has up, which it alone publishes.
    live: watch::Receiver<Option<LiveConnection>>,
}

#[derive(Clone)]
struct Attached {
    control: mpsc::UnboundedSender<Control>,
    runtime: tokio::runtime::Handle,
}

impl std::fmt::Debug for SessionHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionHandle")
            .field("attached", &self.attached.is_some())
            .field("connected", &self.live().is_some())
            .finish_non_exhaustive()
    }
}

impl Default for SessionHandle {
    fn default() -> Self {
        Self::detached()
    }
}

/// What a session loop needs from the handle that starts it.
struct LoopEnds {
    control: mpsc::UnboundedReceiver<Control>,
    live: watch::Sender<Option<LiveConnection>>,
}

impl SessionHandle {
    /// Inert handle with no background thread, for headless scenes and tests.
    #[must_use]
    pub fn detached() -> Self {
        Self {
            attached: None,
            live: watch::channel(None).1,
        }
    }

    /// Drives a session on the caller's Tokio runtime.
    ///
    /// # Panics
    /// Panics when called outside a Tokio runtime.
    #[must_use]
    pub fn start(
        endpoint: Endpoint,
        selected: Option<ThreadId>,
        on_event: impl Fn(SessionEvent) + Send + Sync + 'static,
    ) -> Self {
        let (handle, ends) = Self::attach(tokio::runtime::Handle::current());
        tokio::spawn(async move {
            run_loop(Ok(endpoint), ends, None, selected, &on_event).await;
        });
        handle
    }

    /// Starts a background thread with its own Tokio runtime driving
    /// `endpoint`.
    ///
    /// The returned receiver fires once the first connection attempt completes
    /// (whether connected or failed), which headless tooling uses to wait for
    /// initial state.
    pub fn spawn(
        endpoint: std::result::Result<Endpoint, String>,
        selected: Option<ThreadId>,
        on_event: impl Fn(SessionEvent) + Send + Sync + 'static,
    ) -> (Self, std::sync::mpsc::Receiver<()>) {
        let (first_tx, first_rx) = std::sync::mpsc::channel();
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(error) => {
                tracing::error!(
                    error = &error as &dyn std::error::Error,
                    "could not start the connection runtime"
                );
                on_event(SessionEvent::Fatal(format!(
                    "Couldn’t start the connection thread: {error}"
                )));
                let _ = first_tx.send(());
                return (Self::detached(), first_rx);
            }
        };
        let (handle, ends) = Self::attach(runtime.handle().clone());
        std::thread::spawn(move || {
            runtime.block_on(run_loop(
                endpoint,
                ends,
                Some(first_tx),
                selected,
                &on_event,
            ));
        });
        (handle, first_rx)
    }

    fn attach(runtime: tokio::runtime::Handle) -> (Self, LoopEnds) {
        let (control, control_rx) = mpsc::unbounded_channel();
        let (live, watched) = watch::channel(None);
        let handle = Self {
            attached: Some(Attached { control, runtime }),
            live: watched,
        };
        (
            handle,
            LoopEnds {
                control: control_rx,
                live,
            },
        )
    }

    /// Returns the currently active connection handles, if connected.
    #[must_use]
    pub fn live(&self) -> Option<LiveConnection> {
        self.live.borrow().clone()
    }

    /// Returns a handle to the background Tokio runtime, if started.
    #[must_use]
    pub fn runtime(&self) -> Option<tokio::runtime::Handle> {
        self.attached
            .as_ref()
            .map(|attached| attached.runtime.clone())
    }

    /// Watches `thread` on the active (or next) session, tagging the baseline
    /// with `generation`.
    pub fn watch_thread(&self, thread: ThreadId, generation: Ticket) {
        self.send(Control::WatchThread(thread, generation));
    }

    /// Releases the active thread watch.
    pub fn unwatch_thread(&self) {
        self.send(Control::UnwatchThread);
    }

    /// Watches Git status for `thread` on the active session, tagging the
    /// baseline with `generation`.
    pub fn watch_git(&self, thread: ThreadId, generation: Ticket) {
        self.send(Control::WatchGit(thread, generation));
    }

    /// Releases the active Git watch.
    pub fn unwatch_git(&self) {
        self.send(Control::UnwatchGit);
    }

    /// Reconnects against `environment`, optionally watching `thread` once up.
    pub fn switch_environment(&self, environment: String, thread: Option<ThreadId>) {
        self.send(Control::SwitchEnvironment {
            environment,
            thread,
        });
    }

    /// Triggers an immediate reconnect attempt instead of waiting for backoff.
    pub fn reconnect(&self) {
        self.send(Control::Reconnect);
    }

    fn send(&self, control: Control) {
        if let Some(attached) = &self.attached {
            let _ = attached.control.send(control);
        }
    }
}

fn set_live(slot: &watch::Sender<Option<LiveConnection>>, value: Option<LiveConnection>) {
    slot.send_replace(value);
}

fn signal(first: &mut Option<std::sync::mpsc::Sender<()>>) {
    if let Some(tx) = first.take() {
        let _ = tx.send(());
    }
}

enum Ended {
    Quit,
    SetupFailed(Error),
    Lost(Error),
    SwitchEnvironment {
        environment: String,
        thread: Option<ThreadId>,
    },
}

async fn run_loop(
    endpoint: std::result::Result<Endpoint, String>,
    LoopEnds {
        control: mut rx,
        live,
    }: LoopEnds,
    mut first: Option<std::sync::mpsc::Sender<()>>,
    mut selected: Option<ThreadId>,
    on_event: &(dyn Fn(SessionEvent) + Send + Sync),
) {
    let endpoint = match endpoint {
        Ok(endpoint) => endpoint,
        Err(detail) => {
            on_event(SessionEvent::Fatal(detail));
            signal(&mut first);
            while rx.recv().await.is_some() {}
            return;
        }
    };
    on_event(SessionEvent::Endpoint(endpoint.to_string()));

    let mut next_id = 0_u64;
    let mut reconnect = Reconnect::new(endpoint);
    let mut recovery = crate::core::Recovery::default();

    loop {
        let Some(dialed) = dial(&mut reconnect, &mut rx, &mut selected).await else {
            return;
        };
        let (error, was_connected) = match dialed {
            Ok(mut driver) => {
                driver.restore_recovery(std::mem::take(&mut recovery));
                next_id = next_id.wrapping_add(1).max(1);
                let session_id = SessionId(next_id);
                let ended = drive_session(
                    session_id,
                    &mut driver,
                    &mut rx,
                    &live,
                    &mut selected,
                    &mut first,
                    on_event,
                )
                .await;
                recovery = driver.take_recovery();
                match ended {
                    Ended::Quit => {
                        set_live(&live, None);
                        return;
                    }
                    Ended::SwitchEnvironment {
                        environment,
                        thread,
                    } => {
                        set_live(&live, None);
                        recovery = crate::core::Recovery::default();
                        reconnect.select_environment(environment);
                        selected = thread;
                        continue;
                    }
                    Ended::SetupFailed(error) => {
                        set_live(&live, None);
                        reconnect.failed(&error);
                        (error, false)
                    }
                    Ended::Lost(error) => {
                        set_live(&live, None);
                        reconnect.lost(&error);
                        (error, true)
                    }
                }
            }
            Err(error) => {
                reconnect.failed(&error);
                (error, false)
            }
        };

        on_event(SessionEvent::Disconnected {
            error,
            was_connected,
        });
        signal(&mut first);

        loop {
            tokio::select! {
                () = reconnect.wait() => break,
                control = rx.recv() => match control {
                    Some(Control::WatchThread(id, _)) => selected = Some(id),
                    Some(Control::UnwatchThread) => selected = None,
                    Some(Control::WatchGit(_, _) | Control::UnwatchGit) => {}
                    Some(Control::SwitchEnvironment { environment, thread }) => {
                        recovery = crate::core::Recovery::default();
                        reconnect.select_environment(environment);
                        selected = thread;
                        break;
                    }
                    Some(Control::Reconnect) => {
                        reconnect.reset();
                        break;
                    }
                    None => return,
                },
            }
        }
    }
}

async fn dial(
    reconnect: &mut Reconnect,
    rx: &mut mpsc::UnboundedReceiver<Control>,
    selected: &mut Option<ThreadId>,
) -> Option<crate::Result<Driver>> {
    loop {
        let switched = {
            let connect = reconnect.connect();
            tokio::pin!(connect);
            loop {
                tokio::select! {
                    result = &mut connect => return Some(result),
                    control = rx.recv() => match control? {
                        Control::WatchThread(id, _) => *selected = Some(id),
                        Control::UnwatchThread => *selected = None,
                        Control::WatchGit(_, _) | Control::UnwatchGit | Control::Reconnect => {}
                        Control::SwitchEnvironment { environment, thread } => {
                            break (environment, thread);
                        }
                    },
                }
            }
        };
        reconnect.select_environment(switched.0);
        *selected = switched.1;
    }
}

async fn drive_session(
    session_id: SessionId,
    driver: &mut Driver,
    rx: &mut mpsc::UnboundedReceiver<Control>,
    live: &watch::Sender<Option<LiveConnection>>,
    selected: &mut Option<ThreadId>,
    first: &mut Option<std::sync::mpsc::Sender<()>>,
    on_event: &(dyn Fn(SessionEvent) + Send + Sync),
) -> Ended {
    let hello = driver.hello().clone();
    let same_host = driver.same_host();
    let client = driver.requests();

    let (harnesses, environments) = match tokio::try_join!(
        client.request(&ListHarnesses {}),
        client.request(&ListEnvironments {}),
    ) {
        Ok(tuple) => tuple,
        Err(error) => return Ended::SetupFailed(error),
    };
    let restored = match driver.restore_watches(*selected).await {
        Ok(restored) => restored,
        Err(error) => return Ended::SetupFailed(error),
    };
    *selected = restored.thread.as_ref().map(|(id, _)| *id);

    set_live(
        live,
        Some(LiveConnection {
            session: session_id,
            client,
            same_host,
            environment: hello.environment.clone(),
        }),
    );

    on_event(SessionEvent::Connected {
        session: session_id,
        hello,
        same_host,
        environments: environments.environments,
        harnesses: harnesses.harnesses,
        workspace: restored.workspace,
        thread: restored.thread,
    });
    signal(first);

    let mut thread_gen = Ticket::default();
    let mut git_watched: Option<(ThreadId, Ticket)> = None;

    loop {
        tokio::select! {
            incoming = driver.recv() => {
                let Some(incoming) = incoming else {
                    let reason = driver.requests().close_reason()
                        .unwrap_or_else(|| "the notification stream ended".into());
                    return Ended::Lost(Error::Closed(reason));
                };
                match driver.accept(incoming).await {
                    Ok(Some(change)) => {
                        let removed = match &change {
                            Change::ThreadRemoved { thread } => Some(*thread),
                            _ => None,
                        };
                        let generation = match &change {
                            Change::Git { .. } => git_watched.map_or_else(Ticket::default, |(_, g)| g),
                            Change::Thread { .. }
                            | Change::ThreadSnapshot { .. }
                            | Change::ThreadRemoved { .. } => thread_gen,
                            _ => Ticket::default(),
                        };
                        on_event(SessionEvent::Change {
                            session: session_id,
                            generation,
                            change,
                        });
                        if let Some(thread) = removed {
                            if *selected == Some(thread) {
                                *selected = None;
                                thread_gen = Ticket::default();
                            }
                            if git_watched.is_some_and(|(watched, _)| watched == thread) {
                                git_watched = None;
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(error) => return Ended::Lost(error),
                }
            }
            control = rx.recv() => match control {
                None => return Ended::Quit,
                Some(control) => {
                    if let Some(ended) = handle_control(
                        session_id,
                        driver,
                        selected,
                        &mut thread_gen,
                        &mut git_watched,
                        control,
                        on_event,
                    )
                    .await
                    {
                        return ended;
                    }
                }
            }
        }
    }
}

async fn handle_control(
    session_id: SessionId,
    driver: &mut Driver,
    selected: &mut Option<ThreadId>,
    thread_gen: &mut Ticket,
    git_watched: &mut Option<(ThreadId, Ticket)>,
    control: Control,
    on_event: &(dyn Fn(SessionEvent) + Send + Sync),
) -> Option<Ended> {
    match control {
        Control::WatchThread(thread, generation) => {
            let previous = *selected;
            match driver.watch_thread(thread).await {
                Ok(Some(change)) => {
                    *selected = Some(thread);
                    *thread_gen = generation;
                    on_event(SessionEvent::Change {
                        session: session_id,
                        generation,
                        change,
                    });
                }
                Ok(None) => {
                    return Some(Ended::Lost(Error::Closed("the subscription ended".into())));
                }
                Err(error) => {
                    let closed = match &error {
                        Error::Closed(reason) => Some(Error::Closed(reason.clone())),
                        _ => None,
                    };
                    on_event(SessionEvent::WatchThreadFailed {
                        session: session_id,
                        thread,
                        previous,
                        generation,
                        error,
                    });
                    if let Some(closed) = closed {
                        return Some(Ended::Lost(closed));
                    }
                }
            }
        }
        Control::UnwatchThread => {
            *selected = None;
            *thread_gen = Ticket::default();
            if let Err(error @ Error::Closed(_)) = driver.unwatch_thread().await {
                return Some(Ended::Lost(error));
            }
        }
        Control::WatchGit(thread, generation) => {
            if *git_watched == Some((thread, generation)) {
                return None;
            }
            *git_watched = Some((thread, generation));
            match driver.watch_git(thread).await {
                Ok(Some(change)) => on_event(SessionEvent::Change {
                    session: session_id,
                    generation,
                    change,
                }),
                Ok(None) => {}
                Err(error @ Error::Closed(_)) => return Some(Ended::Lost(error)),
                Err(error) => {
                    *git_watched = None;
                    on_event(SessionEvent::WatchGitFailed {
                        session: session_id,
                        thread,
                        generation,
                        error,
                    });
                }
            }
        }
        Control::UnwatchGit => {
            if git_watched.take().is_some()
                && let Err(error @ Error::Closed(_)) = driver.unwatch_git().await
            {
                return Some(Ended::Lost(error));
            }
        }
        Control::SwitchEnvironment {
            environment,
            thread,
        } => {
            return Some(Ended::SwitchEnvironment {
                environment,
                thread,
            });
        }
        Control::Reconnect => {}
    }
    None
}
