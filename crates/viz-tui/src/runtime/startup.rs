//! Startup wiring: config loading, unified terminal probing, and the public
//! `run`/`run_with` entry points.

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::{Path, PathBuf},
};

use anyhow::Result;
use crossterm::event::{Event, EventStream};
use futures_util::Stream;
use ratatui::{
    Terminal,
    backend::{Backend, CrosstermBackend},
};
use tokio::task::JoinSet;
use viz_app::{AppConfig, Drafts, EnvId, FleetState, protocol::ThreadId, theme::Appearance};
use viz_client::{ClientOptions, FleetClient};
use viz_config::StateRoot;

use super::Runtime;
use crate::{
    App, Msg,
    images::Images,
    probe::{ProbePlan, detect_probe},
    terminal::TerminalGuard,
};

pub(super) type Editor = Box<dyn FnMut(&str) -> io::Result<io::Result<String>> + Send>;

pub(super) enum EditorHost {
    Terminal(TerminalGuard),
    Hook(Editor),
}

impl EditorHost {
    pub(super) fn edit(&mut self, text: &str) -> io::Result<io::Result<String>> {
        match self {
            Self::Terminal(guard) => guard.edit(text),
            Self::Hook(editor) => editor(text),
        }
    }
}

pub(super) struct Loaded {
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
    let probe = detect_probe();
    let appearance = detect_appearance(probe);
    let guard = TerminalGuard::enter(probe)?;
    let terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    let images = Images::from_probe(probe);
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
/// hooks; the integration test seam (uses text-only images, never probes).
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
    run_with_images(
        config,
        initial_env,
        thread,
        prompt,
        backend,
        events,
        editor,
        Images::headless(),
    )
    .await
}

/// Integration-test seam accepting an explicit image cache (for example a
/// query-free halfblocks cache) without touching terminal capability probing.
///
/// # Errors
/// Returns configuration, terminal, or startup connection failures.
#[doc(hidden)]
#[expect(
    clippy::too_many_arguments,
    reason = "the test seam injects backend, events, editor hook, and explicit image cache"
)]
pub async fn run_with_images<B, S, E>(
    config: Option<PathBuf>,
    initial_env: EnvId,
    thread: Option<ThreadId>,
    prompt: Option<String>,
    backend: B,
    events: S,
    editor: E,
    images: Images,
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
        images,
    )
    .await
}

#[expect(
    clippy::too_many_arguments,
    reason = "startup wires loaded state, terminal seam, editor hook, and image cache together"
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
        attachment_queue: std::collections::VecDeque::new(),
        attachment_pending: BTreeMap::new(),
        attachment_failed: BTreeSet::new(),
        attachment_active: 0,
        attachment_next_token: 0,
        attachment_active_thread: None,
        mention_inflight: None,
        mention_pending: None,
        search_inflight: None,
        search_pending: None,
    };
    let cwd = std::env::current_dir()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default();
    let _quit = runtime.dispatch(Msg::WorkspaceCwd(cwd))?;
    runtime.startup(initial_env, thread, prompt)?;
    runtime.listen(events).await
}

pub(super) fn detect_appearance(probe: ProbePlan) -> Appearance {
    if !probe.allows_queries() {
        return Appearance::Dark;
    }
    if matches!(
        terminal_colorsaurus::theme_mode(terminal_colorsaurus::QueryOptions::default()),
        Ok(terminal_colorsaurus::ThemeMode::Light)
    ) {
        Appearance::Light
    } else {
        Appearance::Dark
    }
}

pub(super) fn merge_prompt(existing: &str, prompt: &str) -> Option<String> {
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

pub(super) fn is_connected(fleet: &FleetClient, env: &EnvId) -> bool {
    fleet
        .state()
        .env(env)
        .is_some_and(viz_app::EnvState::is_connected)
}

pub(super) fn launch_target(app: &App, state: &FleetState) -> Result<(String, Option<String>)> {
    let selected = app.active().and_then(|key| state.summary(key));
    let cwd = match selected {
        Some(summary) => summary.cwd.clone(),
        None => std::env::current_dir()?.to_string_lossy().into_owned(),
    };
    let harness = selected.and_then(|summary| summary.harness.clone());
    Ok((cwd, harness))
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
