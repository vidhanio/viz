//! Background server connection runtime: connects (retrying while offline),
//! watches the selected thread, and feeds typed [`crate::update::ServerMsg`]
//! events back into the UI.

use std::{collections::HashMap, sync::Arc, time::Duration};

use rune::AppHandle;
use tokio::{sync::mpsc, task::JoinSet};
use viz_client::{
    Client, Connection, ContentClient, Endpoint, Error,
    core::{Change, Core, Event},
    driver,
    protocol::{
        CancelTask, ClientInfo, ClientKind, ConfigureThread, DeleteDraft, DeleteThread, Draft,
        DraftId, ListEnvironments, ListHarnesses, ListTasks, MoveThread, Notification, SaveDraft,
        StopThread, ThreadChange, ThreadId,
    },
};

use super::{ServerEffect, git, offline, platform};
use crate::{
    app::Desktop,
    model::{SessionId, Status, Ticket},
    update::{Msg, ServerMsg},
};

/// Delay between reconnect attempts while disconnected.
const RETRY: Duration = Duration::from_secs(3);
const MAX_RETRY: Duration = Duration::from_secs(60);
/// How often [`Session::drive`] checks the content WebSocket.
///
/// The content plane is a second socket: when it alone dropped, the control
/// socket kept the session alive while every hydration, file, and attachment
/// read failed against the dead handle until something else reconnected.
/// [`ContentClient`] exposes only `is_closed`, so the loop samples it.
const CONTENT_CHECK: Duration = Duration::from_secs(2);
use viz_client::protocol::rpc::ErrorCode;

/// Starts the background Tokio thread owning the server WebSocket session.
/// `first` fires once the first connection attempt has reached the UI queue.
pub fn spawn(
    ui: AppHandle<Desktop>,
    commands: mpsc::UnboundedReceiver<ServerEffect>,
    first: std::sync::mpsc::Sender<()>,
    endpoint: Result<Endpoint, String>,
) {
    std::thread::spawn(move || {
        match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime.block_on(run(&ui, commands, first, endpoint)),
            Err(error) => {
                tracing::error!(%error, "could not start the connection runtime");
                dispatch_global(
                    &ui,
                    ServerMsg::StatusChanged(Status::Error(format!(
                        "Couldn’t start the connection thread: {error}"
                    ))),
                );
                _ = first.send(());
            }
        }
    });
}

pub(super) fn dispatch_global(ui: &AppHandle<Desktop>, msg: ServerMsg) {
    ui.update(move |s, tx| s.dispatch(Msg::Server(msg), tx));
}

fn dispatch_session(ui: &AppHandle<Desktop>, session: SessionId, msg: ServerMsg) {
    ui.update(move |s, tx| {
        s.dispatch(
            Msg::Session {
                session,
                msg: Box::new(msg),
            },
            tx,
        );
    });
}

pub(super) fn toast(ui: &AppHandle<Desktop>, title: &str, detail: String) {
    dispatch_global(
        ui,
        ServerMsg::RequestFailed {
            title: title.to_owned(),
            detail,
        },
    );
}

fn signal(first: &mut Option<std::sync::mpsc::Sender<()>>) {
    if let Some(first) = first.take() {
        _ = first.send(());
    }
}

