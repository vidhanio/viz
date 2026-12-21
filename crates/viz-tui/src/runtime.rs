use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::{Path, PathBuf},
};

use anyhow::Result;
use crossterm::event::{Event, EventStream};
use futures_util::{Stream, StreamExt as _};
use ratatui::{
    Terminal,
    backend::{Backend, CrosstermBackend},
};
use tokio::task::JoinSet;
use viz_app::{
    AppConfig, Drafts, EnvId, EnvState, FleetState, ThreadKey,
    protocol::{SendOutcome, ThreadId, methods},
    theme::Appearance,
};
use viz_client::{ClientOptions, FleetClient};
use viz_config::StateRoot;

use crate::{
    App, Effect, LaunchOrigin, Msg,
    images::{AttachmentAsset, AttachmentKey, Images},
    terminal::TerminalGuard,
};

type Editor = Box<dyn FnMut(&str) -> io::Result<io::Result<String>> + Send>;

enum EditorHost {
    Terminal(TerminalGuard),
    Hook(Editor),
}

impl EditorHost {
    fn edit(&mut self, text: &str) -> io::Result<io::Result<String>> {
        match self {
            Self::Terminal(guard) => guard.edit(text),
            Self::Hook(editor) => editor(text),
        }
    }
}

struct Loaded {
    settings: AppConfig,
    root: StateRoot,
    drafts: Drafts,
    fleet: FleetClient,
}

impl Loaded {
    fn load(config: Option<&Path>) -> Result<Self> {
        let settings = AppConfig::load(config)?;
        let root = StateRoot::load(config)?;
        let drafts = Drafts::load(&root)?;
        let fleet = FleetClient::connect_config(config, ClientOptions::default())?;
        Ok(Self {
            settings,
            root,
            drafts,
            fleet,
        })
    }
}

enum Done {
    Updated,
    Notice(String),
    Opened {
        key: ThreadKey,
        result: Result<(), String>,
    },
    Sent {
        key: ThreadKey,
        revision: u64,
        outcome: Result<SendOutcome, String>,
    },
    Launched {
        env: EnvId,
        origin: LaunchOrigin,
        key: Result<ThreadKey, String>,
        revision: Option<u64>,
    },
    Answered {
        key: ThreadKey,
        request_id: String,
        outcome: Result<(), String>,
    },
    AttachmentLoaded {
        key: ThreadKey,
        digest: String,
        result: Result<AttachmentAsset, String>,
    },
}

struct Runtime<B: Backend<Error = io::Error>> {
    fleet: FleetClient,
    drafts: Drafts,
    root: StateRoot,
    app: App,
    editor: EditorHost,
    terminal: Terminal<B>,
    jobs: JoinSet<Done>,
    images: Images,
    // An initial prompt retry must address the very same thread on the daemon.
    launch_ids: BTreeMap<EnvId, ThreadId>,
    // Tabs whose thread views should remain open.
    desired: BTreeSet<ThreadKey>,
    // Only the initial startup handoff may wait for a connection.
    handoff: bool,
}

impl<B: Backend<Error = io::Error>> Drop for Runtime<B> {
    fn drop(&mut self) {
        self.fleet.shutdown();
    }
}

/// Run the interactive fleet shell.
///
/// # Errors
/// Returns configuration, terminal, or startup connection failures.
pub async fn run(
    config: Option<PathBuf>,
    initial_env: EnvId,
    thread: Option<ThreadId>,
    prompt: Option<String>,
) -> Result<()> {
    let loaded = Loaded::load(config.as_deref())?;
    let appearance = detect_appearance();
    let guard = TerminalGuard::enter()?;
    let terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let images = Images::detect();
    start(
        loaded,
        initial_env,
        thread,
        prompt,
        appearance,
        terminal,
        EventStream::new(),
        EditorHost::Terminal(guard),
        images,
    )
    .await
}

