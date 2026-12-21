use std::{collections::BTreeMap, io, path::PathBuf};

use anyhow::{Context, Result};
use crossterm::event::EventStream;
use futures_util::StreamExt as _;
use ratatui::{Terminal, backend::CrosstermBackend};
use tokio::task::JoinSet;
use viz_app::{
    AppConfig, Drafts, EnvId, ThreadKey,
    protocol::{SendOutcome, ThreadId, methods},
    theme::Appearance,
};
use viz_client::{ClientOptions, FleetClient};
use viz_config::StateRoot;

use crate::{App, Effect, Msg, terminal::TerminalGuard};

enum Done {
    Updated,
    Sent(ThreadKey, u64, Box<SendOutcome>),
    Launched(ThreadKey, Option<u64>),
}
struct Runtime {
    fleet: FleetClient,
    drafts: Drafts,
    root: StateRoot,
    app: App,
    guard: TerminalGuard,
    terminal: Terminal<CrosstermBackend<io::Stdout>>,
    jobs: JoinSet<Result<Done>>,
    // An initial turn retry must address the very same thread on the daemon.
    launch_ids: BTreeMap<EnvId, ThreadId>,
}
impl Drop for Runtime {
    fn drop(&mut self) {
        self.fleet.shutdown();
    }
}