async fn run(
    ui: &AppHandle<Desktop>,
    mut commands: mpsc::UnboundedReceiver<ServerEffect>,
    first: std::sync::mpsc::Sender<()>,
    endpoint: Result<Endpoint, String>,
) {
    let mut first = Some(first);
    let endpoint = match endpoint {
        Ok(endpoint) => endpoint,
        Err(detail) => {
            dispatch_global(ui, ServerMsg::StatusChanged(Status::Error(detail.clone())));
            signal(&mut first);
            while let Some(command) = commands.recv().await {
                if !offline::handle(ui, command, &mut None, &mut None) {
                    dispatch_global(ui, ServerMsg::StatusChanged(Status::Error(detail.clone())));
                }
            }
            return;
        }
    };
    dispatch_global(ui, ServerMsg::Endpoint(endpoint.to_string()));
    let mut selected = None;
    let mut environment = None;
    let mut next_session = 0_u64;
    let mut backoff = RETRY;
    loop {
        let info = ClientInfo {
            kind: ClientKind::App,
            name: "desktop".into(),
        };
        let lost = match Client::connect(&endpoint, info.clone(), environment.clone()).await {
            Ok(connection) => {
                environment = Some(connection.hello.environment.clone());
                match ContentClient::connect(&endpoint, info, environment.clone()).await {
                    Ok(content) => {
                        next_session = next_session.wrapping_add(1).max(1);
                        let session_id = SessionId(next_session);
                        match session(
                            ui,
                            session_id,
                            connection,
                            content,
                            &mut commands,
                            &mut selected,
                            &mut first,
                        )
                        .await
                        {
                            Ended::Quit => return,
                            Ended::Environment { target, thread } => {
                                backoff = RETRY;
                                selected = thread;
                                environment = Some(target);
                                continue;
                            }
                            Ended::SetupFailed(error) => error,
                            Ended::Lost(error) => {
                                backoff = RETRY;
                                toast(ui, "Lost the connection to the server", error.to_string());
                                error
                            }
                        }
                    }
                    Err(error) => {
                        connection.client.close();
                        error
                    }
                }
            }
            Err(error) => error,
        };
        let automatic = !lost.is_permanent();
        tracing::debug!(%endpoint, automatic, "server connection unavailable");
        dispatch_global(ui, ServerMsg::StatusChanged(Status::from(&lost)));
        signal(&mut first);
        let retry = tokio::time::sleep(backoff);
        backoff = (backoff * 2).min(MAX_RETRY);
        tokio::pin!(retry);
        loop {
            tokio::select! {
                () = &mut retry, if automatic => break,
                command = commands.recv() => match command {
                    Some(command) => if !offline::handle(ui, command, &mut selected, &mut environment) {
                        backoff = RETRY;
                        break;
                    },
                    None => return,
                },
            }
        }
    }
}

/// Why a live connection session ended.
enum Ended {
    Quit,
    SetupFailed(Error),
    Lost(Error),
    Environment {
        target: String,
        thread: Option<ThreadId>,
    },
}

/// One live connection: sync lists, watch the selected thread, and process
/// commands and push notifications until closed or switched.
async fn session(
    ui: &AppHandle<Desktop>,
    id: SessionId,
    connection: Connection,
    content: ContentClient,
    commands: &mut mpsc::UnboundedReceiver<ServerEffect>,
    selected: &mut Option<ThreadId>,
    first: &mut Option<std::sync::mpsc::Sender<()>>,
) -> Ended {
    let Connection {
        client,
        notifications,
        hello,
    } = connection;
    let mut session = Session {
        id,
        ui,
        client,
        content,
        environment: Arc::from(hello.environment.as_str()),
        core: Core::default(),
        watched: None,
        watch_generation: Ticket::default(),
        git_watched: None,
        jobs: JoinSet::new(),
    };
    if let Err(error) = session.start(hello, selected).await {
        session.close();
        return Ended::SetupFailed(error);
    }
    signal(first);
    let ended = session.drive(notifications, commands, selected).await;
    session.close();
    ended
}

pub(super) enum BackgroundReply {
    Msg(ServerMsg),
    OptionalMsg(Option<ServerMsg>),
    Outcome {
        msg: Option<ServerMsg>,
        result: viz_client::Result<()>,
    },
    Configured(Ticket, viz_client::Result<()>),
    Git {
        reply: ServerMsg,
        refresh: bool,
    },
}

/// Active WebSocket session state owned by the connection task.
/// Draft saves waiting to go out: edits collect per draft and leave at most
/// every [`DraftOutbox::INTERVAL`], so typing costs one request per interval.
#[derive(Default)]
struct DraftOutbox {
    pending: HashMap<DraftId, (Ticket, Option<Draft>)>,
    due: Option<tokio::time::Instant>,
}

