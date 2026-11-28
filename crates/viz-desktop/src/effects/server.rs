//! Background server connection runtime: connects (retrying while offline),
//! watches the selected thread, and feeds typed [`crate::update::ServerMsg`]
//! events back into the UI.

use std::{collections::HashMap, sync::Arc, time::Duration};

use rune::AppHandle;
use tokio::{sync::mpsc, task::JoinSet};
use viz_client::{
    Client, Connection, ContentClient, Endpoint, Error,
    protocol::{
        CancelTask, ClientInfo, ClientKind, ConfigureThread, DeleteDraft, DeleteThread, Draft,
        DraftId, ListDrafts, ListEnvironments, ListTasks, MoveThread, Notification, SaveDraft,
        ThreadId,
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
                let target_env = Some(connection.hello.environment.clone());
                match ContentClient::connect(&endpoint, info, target_env).await {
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
        dispatch_global(
            ui,
            ServerMsg::StatusChanged(Status::Error(lost.to_string())),
        );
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
        workspace_rev: 0,
        watched: None,
        watch_generation: Ticket::default(),
        retiring_watch: None,
        awaiting_baseline: false,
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
        let mut written = Vec::new();
        for (&id, (ticket, draft)) in &self.pending {
            let result = if let Some(draft) = draft {
                session
                    .client
                    .request(&SaveDraft {
                        draft: draft.clone(),
                    })
                    .await
            } else {
                session.client.request(&DeleteDraft { draft: id }).await
            };
            match result {
                Ok(_) => written.push((id, *ticket)),
                Err(Error::Closed) => return Err(Error::Closed),
                Err(error) => tracing::warn!(%id, %error, "draft write failed"),
            }
        }
        if !self.pending.is_empty() {
            self.due = Some(tokio::time::Instant::now() + Self::INTERVAL);
        }
        if !written.is_empty() {
            let rev = session.client.request(&ListDrafts {}).await?.rev;
            for &(id, _) in &written {
                self.pending.remove(&id);
            }
            session.dispatch(ServerMsg::DraftsWritten { written, rev });
        }
        if self.pending.is_empty() {
            self.due = None;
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
    pub(super) workspace_rev: u64,
    pub(super) watched: Option<ThreadId>,
    pub(super) watch_generation: Ticket,
    retiring_watch: Option<(ThreadId, Ticket)>,
    awaiting_baseline: bool,
    pub(super) git_watched: Option<ThreadId>,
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
        loop {
            if !configuring && let Some((ticket, thread, option, value)) = configs.pop_front() {
                configuring = true;
                let client = self.client.clone();
                self.jobs.spawn(async move {
                    let result = client
                        .configure_thread(&ConfigureThread {
                            thread,
                            option,
                            value,
                        })
                        .await;
                    BackgroundReply::Configured(ticket, result)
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
                command = commands.recv(), if !self.awaiting_baseline => match command {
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
                    Some(ServerEffect::Git { request: git::Request::Watch(next), .. }) => self.watch_git(next).await,
                    Some(ServerEffect::Git { thread, serial, request }) => {
                        if self.watched == Some(thread) {
                            let client = self.client.clone();
                            let refresh = matches!(&request, git::Request::Init(_));
                            self.jobs.spawn(async move {
                                let reply = git::execute(client, thread, serial, request).await;
                                BackgroundReply::Git { reply, refresh }
                            });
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
        let list_tasks = ListTasks::default();
        let list_envs = ListEnvironments {};
        let (thread_list, project_list, draft_list, task_list, harnesses, environments) = tokio::try_join!(
            self.client.list_threads_snapshot(),
            self.client.list_projects_snapshot(),
            self.client.request(&ListDrafts {}),
            self.client.request(&list_tasks),
            self.client.list_harnesses(),
            self.client.request(&list_envs),
        )?;
        let rev = thread_list
            .rev
            .min(project_list.rev)
            .min(draft_list.rev)
            .min(task_list.rev);
        self.workspace_rev = rev;
        let mut projects = project_list.projects;
        projects.sort_unstable_by(|a, b| a.name.cmp(&b.name).then(a.path.cmp(&b.path)));
        if let Some(thread) = *selected {
            match self.switch(Some(thread)).await {
                Err(Error::Rpc {
                    code: ErrorCode::NOT_FOUND,
                    ..
                }) => *selected = None,
                result => result?,
            }
        }
        let host = tokio::task::spawn_blocking(viz_config::local_host_fingerprint)
            .await
            .ok()
            .flatten();
        dispatch_global(
            self.ui,
            ServerMsg::Connected {
                session: self.id,
                version: hello.version,
                environment: hello.environment,
                local_host: host.as_ref() == Some(&hello.host.0),
                rev,
                environments: environments.environments,
                harnesses,
                projects,
                drafts: draft_list.drafts,
                threads: thread_list.threads,
                tasks: task_list.tasks,
                watched: *selected,
            },
        );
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
                        .delete_thread(&DeleteThread {
                            thread,
                            remove_worktree,
                        })
                        .await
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
                self.spawn_done(async move { client.stop_thread(id).await });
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
            ServerEffect::SendInput(input) => {
                let client = self.client.clone();
                self.spawn_done(async move { client.send(&input).await.map(drop) });
                Ok(())
            }
            ServerEffect::Fork {
                params,
                load_prompt,
            } => {
                self.fork_thread(params, load_prompt);
                Ok(())
            }
            ServerEffect::ReadEntry { thread, key, entry } => {
                self.read_entry(thread, key, entry);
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
        if self.watched == Some(thread) {
            self.client.unwatch(thread).await?;
            self.watched = None;
        }
        if let Err(error) = self.client.watch(thread).await {
            let previous = self.watched;
            let closed = matches!(error, Error::Closed);
            self.dispatch(ServerMsg::SelectFailed {
                generation,
                failed: thread,
                previous,
                error: error.to_string(),
            });
            if closed {
                return Err(error);
            }
            return Ok(());
        }
        if let Some(old) = self.retiring_watch.take() {
            self.client.unwatch(old.0).await?;
        }
        self.retiring_watch = self.watched.map(|old| (old, self.watch_generation));
        self.watched = Some(thread);
        self.watch_generation = generation;
        self.awaiting_baseline = true;
        Ok(())
    }

    fn generation_for(&self, thread: ThreadId) -> Option<Ticket> {
        if self.watched == Some(thread) && !self.awaiting_baseline {
            return Some(self.watch_generation);
        }
        self.retiring_watch
            .filter(|(old, _)| *old == thread)
            .map(|(_, generation)| generation)
    }

    async fn on_notification(&mut self, notification: Notification) -> viz_client::Result<()> {
        match notification {
            Notification::WorkspaceDelta {
                base_rev,
                rev,
                changes,
            } => {
                if rev <= self.workspace_rev {
                    return Ok(());
                }
                let needs_resync = base_rev > self.workspace_rev
                    || changes.iter().any(|change| {
                        matches!(change, viz_client::protocol::WorkspaceChange::Resync)
                    });
                if needs_resync {
                    self.refresh_list().await
                } else {
                    self.workspace_rev = rev;
                    self.dispatch(ServerMsg::WorkspaceDelta {
                        environment: self.environment.to_string(),
                        rev,
                        changes,
                    });
                    Ok(())
                }
            }
            Notification::HarnessesChanged(_) => {
                self.dispatch(ServerMsg::HarnessesChanged);
                Ok(())
            }
            Notification::ThreadState { thread, state } => {
                if let Some(generation) = self.generation_for(thread) {
                    self.dispatch(ServerMsg::ThreadState {
                        generation,
                        thread,
                        state,
                    });
                }
                Ok(())
            }
            Notification::ThreadLive { thread, delta } => {
                if let Some(generation) = self.generation_for(thread) {
                    self.dispatch(ServerMsg::ThreadLive {
                        generation,
                        thread,
                        delta: Box::new(delta),
                    });
                }
                Ok(())
            }
            Notification::ThreadView {
                thread,
                entries,
                reset,
                before,
            } => {
                if reset && self.watched == Some(thread) {
                    self.awaiting_baseline = false;
                }
                if let Some(generation) = self.generation_for(thread) {
                    self.dispatch(ServerMsg::ThreadView {
                        generation,
                        thread,
                        entries,
                        reset,
                        before,
                    });
                    if reset
                        && self.watched == Some(thread)
                        && let Some((old, _)) = self.retiring_watch.take()
                    {
                        self.client.unwatch(old).await?;
                    }
                }
                Ok(())
            }
            Notification::GitChanged { thread, status } => {
                if self.git_watched == Some(thread) {
                    self.dispatch(ServerMsg::Git(crate::update::GitMsg::Status(
                        thread, status,
                    )));
                }
                Ok(())
            }
        }
    }

    async fn switch(&mut self, thread: Option<ThreadId>) -> viz_client::Result<()> {
        if let Some((old, _)) = self.retiring_watch.take() {
            self.client.unwatch(old).await?;
        }
        if thread == self.watched {
            return Ok(());
        }
        if let Some(id) = thread {
            self.client.watch(id).await?;
        }
        let previous = self.watched;
        self.watched = thread;
        if let Some(previous) = previous
            && let Err(error) = self.client.unwatch(previous).await
        {
            if matches!(error, Error::Closed) {
                return Err(error);
            }
            toast(self.ui, "Couldn’t release thread watch", error.to_string());
        }
        Ok(())
    }
}