/// Run the runtime over injected terminal backend, event stream, and editor
/// hooks; the integration test seam.
///
/// # Errors
/// Returns configuration, terminal, or startup connection failures.
#[doc(hidden)]
#[expect(
    clippy::too_many_arguments,
    reason = "the outermost terminal seam injects backend, events, and editor hook"
)]
pub async fn run_with<B, S, E>(
    config: Option<PathBuf>,
    initial_env: EnvId,
    thread: Option<ThreadId>,
    prompt: Option<String>,
    backend: B,
    events: S,
    editor: E,
) -> Result<()>
where
    B: Backend<Error = io::Error> + Send + 'static,
    S: Stream<Item = io::Result<Event>> + Send + 'static,
    E: FnMut(&str) -> io::Result<io::Result<String>> + Send + 'static,
{
    let loaded = Loaded::load(config.as_deref())?;
    let terminal = Terminal::new(backend)?;
    start(
        loaded,
        initial_env,
        thread,
        prompt,
        Appearance::Dark,
        terminal,
        events,
        EditorHost::Hook(Box::new(editor)),
        Images::headless(),
    )
    .await
}

#[expect(
    clippy::too_many_arguments,
    reason = "startup wires loaded state, terminal seam, and editor hook together"
)]
async fn start<B, S>(
    loaded: Loaded,
    initial_env: EnvId,
    thread: Option<ThreadId>,
    prompt: Option<String>,
    appearance: Appearance,
    terminal: Terminal<B>,
    events: S,
    editor: EditorHost,
    images: Images,
) -> Result<()>
where
    B: Backend<Error = io::Error> + Send + 'static,
    S: Stream<Item = io::Result<Event>> + Send + 'static,
{
    let scheme = loaded
        .settings
        .theme
        .scheme(appearance)
        .map_err(anyhow::Error::msg)?;
    let app = App::new(initial_env.clone(), &scheme);
    let mut runtime = Runtime {
        fleet: loaded.fleet,
        drafts: loaded.drafts,
        root: loaded.root,
        app,
        editor,
        terminal,
        jobs: JoinSet::new(),
        images,
        launch_ids: BTreeMap::new(),
        desired: BTreeSet::new(),
        handoff: false,
    };
    runtime.startup(initial_env, thread, prompt)?;
    runtime.listen(events).await
}

fn merge_prompt(existing: &str, prompt: &str) -> Option<String> {
    if existing.is_empty() {
        Some(prompt.to_owned())
    } else if existing == prompt
        || existing
            .strip_prefix(prompt)
            .is_some_and(|rest| rest.starts_with('\n'))
    {
        None
    } else {
        Some(format!("{prompt}\n{existing}"))
    }
}

fn is_connected(fleet: &FleetClient, env: &EnvId) -> bool {
    fleet.state().env(env).is_some_and(EnvState::is_connected)
}

fn launch_target(app: &App, state: &FleetState) -> Result<(String, Option<String>)> {
    let selected = app.active().and_then(|key| state.summary(key));
    let cwd = match selected {
        Some(summary) => summary.cwd.clone(),
        None => std::env::current_dir()?.to_string_lossy().into_owned(),
    };
    let harness = selected.and_then(|summary| summary.harness.clone());
    Ok((cwd, harness))
}