impl DraftOutbox {
    const INTERVAL: std::time::Duration = std::time::Duration::from_millis(400);

    fn is_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    async fn due(&self) {
        if let Some(due) = self.due {
            tokio::time::sleep_until(due).await;
        }
    }

    fn write(&mut self, id: DraftId, ticket: Ticket, draft: Option<Draft>) {
        self.pending.insert(id, (ticket, draft));
        self.due
            .get_or_insert_with(|| tokio::time::Instant::now() + Self::INTERVAL);
    }

    async fn flush(&mut self, session: &Session<'_>) -> viz_client::Result<()> {
        self.due = None;
        while let Some(id) = self.pending.keys().next().copied() {
            let (ticket, draft) = &self.pending[&id];
            let result = if let Some(draft) = draft {
                session
                    .client
                    .request_revisioned(&SaveDraft {
                        draft: draft.clone(),
                    })
                    .await
            } else {
                session
                    .client
                    .request_revisioned(&DeleteDraft { draft: id })
                    .await
            };
            match result {
                Ok(reply) => session.dispatch(ServerMsg::DraftWritten {
                    id,
                    ticket: *ticket,
                    rev: reply.rev,
                }),
                Err(Error::Closed) => return Err(Error::Closed),
                Err(error) => session.dispatch(ServerMsg::DraftWriteFailed {
                    id,
                    ticket: *ticket,
                    detail: error.to_string(),
                }),
            }
            self.pending.remove(&id);
        }
        Ok(())
    }
}

pub(super) struct Session<'a> {
    pub(super) id: SessionId,
    pub(super) ui: &'a AppHandle<Desktop>,
    pub(super) client: Client,
    pub(super) content: ContentClient,
    pub(super) environment: Arc<str>,
    pub(super) core: Core,
    pub(super) watched: Option<ThreadId>,
    pub(super) watch_generation: Ticket,
    pub(super) git_watched: Option<(ThreadId, Ticket)>,
    pub(super) jobs: JoinSet<BackgroundReply>,
}