/// Run the interactive fleet shell.
///
/// # Errors
/// Returns configuration, terminal or startup connection failures.
pub async fn run(
    config: Option<PathBuf>,
    initial_env: EnvId,
    thread: Option<ThreadId>,
    prompt: Option<String>,
) -> Result<()> {
    let path = config.as_deref();
    let settings = AppConfig::load(path)?;
    let root = StateRoot::load(path)?;
    let drafts = Drafts::load(&root)?;
    let fleet = FleetClient::connect_config(path, ClientOptions::default())?;
    let appearance = if matches!(
        terminal_colorsaurus::theme_mode(terminal_colorsaurus::QueryOptions::default()),
        Ok(terminal_colorsaurus::ThemeMode::Light)
    ) {
        Appearance::Light
    } else {
        Appearance::Dark
    };
    let scheme = settings
        .theme
        .scheme(appearance)
        .map_err(anyhow::Error::msg)?;
    let app = App::new(initial_env.clone(), &scheme);
    let guard = TerminalGuard::enter()?;
    let terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let mut runtime = Runtime {
        fleet,
        app,
        drafts,
        guard,
        terminal,
        root,
        jobs: JoinSet::new(),
        launch_ids: BTreeMap::new(),
    };
    if let Some(id) = thread {
        runtime.dispatch(Msg::Open(ThreadKey::new(initial_env, id)))?;
    } else {
        runtime.restore();
    }
    if let Some(text) = prompt.filter(|text| !text.trim().is_empty()) {
        runtime.dispatch(Msg::Edited(text))?;
        runtime.dispatch(Msg::Input(crossterm::event::Event::Key(
            crossterm::event::KeyCode::Enter.into(),
        )))?;
    }
    runtime.listen().await
}
impl Runtime {
    async fn listen(&mut self) -> Result<()> {
        let mut events = EventStream::new();
        let mut changes = self.fleet.subscribe();
        let mut notices = self.fleet.subscribe_notices();
        loop {
            let state = changes.borrow_and_update().clone();
            let _effects = self.app.reduce(Msg::Refresh, &state);
            let mut geometry = crate::Geometry::default();
            self.terminal
                .draw(|frame| geometry = self.app.view(frame, &state, &self.drafts))?;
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
                Ok(notice) = notices.recv() => Msg::Notice(notice.notice.message),
                Some(result) = self.jobs.join_next() => match result? {
                    Ok(done) => {
                        self.completed(done)?;
                        continue;
                    }
                    Err(error) => Msg::Notice(error.to_string()),
                }
            };
            if self.dispatch(msg)? {
                break;
            }
        }
        Ok(())
    }

    fn completed(&mut self, done: Done) -> Result<()> {
        match done {
            Done::Updated => {}
            Done::Sent(key, revision, outcome) => {
                if self.drafts.ack_submission(&key, revision) {
                    if self.app.active() == Some(&key) {
                        self.restore();
                    }
                    self.persist();
                }
                if matches!(*outcome, SendOutcome::Steering { .. })
                    && self.app.active() == Some(&key)
                {
                    self.app.notice = "◆ Steering".into();
                }
            }
            Done::Launched(key, revision) => {
                if let Some(revision) = revision
                    && self.drafts.ack_new_submission(&key.env, revision)
                {
                    self.launch_ids.remove(&key.env);
                    self.persist();
                }
                self.dispatch(Msg::Open(key))?;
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
                Effect::Save(text) => {
                    if let Some(key) = self.app.active() {
                        self.drafts.set_text(key, text);
                    } else {
                        self.launch_ids.remove(&self.app.env);
                        self.drafts.set_new_text(&self.app.env, text);
                    }
                    self.persist();
                }
                Effect::Restore => self.restore(),
                Effect::Editor(text) => {
                    let edited = self.guard.edit(&text)?;
                    self.terminal.clear()?;
                    self.dispatch(match edited {
                        Ok(text) => Msg::Edited(text),
                        Err(error) => Msg::Notice(format!("editor: {error}")),
                    })?;
                }
                Effect::Send(key) => self.send(key),
                Effect::Launch(env) => self.launch(env)?,
                request @ (Effect::Open(_)
                | Effect::Close(_)
                | Effect::Stop(_)
                | Effect::Older(_)
                | Effect::Answer(..)) => {
                    let fleet = self.fleet.clone();
                    self.jobs.spawn(Self::request(fleet, request));
                }
            }
        }
        Ok(false)
    }

    fn send(&mut self, key: ThreadKey) {
        if let Some(submission) = self.drafts.begin_submission(&key) {
            let fleet = self.fleet.clone();
            self.jobs.spawn(async move {
                fleet.wait_connected(&key.env).await?;
                let revision = submission.revision;
                let outcome = fleet
                    .send(&key.env, submission.into_prompt_submission(key.id.clone()))
                    .await?;
                Ok(Done::Sent(key, revision, Box::new(outcome)))
            });
        }
    }

    async fn request(fleet: FleetClient, effect: Effect) -> Result<Done> {
        match effect {
            Effect::Open(key) => {
                fleet.wait_connected(&key.env).await?;
                fleet.open_thread(&key).await?;
            }
            Effect::Close(key) => fleet.close_thread(&key).await?,
            Effect::Older(key) => {
                fleet.load_older(&key).await?;
            }
            Effect::Stop(key) => {
                fleet
                    .client(&key.env)
                    .context("unknown environment")?
                    .stop(key.id)
                    .await?;
            }
            Effect::Answer(key, request_id, answer) => {
                fleet
                    .call(
                        &key.env,
                        methods::QuestionAnswer {
                            thread_id: key.id,
                            request_id,
                            answer,
                        },
                    )
                    .await?;
            }
            Effect::Send(_)
            | Effect::Launch(_)
            | Effect::Save(_)
            | Effect::Restore
            | Effect::Editor(_)
            | Effect::Quit => anyhow::bail!("invalid network effect"),
        }
        Ok(Done::Updated)
    }

    fn launch(&mut self, env: EnvId) -> Result<()> {
        let fleet = self.fleet.clone();
        let state = fleet.state();
        let selected = self.app.active().and_then(|key| state.summary(key));
        let cwd = if let Some(summary) = selected {
            summary.cwd.clone()
        } else {
            std::env::current_dir()?.to_string_lossy().into_owned()
        };
        let harness = selected.and_then(|summary| summary.harness.clone());
        let submission = if self.app.active().is_none() {
            self.drafts.begin_new_submission(&env)
        } else {
            None
        };
        let thread_id = submission
            .as_ref()
            .map(|_| self.launch_ids.entry(env.clone()).or_default().clone());
        self.jobs.spawn(async move {
            fleet.wait_connected(&env).await?;
            let revision = submission.as_ref().map(|draft| draft.revision);
            let request = methods::ThreadLaunch {
                cwd,
                parent: None,
                thread_id,
                turn_id: submission.as_ref().map(|draft| draft.turn_id.clone()),
                title: None,
                worktree_branch: None,
                harness,
                settings: viz_app::protocol::ThreadSettings::default(),
                prompt: submission.as_ref().map(|draft| draft.text.clone()),
                attachments: submission.map_or_else(Vec::new, |draft| draft.attachments),
            };
            let detail = fleet.call(&env, request).await?;
            Ok(Done::Launched(
                ThreadKey::new(env, detail.summary.id),
                revision,
            ))
        });
        Ok(())
    }
}