impl<B: Backend<Error = io::Error> + Send + 'static> Runtime<B> {
    fn startup(
        &mut self,
        env: EnvId,
        thread: Option<ThreadId>,
        prompt: Option<String>,
    ) -> Result<()> {
        let prompt = prompt.filter(|text| !text.trim().is_empty());
        if let Some(id) = thread {
            let key = ThreadKey::new(env, id);
            let existing = self.drafts.text(&key).to_owned();
            if let Some(prompt) = prompt
                && let Some(merged) = merge_prompt(&existing, &prompt)
            {
                let _revision = self.drafts.set_text(&key, merged);
                self.persist();
                if !existing.is_empty() {
                    self.app.notice = "CLI prompt merged with existing draft".into();
                }
            }
            self.handoff = true;
            let _quit = self.dispatch(Msg::Open(key))?;
            self.handoff = false;
            return Ok(());
        }
        let existing = self.drafts.new_text(&env).to_owned();
        let Some(prompt) = prompt else {
            let _quit = self.dispatch(Msg::Restore(existing))?;
            return Ok(());
        };
        let fresh = !self.drafts.is_new_dirty(&env);
        let merged = if fresh {
            let _revision = self.drafts.set_new_text(&env, prompt.clone());
            self.persist();
            prompt
        } else if let Some(merged) = merge_prompt(&existing, &prompt) {
            let _revision = self.drafts.set_new_text(&env, merged.clone());
            self.persist();
            self.app.notice = "CLI prompt merged with existing draft".into();
            merged
        } else {
            existing
        };
        let _quit = self.dispatch(Msg::Restore(merged))?;
        if fresh {
            let _quit = self.dispatch(Msg::StartupLaunch)?;
        }
        Ok(())
    }

    async fn listen<S>(&mut self, events: S) -> Result<()>
    where
        S: Stream<Item = io::Result<Event>> + Send + 'static,
    {
        let mut events = Box::pin(events);
        let mut changes = self.fleet.subscribe();
        let mut notices = self.fleet.subscribe_notices();
        let mut notices_open = true;
        loop {
            let state = changes.borrow_and_update().clone();
            let _effects = self.app.reduce(Msg::Refresh, &state);
            let mut geometry = crate::Geometry::default();
            let app = &self.app;
            let drafts = &self.drafts;
            let images = &self.images;
            self.terminal
                .draw(|frame| geometry = app.view_with(frame, &state, drafts, images, &[]))?;
            let _effects = self.app.reduce(Msg::Rendered(geometry), &state);
            let msg = tokio::select! {
                event = events.next() => match event {
                    Some(event) => Msg::Input(event?),
                    None => break,
                },
                change = changes.changed() => {
                    change?;
                    continue;
                }
                notice = notices.recv(), if notices_open => match notice {
                    Ok(notice) => Msg::Notice(notice.notice.message),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => Msg::Refresh,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        notices_open = false;
                        Msg::Refresh
                    }
                },
                Some(result) = self.jobs.join_next() => match result {
                    Ok(done) => {
                        self.completed(done)?;
                        continue;
                    }
                    Err(error) => Msg::Notice(error.to_string()),
                },
            };
            if self.dispatch(msg)? {
                break;
            }
        }
        Ok(())
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one completion dispatcher translates every typed job result"
    )]
    fn completed(&mut self, done: Done) -> Result<()> {
        match done {
            Done::Updated => {}
            Done::Notice(text) => self.app.notice = text,
            Done::Opened { key, result } => match result {
                Ok(()) => {
                    if !self.desired.contains(&key) {
                        self.close(key);
                    }
                }
                Err(error) => {
                    if self.desired.contains(&key) {
                        self.app.notice = format!("open thread: {error}");
                    }
                }
            },
            Done::Sent {
                key,
                revision,
                outcome,
            } => {
                if outcome.is_ok() && self.drafts.ack_submission(&key, revision) {
                    if self.app.active() == Some(&key) {
                        self.restore();
                    }
                    self.persist();
                }
                self.dispatch(Msg::Sent {
                    key,
                    revision,
                    outcome,
                })?;
            }
            Done::Launched {
                env,
                origin,
                key,
                revision,
            } => {
                let result = match key {
                    Ok(thread_key) => {
                        if let Some(revision) = revision
                            && self.drafts.ack_new_submission(&env, revision)
                        {
                            self.persist();
                        }
                        if revision.is_some() {
                            self.launch_ids.remove(&env);
                        }
                        Ok(thread_key)
                    }
                    Err(error) => Err(error),
                };
                self.dispatch(Msg::Launched {
                    env,
                    origin,
                    result,
                })?;
            }
            Done::Answered {
                key,
                request_id,
                outcome,
            } => {
                self.dispatch(Msg::Answered {
                    key,
                    request_id,
                    outcome,
                })?;
            }
            Done::AttachmentLoaded {
                key,
                digest,
                result,
            } => {
                let ok = if let Ok(asset) = result {
                    self.images
                        .insert_attachment(AttachmentKey::new(&key, digest.clone()), asset);
                    true
                } else {
                    false
                };
                self.dispatch(Msg::AttachmentLoaded { key, digest, ok })?;
            }
        }
        Ok(())
    }

    fn persist(&mut self) {
        if let Err(error) = self.drafts.save(&self.root) {
            self.app.notice = error.to_string();
        }
    }

    fn restore(&mut self) {
        let text = self.app.active().map_or_else(
            || self.drafts.new_text(&self.app.env),
            |key| self.drafts.text(key),
        );
        let _effects = self
            .app
            .reduce(Msg::Restore(text.to_owned()), &self.fleet.state());
    }

    fn dispatch(&mut self, msg: Msg) -> Result<bool> {
        for effect in self.app.reduce(msg, &self.fleet.state()) {
            match effect {
                Effect::Quit => return Ok(true),
                Effect::Save(text) => self.save(text),
                Effect::Restore => self.restore(),
                Effect::Editor(text) => {
                    let edited = self.editor.edit(&text)?;
                    self.terminal.clear()?;
                    let _quit = self.dispatch(match edited {
                        Ok(text) => Msg::Edited(text),
                        Err(error) => Msg::Notice(format!("editor: {error}")),
                    })?;
                }
                Effect::Send(key) => self.send(key)?,
                Effect::Open(key) => self.open(key),
                Effect::Close(key) => self.close(key),
                Effect::CreateEmptyThread(env) => self.launch_empty(env)?,
                Effect::LaunchDraft { env, origin } => self.launch_draft(env, origin)?,
                Effect::Answer(key, request_id, answer) => {
                    self.answer(key, request_id, answer);
                }
                Effect::FetchAttachment { key, digest, name } => {
                    self.fetch_attachment(key, digest, name);
                }
                Effect::Stop(key) => self.stop(key),
                Effect::Older(key) => self.older(key),
            }
        }
        Ok(false)
    }

    fn save(&mut self, text: String) {
        if let Some(key) = self.app.active().cloned() {
            if self.drafts.text(&key) == text {
                return;
            }
            let _revision = self.drafts.set_text(&key, text);
        } else {
            let env = self.app.env.clone();
            if self.drafts.new_text(&env) == text {
                return;
            }
            self.launch_ids.remove(&env);
            let _revision = self.drafts.set_new_text(&env, text);
        }
        self.persist();
    }

    fn send(&mut self, key: ThreadKey) -> Result<()> {
        if !is_connected(&self.fleet, &key.env) {
            let _quit = self.dispatch(Msg::Sent {
                key: key.clone(),
                revision: 0,
                outcome: Err(format!("@{} is disconnected", key.env)),
            })?;
            return Ok(());
        }
        let Some(submission) = self.drafts.begin_submission(&key) else {
            let _quit = self.dispatch(Msg::Sent {
                key,
                revision: 0,
                outcome: Err("empty draft".into()),
            })?;
            return Ok(());
        };
        let revision = submission.revision;
        let prompt = submission.into_prompt_submission(key.id.clone());
        let fleet = self.fleet.clone();
        let env = key.env.clone();
        self.jobs.spawn(async move {
            let outcome = fleet
                .send(&env, prompt)
                .await
                .map_err(|error| error.to_string());
            Done::Sent {
                key,
                revision,
                outcome,
            }
        });
        Ok(())
    }

    fn open(&mut self, key: ThreadKey) {
        self.desired.insert(key.clone());
        let fleet = self.fleet.clone();
        let wait = self.handoff && !is_connected(&self.fleet, &key.env);
        self.jobs.spawn(async move {
            if wait && let Err(error) = fleet.wait_connected(&key.env).await {
                return Done::Opened {
                    key,
                    result: Err(error.to_string()),
                };
            }
            let result = fleet
                .open_thread(&key)
                .await
                .map_err(|error| error.to_string());
            Done::Opened { key, result }
        });
    }

    fn close(&mut self, key: ThreadKey) {
        self.desired.remove(&key);
        let fleet = self.fleet.clone();
        self.jobs.spawn(async move {
            let _result = fleet.close_thread(&key).await;
            Done::Updated
        });
    }

    fn launch_empty(&mut self, env: EnvId) -> Result<()> {
        let state = self.fleet.state();
        let (cwd, harness) = launch_target(&self.app, &state)?;
        let fleet = self.fleet.clone();
        self.jobs.spawn(async move {
            let request = methods::ThreadLaunch {
                cwd,
                parent: None,
                thread_id: None,
                turn_id: None,
                title: None,
                worktree_branch: None,
                harness,
                settings: viz_app::protocol::ThreadSettings::default(),
                prompt: None,
                attachments: Vec::new(),
            };
            let key = fleet
                .call(&env, request)
                .await
                .map(|detail| ThreadKey::new(env.clone(), detail.summary.id))
                .map_err(|error| error.to_string());
            Done::Launched {
                env,
                origin: LaunchOrigin::NewThread,
                key,
                revision: None,
            }
        });
        Ok(())
    }

    fn launch_draft(&mut self, env: EnvId, origin: LaunchOrigin) -> Result<()> {
        let Some(submission) = self.drafts.begin_new_submission(&env) else {
            let _quit = self.dispatch(Msg::Launched {
                env,
                origin,
                result: Err("empty draft".into()),
            })?;
            return Ok(());
        };
        let revision = submission.revision;
        let thread_id = Some(self.launch_ids.entry(env.clone()).or_default().clone());
        let turn_id = submission.turn_id;
        let prompt = submission.text;
        let attachments = submission.attachments;
        let state = self.fleet.state();
        let (cwd, harness) = launch_target(&self.app, &state)?;
        let fleet = self.fleet.clone();
        let wait = origin == LaunchOrigin::Startup;
        self.jobs.spawn(async move {
            if wait && let Err(error) = fleet.wait_connected(&env).await {
                return Done::Launched {
                    env,
                    origin,
                    key: Err(error.to_string()),
                    revision: Some(revision),
                };
            }
            let request = methods::ThreadLaunch {
                cwd,
                parent: None,
                thread_id,
                turn_id: Some(turn_id),
                title: None,
                worktree_branch: None,
                harness,
                settings: viz_app::protocol::ThreadSettings::default(),
                prompt: Some(prompt),
                attachments,
            };
            let key = fleet
                .call(&env, request)
                .await
                .map(|detail| ThreadKey::new(env.clone(), detail.summary.id))
                .map_err(|error| error.to_string());
            Done::Launched {
                env,
                origin,
                key,
                revision: Some(revision),
            }
        });
        Ok(())
    }

    fn answer(
        &mut self,
        key: ThreadKey,
        request_id: viz_app::protocol::RequestId,
        answer: viz_app::protocol::QuestionAnswer,
    ) {
        let fleet = self.fleet.clone();
        let request_id_string = request_id.to_string();
        self.jobs.spawn(async move {
            let outcome = fleet
                .call(
                    &key.env,
                    methods::QuestionAnswer {
                        thread_id: key.id.clone(),
                        request_id,
                        answer,
                    },
                )
                .await
                .map_err(|error| error.to_string());
            Done::Answered {
                key,
                request_id: request_id_string,
                outcome,
            }
        });
    }

    fn fetch_attachment(&mut self, key: ThreadKey, digest: String, name: String) {
        let fleet = self.fleet.clone();
        let env = key.env.clone();
        let thread_id = key.id.clone();
        let job_digest = digest.clone();
        let picker = self.images.picker_clone();
        self.jobs.spawn(async move {
            let result = match fleet
                .call(
                    &env,
                    methods::AttachmentGet {
                        thread_id,
                        digest: job_digest,
                    },
                )
                .await
            {
                Ok(data) => {
                    let payload = data.data_base64;
                    tokio::task::spawn_blocking(move || {
                        crate::images::decode_attachment_data(&payload, picker.as_ref())
                    })
                    .await
                    .unwrap_or_else(|error| Err(format!("decode image task: {error}")))
                }
                Err(error) => Err(format!("fetch image {name}: {error}")),
            };
            Done::AttachmentLoaded {
                key,
                digest,
                result,
            }
        });
    }

    fn stop(&mut self, key: ThreadKey) {
        let fleet = self.fleet.clone();
        self.jobs.spawn(async move {
            match fleet
                .call(&key.env, methods::ThreadStop { id: key.id.clone() })
                .await
            {
                Ok(()) => Done::Updated,
                Err(error) => Done::Notice(format!("stop turn: {error}")),
            }
        });
    }

    fn older(&mut self, key: ThreadKey) {
        let fleet = self.fleet.clone();
        self.jobs.spawn(async move {
            match fleet.load_older(&key).await {
                Ok(_has_more) => Done::Updated,
                Err(error) => Done::Notice(format!("load older: {error}")),
            }
        });
    }
}

fn detect_appearance() -> Appearance {
    if matches!(
        terminal_colorsaurus::theme_mode(terminal_colorsaurus::QueryOptions::default()),
        Ok(terminal_colorsaurus::ThemeMode::Light)
    ) {
        Appearance::Light
    } else {
        Appearance::Dark
    }
}

#[cfg(test)]
mod tests {
    use super::merge_prompt;

    #[test]
    fn cli_prompt_merge_is_deterministic_and_idempotent() {
        assert_eq!(merge_prompt("", "review"), Some("review".to_owned()));
        assert_eq!(
            merge_prompt("saved work", "review"),
            Some("review\nsaved work".to_owned())
        );
        assert_eq!(merge_prompt("review", "review"), None);
        assert_eq!(merge_prompt("review\nsaved work", "review"), None);
        assert_eq!(
            merge_prompt("review old", "review"),
            Some("review\nreview old".to_owned())
        );
    }
}