impl Session<'_> {
    fn close(&self) {
        self.client.close();
        self.content.close();
    }

    #[expect(clippy::too_many_lines, reason = "single connection event loop")]
    async fn drive(
        &mut self,
        mut notifications: mpsc::Receiver<Notification>,
        commands: &mut mpsc::UnboundedReceiver<ServerEffect>,
        selected: &mut Option<ThreadId>,
    ) -> Ended {
        let mut configs: std::collections::VecDeque<(
            Ticket,
            ThreadId,
            String,
            viz_client::protocol::OptionValue,
        )> = std::collections::VecDeque::new();
        let mut configuring = false;
        let mut drafts = DraftOutbox::default();
        let mut content_check = tokio::time::interval(CONTENT_CHECK);
        content_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            if !configuring && let Some((ticket, thread, option, value)) = configs.pop_front() {
                configuring = true;
                let client = self.client.clone();
                self.jobs.spawn(async move {
                    let result = client
                        .request(&ConfigureThread {
                            thread,
                            option,
                            value,
                        })
                        .await;
                    BackgroundReply::Configured(ticket, result.map(drop))
                });
            }
            let result = tokio::select! {
                () = drafts.due(), if drafts.is_pending() => {
                    drafts.flush(self).await
                }
                notification = notifications.recv() => match notification {
                    Some(notification) => self.on_notification(notification).await,
                    None => Err(Error::Closed),
                },
                _ = content_check.tick() => if self.content.is_closed() {
                    tracing::warn!("content connection closed; reconnecting session");
                    Err(Error::Closed)
                } else {
                    Ok(())
                },
                done = self.jobs.join_next(), if !self.jobs.is_empty() => match done {
                    Some(Ok(
                        BackgroundReply::Msg(msg) | BackgroundReply::OptionalMsg(Some(msg)),
                    )) => {
                        self.dispatch(msg);
                        Ok(())
                    }
                    Some(Ok(BackgroundReply::OptionalMsg(None))) | None => Ok(()),
                    Some(Ok(BackgroundReply::Outcome { msg, result })) => {
                        if let Some(msg) = msg {
                            self.dispatch(msg);
                        }
                        result
                    }
                    Some(Ok(BackgroundReply::Configured(ticket, result))) => {
                        configuring = false;
                        self.dispatch(ServerMsg::Configured(ticket));
                        result
                    }
                    Some(Ok(BackgroundReply::Git { reply, refresh })) => {
                        self.dispatch(reply);
                        if refresh { self.refresh_list().await } else { Ok(()) }
                    }
                    Some(Err(error)) => {
                        tracing::error!(%error, "desktop request task ended unexpectedly");
                        return Ended::Lost(Error::Closed);
                    }
                },
                command = commands.recv() => match command {
                    Some(ServerEffect::Environment { environment, thread }) => {
                        let _ = drafts.flush(self).await;
                        return Ended::Environment { target: environment, thread };
                    }
                    Some(ServerEffect::WriteDraft { session, id, ticket, draft }) => {
                        if session == self.id {
                            drafts.write(id, ticket, draft);
                        }
                        Ok(())
                    }
                    Some(ServerEffect::Git { serial, request: git::Request::Watch(next), .. }) => self.watch_git(next, serial).await,
                    Some(ServerEffect::Git { thread, serial, request }) => {
                        if self.watched == Some(thread) {
                            let client = self.client.clone();
                            let refresh = matches!(&request, git::Request::Init(_));
                            self.jobs.spawn(async move {
                                let reply = git::execute(client, thread, serial, request).await;
                                BackgroundReply::Git { reply, refresh }
                            });
                        } else {
                            self.dispatch(ServerMsg::Git(crate::update::GitMsg::Reply {
                                thread,
                                serial,
                                result: Err("Thread is no longer watched".into()),
                            }));
                        }
                        Ok(())
                    }
                    Some(ServerEffect::Configure { ticket, thread, option, value }) => {
                        configs.push_back((ticket, thread, option, value));
                        Ok(())
                    }
                    Some(command) => self.on_command(command, selected).await,
                    None => {
                        let _ = drafts.flush(self).await;
                        return Ended::Quit;
                    }
                },
            };
            match result {
                Ok(()) => {}
                Err(Error::Closed) => return Ended::Lost(Error::Closed),
                Err(error) => toast(self.ui, "Request failed", error.to_string()),
            }
        }
    }

    pub(super) fn dispatch(&self, msg: ServerMsg) {
        dispatch_session(self.ui, self.id, msg);
    }

    pub(super) fn spawn_msg<F>(&mut self, fut: F)
    where
        F: Future<Output = ServerMsg> + Send + 'static,
    {
        self.jobs
            .spawn(async move { BackgroundReply::Msg(fut.await) });
    }

    pub(super) fn spawn_opt_msg<F>(&mut self, fut: F)
    where
        F: Future<Output = Option<ServerMsg>> + Send + 'static,
    {
        self.jobs
            .spawn(async move { BackgroundReply::OptionalMsg(fut.await) });
    }

    pub(super) fn spawn_outcome<F>(&mut self, fut: F)
    where
        F: Future<Output = (Option<ServerMsg>, viz_client::Result<()>)> + Send + 'static,
    {
        self.jobs.spawn(async move {
            let (msg, result) = fut.await;
            BackgroundReply::Outcome { msg, result }
        });
    }

    pub(super) fn spawn_done<F>(&mut self, fut: F)
    where
        F: Future<Output = viz_client::Result<()>> + Send + 'static,
    {
        self.spawn_outcome(async move { (None, fut.await) });
    }

    async fn start(
        &mut self,
        hello: viz_client::protocol::Hello,
        selected: &mut Option<ThreadId>,
    ) -> viz_client::Result<()> {
        self.core.apply(Event::Connected(hello.clone()));
        let list_harnesses = ListHarnesses {};
        let list_envs = ListEnvironments {};
        let (workspace, harnesses, environments) = tokio::try_join!(
            Self::execute(&self.client, &mut self.core, Event::WatchWorkspace),
            self.client.request(&list_harnesses),
            self.client.request(&list_envs),
        )?;
        let Some(Change::WorkspaceSnapshot(workspace)) = workspace else {
            return Err(Error::Closed);
        };
        let initial_thread = if let Some(thread) = *selected {
            match Self::execute(&self.client, &mut self.core, Event::WatchThread(thread)).await {
                Ok(change) => {
                    self.watched = Some(thread);
                    change
                }
                Err(Error::Rpc {
                    code: ErrorCode::NOT_FOUND,
                    ..
                }) => {
                    *selected = None;
                    None
                }
                Err(error) => return Err(error),
            }
        } else {
            None
        };
        let host = tokio::task::spawn_blocking(viz_config::local_host_fingerprint)
            .await
            .ok()
            .flatten();
        let mut projects = workspace.state.projects;
        projects.sort_unstable_by(|a, b| a.name.cmp(&b.name).then(a.path.cmp(&b.path)));
        dispatch_global(
            self.ui,
            ServerMsg::Connected {
                session: self.id,
                version: hello.version,
                environment: hello.environment,
                local_host: host.as_deref() == Some(hello.host.as_str()),
                rev: workspace.seq,
                environments: environments.environments,
                harnesses: harnesses.harnesses,
                projects,
                drafts: workspace.state.drafts,
                threads: workspace.state.threads,
                tasks: workspace.state.tasks,
                watched: *selected,
            },
        );
        if let Some(change) = initial_thread {
            self.on_change(change);
        }
        Ok(())
    }

    #[expect(
        clippy::too_many_lines,
        reason = "single exhaustive server effect dispatcher"
    )]
    async fn on_command(
        &mut self,
        command: ServerEffect,
        selected: &mut Option<ThreadId>,
    ) -> viz_client::Result<()> {
        match command {
            ServerEffect::Answer(answer) => {
                self.answer(answer);
                Ok(())
            }
            ServerEffect::Select(thread, generation) => {
                self.select(thread, generation).await?;
                *selected = self.watched;
                Ok(())
            }
            ServerEffect::ClearSelection => {
                self.switch(None).await?;
                *selected = None;
                Ok(())
            }
            ServerEffect::Submit {
                session,
                key,
                request,
                attachments,
            } => {
                if session == self.id {
                    self.submit(key, request, attachments);
                }
                Ok(())
            }
            ServerEffect::CancelTask(task) => {
                let client = self.client.clone();
                let environment = self.environment.to_string();
                self.spawn_outcome(async move {
                    if let Err(error) = client.request(&CancelTask { task }).await {
                        return (None, Err(error));
                    }
                    match client.request(&ListTasks::default()).await {
                        Ok(list) => (
                            Some(ServerMsg::TasksSynced {
                                environment,
                                tasks: list.tasks,
                            }),
                            Ok(()),
                        ),
                        Err(error) => (None, Err(error)),
                    }
                });
                Ok(())
            }
            ServerEffect::LoadHarnesses(ticket) => {
                self.refresh_harnesses(ticket);
                Ok(())
            }
            ServerEffect::Access { thread, access } => {
                self.set_access(thread, access);
                Ok(())
            }
            ServerEffect::HarnessOptions {
                ticket,
                harness,
                model,
            } => {
                self.harness_options(ticket, harness, model);
                Ok(())
            }
            ServerEffect::Update {
                op_id,
                thread,
                change,
            } => {
                self.update_thread(op_id, thread, change);
                Ok(())
            }
            ServerEffect::Retitle(thread) => {
                self.retitle_thread(thread);
                Ok(())
            }
            ServerEffect::Delete {
                thread,
                remove_worktree,
            } => {
                let client = self.client.clone();
                self.spawn_done(async move {
                    client
                        .request(&DeleteThread {
                            thread,
                            remove_worktree,
                        })
                        .await
                        .map(drop)
                });
                Ok(())
            }
            ServerEffect::LoadCheckouts { project, ticket } => {
                self.load_checkouts(project, ticket);
                Ok(())
            }
            ServerEffect::Move { thread, worktree } => {
                let client = self.client.clone();
                self.spawn_done(async move {
                    client
                        .request(&MoveThread { thread, worktree })
                        .await
                        .map(drop)
                });
                Ok(())
            }
            ServerEffect::Abort(id) => {
                let client = self.client.clone();
                self.spawn_done(async move {
                    client
                        .request(&StopThread {
                            thread: id,
                            run: None,
                        })
                        .await
                        .map(drop)
                });
                Ok(())
            }
            ServerEffect::Resume(thread) => {
                let client = self.client.clone();
                self.spawn_done(async move {
                    client
                        .request(&viz_client::protocol::ResumeThread { thread })
                        .await
                        .map(drop)
                });
                Ok(())
            }
            ServerEffect::Project { op_id, change } => {
                self.project(op_id, change);
                Ok(())
            }
            ServerEffect::SearchFiles {
                root,
                request,
                query,
            } => {
                self.search_files(root, request, query);
                Ok(())
            }
            ServerEffect::ProjectPalette(request, command) => {
                self.project_palette(request, command);
                Ok(())
            }
            ServerEffect::SteerQueued { thread, run } => {
                self.steer_queued(thread, run);
                Ok(())
            }
            ServerEffect::UpdateQueued {
                thread,
                run,
                prompt,
                recovery,
            } => {
                self.update_queued(thread, run, prompt, recovery);
                Ok(())
            }
            ServerEffect::RemoveQueued { thread, run } => {
                self.remove_queued(thread, run);
                Ok(())
            }
            ServerEffect::SearchThreads { request, query } => {
                self.search_threads(request, query);
                Ok(())
            }
            ServerEffect::LoadHistory {
                generation,
                ticket,
                thread,
                anchor,
            } => {
                self.load_history(generation, ticket, thread, anchor);
                Ok(())
            }
            ServerEffect::Notify {
                thread,
                title,
                body,
            } => {
                platform::spawn_notify(thread, &title, body);
                Ok(())
            }
            ServerEffect::Attach {
                scope,
                target,
                source,
            } => {
                platform::spawn_attach(self.ui, scope, target, source);
                Ok(())
            }
            ServerEffect::Fork {
                ticket,
                params,
                load_prompt,
            } => {
                self.fork_thread(ticket, params, load_prompt);
                Ok(())
            }
            ServerEffect::ReadEntry {
                ticket,
                thread,
                key,
                entry,
            } => {
                self.read_entry(ticket, thread, key, entry);
                Ok(())
            }
            ServerEffect::ReadFile {
                request,
                root,
                path,
                window,
            } => {
                self.read_file_preview(request, root, path, window);
                Ok(())
            }
            ServerEffect::OpenLocalFile { directory, path } => {
                self.open_local_file(directory, path);
                Ok(())
            }
            ServerEffect::DownloadFile { root, path } => {
                self.download_file(root, path);
                Ok(())
            }
            ServerEffect::ReadAttachment {
                thread,
                id,
                preview_request,
            } => {
                self.read_thread_attachment(thread, id, preview_request);
                Ok(())
            }
            ServerEffect::Reconnect
            | ServerEffect::Git { .. }
            | ServerEffect::Configure { .. }
            | ServerEffect::Environment { .. }
            | ServerEffect::WriteDraft { .. } => Ok(()),
        }
    }

    async fn select(&mut self, thread: ThreadId, generation: Ticket) -> viz_client::Result<()> {
        let previous = self.watched;
        match Self::execute(&self.client, &mut self.core, Event::WatchThread(thread)).await {
            Ok(Some(change)) => {
                self.watched = Some(thread);
                self.watch_generation = generation;
                self.on_change(change);
            }
            Ok(None) => return Err(Error::Closed),
            Err(error) => {
                self.dispatch(ServerMsg::SelectFailed {
                    generation,
                    failed: thread,
                    previous,
                    error: error.to_string(),
                });
                if matches!(error, Error::Closed) {
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    pub(super) async fn execute(
        client: &Client,
        core: &mut Core,
        event: Event,
    ) -> viz_client::Result<Option<Change>> {
        let transition = core.apply(event);
        let Some(command) = transition.command else {
            return Ok(transition.change);
        };
        let failed = match &command {
            viz_client::core::Command::WatchThread(request) => {
                Some(Event::WatchThreadFailed(request.stream))
            }
            viz_client::core::Command::WatchGit(request) => {
                Some(Event::WatchGitFailed(request.stream))
            }
            _ => None,
        };
        match driver::execute(client, command).await {
            Ok(Some(reply)) => {
                let next = core.apply(reply);
                if let Some(followup) = next.command
                    && let Err(error) = driver::execute(client, followup).await
                {
                    if matches!(error, Error::Closed) {
                        return Err(error);
                    }
                    tracing::debug!(%error, "releasing replaced watch subscription");
                }
                Ok(next.change)
            }
            Ok(None) => Ok(None),
            Err(error) => {
                if let Some(failure) = failed {
                    core.apply(failure);
                }
                Err(error)
            }
        }
    }

    async fn on_notification(&mut self, notification: Notification) -> viz_client::Result<()> {
        match Self::execute(
            &self.client,
            &mut self.core,
            Event::Notification(notification),
        )
        .await
        {
            Ok(Some(change)) => self.on_change(change),
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(%error, "stream resync failed");
                return Err(Error::Closed);
            }
        }
        Ok(())
    }

    pub(super) fn on_change(&self, change: Change) {
        let generation = self.watch_generation;
        match change {
            Change::WorkspaceSnapshot(snapshot) => self.dispatch(ServerMsg::WorkspaceSynced {
                environment: self.environment.to_string(),
                rev: snapshot.seq,
                projects: snapshot.state.projects,
                drafts: snapshot.state.drafts,
                threads: snapshot.state.threads,
                tasks: snapshot.state.tasks,
            }),
            Change::Workspace { seq, changes } => self.dispatch(ServerMsg::WorkspaceDelta {
                environment: self.environment.to_string(),
                rev: seq,
                changes,
            }),
            Change::Harnesses => self.dispatch(ServerMsg::HarnessesChanged),
            Change::ThreadSnapshot { thread, state } => {
                self.dispatch(ServerMsg::ThreadView {
                    generation,
                    thread,
                    entries: state.page.entries,
                    reset: true,
                    before: state.page.before,
                });
                self.dispatch(ServerMsg::ThreadState {
                    generation,
                    thread,
                    state: Box::new(state.state),
                });
            }
            Change::Thread { thread, change } => match change {
                ThreadChange::State(state) => self.dispatch(ServerMsg::ThreadState {
                    generation,
                    thread,
                    state,
                }),
                ThreadChange::Live(delta) => self.dispatch(ServerMsg::ThreadLive {
                    generation,
                    thread,
                    delta: Box::new(delta),
                }),
                ThreadChange::Append(entries) => self.dispatch(ServerMsg::ThreadView {
                    generation,
                    thread,
                    entries,
                    reset: false,
                    before: None,
                }),
            },
            Change::Git { thread, status } => {
                if let Some((watched, generation)) = self.git_watched
                    && watched == thread
                {
                    self.dispatch(ServerMsg::Git(crate::update::GitMsg::Status(
                        generation, thread, status,
                    )));
                }
            }
            Change::Query { .. } => {}
        }
    }

    async fn switch(&mut self, thread: Option<ThreadId>) -> viz_client::Result<()> {
        if let Some(thread) = thread {
            return self.select(thread, Ticket::default()).await;
        }
        self.watched = None;
        if let Err(error) = Self::execute(&self.client, &mut self.core, Event::UnwatchThread).await
        {
            if matches!(error, Error::Closed) {
                return Err(error);
            }
            toast(self.ui, "Couldn’t release thread watch", error.to_string());
        }
        Ok(())
    }
}
