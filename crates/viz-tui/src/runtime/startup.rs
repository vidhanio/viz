//! Startup wiring: config loading, unified terminal probing, and the public
//! `run`/`run_with` entry points.

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::{Path, PathBuf},
};

use anyhow::Result;
use crossterm::event::Event;
use futures_util::Stream;
use ratatui::{
    Terminal,
    backend::{Backend, CrosstermBackend},
};
use tokio::task::JoinSet;
use viz_app::{AppConfig, Drafts, EnvId, FleetState, protocol::ThreadId, theme::Appearance};
use viz_client::{ClientOptions, FleetClient};
use viz_config::StateRoot;

use super::{EventSource, Runtime};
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
    let images = Images::from_probe(probe);
    let guard = TerminalGuard::enter(probe)?;
    let terminal = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    start(
        loaded,
        initial_env,
        thread,
        prompt,
        appearance,
        terminal,
        EventSource::crossterm(),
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
        EventSource::injected(events),
        EditorHost::Hook(Box::new(editor)),
        images,
    )
    .await
}

#[expect(
    clippy::too_many_arguments,
    reason = "startup wires loaded state, terminal seam, editor hook, and image cache together"
)]
async fn start<B>(
    loaded: Loaded,
    initial_env: EnvId,
    thread: Option<ThreadId>,
    prompt: Option<String>,
    appearance: Appearance,
    terminal: Terminal<B>,
    events: EventSource,
    editor: EditorHost,
    images: Images,
) -> Result<()>
where
    B: Backend<Error = io::Error> + Send + 'static,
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
        job_guards: BTreeMap::new(),
        events,
        pending_editor: None,
        drafts_dirty: false,
        draft_flush_at: None,
        images,
        launch_ids: BTreeMap::new(),
        desired: BTreeSet::new(),
        opening: BTreeSet::new(),
        closing: BTreeSet::new(),
        opened: BTreeSet::new(),
        pending_steers: BTreeMap::new(),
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
    runtime.listen().await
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

fn resolve_launch_cwd(
    selected: Option<String>,
    current: io::Result<PathBuf>,
) -> std::result::Result<String, String> {
    if let Some(cwd) = selected {
        return Ok(cwd);
    }
    current
        .map(|path| path.to_string_lossy().into_owned())
        .map_err(|error| format!("current directory unavailable: {error}"))
}

pub(super) fn launch_target(
    app: &App,
    state: &FleetState,
    env: &EnvId,
) -> std::result::Result<(String, Option<String>), String> {
    let selected = app
        .active()
        .filter(|key| &key.env == env)
        .and_then(|key| state.summary(key));
    let fallback_harness = app
        .active()
        .and_then(|key| state.summary(key))
        .and_then(|summary| summary.harness.clone());
    let cwd = if let Some(summary) = selected {
        summary.cwd.clone()
    } else {
        let Some(env_state) = state.env(env) else {
            return Err(format!("environment @{env} is unavailable"));
        };
        if !env_state.local || env != &app.env {
            return Err(format!(
                "no working directory for remote environment @{env}; open a thread or choose a directory first"
            ));
        }
        resolve_launch_cwd(None, std::env::current_dir())?
    };
    let harness = selected
        .and_then(|summary| summary.harness.clone())
        .or(fallback_harness);
    Ok((cwd, harness))
}

#[cfg(test)]
mod tests {
    use std::{io, path::PathBuf};

    use viz_app::{
        Fixture,
        theme::{Appearance, Scheme},
    };

    use super::{launch_target, merge_prompt, resolve_launch_cwd};
    use crate::App;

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

    #[test]
    fn remote_launch_never_falls_back_to_local_working_directory() {
        let fixture = Fixture::new();
        let remote = App::new(
            fixture.studio_env.clone(),
            &Scheme::default_for(Appearance::Dark),
        );
        let error = launch_target(&remote, &fixture.fleet, &fixture.studio_env)
            .expect_err("remote launch without a thread or explicit directory must fail");
        assert!(
            error.contains("remote environment @studio"),
            "unexpected error: {error}"
        );

        let mut active_remote = App::new(
            fixture.studio_env.clone(),
            &Scheme::default_for(Appearance::Dark),
        );
        let _opened = active_remote.reduce(
            crate::Msg::Open(fixture.studio_child_key.clone()),
            &fixture.fleet,
        );
        let expected = fixture
            .fleet
            .summary(&fixture.studio_child_key)
            .expect("studio thread summary")
            .cwd
            .clone();
        let (cwd, _) = launch_target(&active_remote, &fixture.fleet, &fixture.studio_env)
            .expect("remote active thread cwd");
        assert_eq!(cwd, expected);

        let local = App::new(
            fixture.local_env.clone(),
            &Scheme::default_for(Appearance::Dark),
        );
        let (cwd, _) = launch_target(&local, &fixture.fleet, &fixture.local_env)
            .expect("local fallback working directory");
        assert_ne!(cwd, "");
    }

    #[test]
    fn deleted_current_directory_surfaces_error_instead_of_exiting() {
        assert_eq!(
            resolve_launch_cwd(None, Ok(PathBuf::from("/tmp/work"))),
            Ok("/tmp/work".to_owned())
        );
        assert_eq!(
            resolve_launch_cwd(Some("/repo".into()), Err(io::Error::other("gone"))),
            Ok("/repo".to_owned())
        );
        let error = resolve_launch_cwd(None, Err(io::Error::other("deleted"))).expect_err("error");
        assert!(error.contains("current directory unavailable"), "{error}");
    }
}
