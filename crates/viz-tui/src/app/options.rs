use std::collections::HashMap;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use viz_client::{
    options::{ModelLevels, OptionRole, model_name, select_option},
    protocol::{
        Attention, ConfigOption, DeleteThread, EnvironmentStatus, GitBranch, Harness,
        HarnessOptions, HarnessSession, ImportSession, MoveThread, OptionChange, OptionChoice,
        OptionKind, OptionValue, RemoveWorktree, SearchHit, Shelf, ThreadStatus, ThreadSummary,
        Worktree, WorktreeTarget,
    },
};
use viz_transcript::present;

use super::{App, Choice, Pick, THREADS, Update, Waiting};
use crate::picker::{Item, Picker, TabMode, truncate};

pub const HARNESS_MODELS: &str = "Harness & Model";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeView {
    Project,
    Active,
    Done,
    Archived,
}

impl ResumeView {
    const fn label(self) -> &'static str {
        match self {
            Self::Project => "This project",
            Self::Active => "Active",
            Self::Done => "Done",
            Self::Archived => "Archived",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ImportChoice {
    pub harness: String,
    pub session: String,
    pub project: Option<String>,
    pub title: Option<String>,
    pub existing: Option<viz_client::protocol::ThreadId>,
}

#[derive(Debug, Clone)]
pub struct ImportPage {
    pub harness: String,
    pub supported: bool,
    pub sessions: Vec<HarnessSession>,
    pub next: Option<String>,
    pub append: bool,
}

#[derive(Debug, Clone, Default)]
pub struct ImportBrowser {
    pub harness: String,
    pub project: Option<String>,
    pub sessions: Vec<HarnessSession>,
    pub next: Option<String>,
}

pub fn option(app: &App, wanted: OptionRole) -> Option<ConfigOption> {
    if let Some(state) = &app.state {
        return state
            .options
            .iter()
            .find(|option| option.role() == wanted)
            .cloned();
    }
    let harness = app.harness()?;
    if wanted == OptionRole::Thinking {
        return match app.settings.levels(&harness.options)? {
            ModelLevels::Current(option) => Some(chosen(app, option)),
            ModelLevels::Model(levels) => Some(ConfigOption {
                id: levels.id.clone(),
                name: levels.name.clone(),
                description: levels.description.clone(),
                category: Some("thought_level".to_owned()),
                kind: OptionKind::Select,
                value: app
                    .settings
                    .thinking
                    .clone()
                    .map_or_else(|| levels.value.clone(), OptionValue::Select),
                choices: levels
                    .choices
                    .iter()
                    .map(|choice| OptionChoice {
                        value: choice.value.clone(),
                        name: choice.name.clone(),
                        description: choice.description.clone(),
                        group: None,
                        thinking: None,
                    })
                    .collect(),
            }),
        };
    }
    harness
        .options
        .iter()
        .find(|option| option.role() == wanted)
        .map(|option| chosen(app, option))
}

pub fn options(app: &App) -> Vec<ConfigOption> {
    if let Some(state) = &app.state {
        return state.options.clone();
    }
    app.harness().map_or_else(Vec::new, |harness| {
        harness
            .options
            .iter()
            .map(|option| chosen(app, option))
            .collect()
    })
}

pub(super) fn chosen(app: &App, option: &ConfigOption) -> ConfigOption {
    ConfigOption {
        value: app.settings.value(option).into_owned(),
        ..option.clone()
    }
}

pub(super) fn catalog(app: &App) -> Vec<ConfigOption> {
    app.harness()
        .map(|harness| harness.options.clone())
        .unwrap_or_default()
}

pub fn current_value(app: &App, role: OptionRole) -> Option<String> {
    option(app, role).map(|option| value_name(&option))
}

pub fn set_option(app: &mut App, id: String, category: Option<&str>, value: OptionValue) {
    if let Some(thread) = app.thread {
        app.done_request(
            "change the option",
            viz_client::protocol::ConfigureThread {
                thread,
                changes: vec![OptionChange { option: id, value }],
            },
        );
        return;
    }
    match OptionRole::of(category) {
        OptionRole::Model => {
            app.draft.inherited.placement.model = None;
            app.draft.inherited.placement.thinking = None;
        }
        OptionRole::Thinking => app.draft.inherited.placement.thinking = None,
        OptionRole::Mode | OptionRole::Other => {
            app.draft.inherited.options.remove(&id);
        }
    }
    let catalog = catalog(app);
    app.settings.set(&catalog, &id, value);
    maybe_fetch_harness_options(app);
}

pub fn maybe_fetch_harness_options(app: &mut App) {
    if app.thread.is_some() {
        return;
    }
    let Some((harness, model)) = app.harness().and_then(|harness| {
        let model = app.settings.unseen_levels(harness)?;
        Some((harness.id.clone(), model.to_owned()))
    }) else {
        return;
    };
    let generation = next_harness_generation(app);
    app.fetch("load model options", move |client| async move {
        let options = client.request(&HarnessOptions { harness, model }).await?;
        Ok(Update::HarnessOptions {
            generation,
            harness: options.harness,
        })
    });
}

pub const fn next_harness_generation(app: &mut App) -> u64 {
    app.harness_generation += 1;
    app.harness_generation
}

pub(super) fn cycle(app: &mut App, role: OptionRole, label: &str) {
    let Some(option) = option(app, role).filter(|option| !option.choices.is_empty()) else {
        app.flash(format!("This harness has no {label} to choose"));
        return;
    };
    let current = match &option.value {
        OptionValue::Select(value) => option
            .choices
            .iter()
            .position(|choice| choice.value == *value),
        OptionValue::Boolean(_) => None,
    };
    let next = current.map_or(0, |index| (index + 1) % option.choices.len());
    let choice = option.choices[next].clone();
    app.flash(format!("{}: {}", option.name, choice.name));
    set_option(
        app,
        option.id,
        option.category.as_deref(),
        OptionValue::Select(choice.value),
    );
}

pub fn cycle_thinking(app: &mut App) {
    cycle(app, OptionRole::Thinking, "thinking levels");
}

pub fn cycle_model(app: &mut App) {
    cycle(app, OptionRole::Model, "models");
}

pub fn open_models(app: &mut App) {
    if app.thread.is_some() {
        match option(app, OptionRole::Model).filter(has_choices) {
            Some(option) => {
                let title = app.harness().map_or_else(
                    || "Model".to_owned(),
                    |harness| format!("Model ({}; /new to change harness)", harness.name),
                );
                app.pick = Some(choices_picker(&title, option));
            }
            None => app.flash("This harness has no models to choose"),
        }
        return;
    }
    if app.harnesses.is_empty() {
        app.flash("Loading harnesses…");
        return;
    }
    app.model_tab = 0;
    open_harness_model_picker(app);
}

pub(super) fn open_harness_model_picker(app: &mut App) {
    let mut tabs = vec!["All".to_owned()];
    tabs.extend(app.harnesses.iter().map(|harness| harness.name.clone()));
    let active = app.model_tab.min(tabs.len().saturating_sub(1));
    app.model_tab = active;
    let items = harness_model_items(app, active);
    let picker = if tabs.len() > 2 {
        Picker::new(HARNESS_MODELS, items).with_tabs(TabMode::Models, tabs, active)
    } else {
        Picker::new(HARNESS_MODELS, items)
    };
    app.pick = Some(picker);
}

pub(super) fn harness_model_items(app: &App, tab: usize) -> Vec<Item<Choice>> {
    let current_harness = app.harness().map(|harness| harness.id.as_str());
    let current_model = option(app, OptionRole::Model).and_then(|opt| match opt.value {
        OptionValue::Select(val) => Some(val),
        OptionValue::Boolean(_) => None,
    });
    let harnesses = if tab == 0 {
        app.harnesses.iter().collect::<Vec<_>>()
    } else {
        app.harnesses.get(tab - 1).into_iter().collect()
    };
    let mut items = Vec::new();
    for harness in harnesses {
        let own = current_harness == Some(harness.id.as_str());
        let model = harness
            .options
            .iter()
            .find(|opt| opt.role() == OptionRole::Model && has_choices(opt));
        let Some(option) = model else {
            items.push(harness_item(harness, own));
            continue;
        };
        for choice in &option.choices {
            let label = if tab == 0 {
                format!("{} · {}", harness.name, model_name(choice))
            } else {
                model_name(choice).to_owned()
            };
            let detail = [choice.group.clone(), choice.description.clone()]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · ");
            items.push(Item {
                label,
                detail,
                current: own && current_model.as_deref() == Some(choice.value.as_str()),
                value: Choice::HarnessModel {
                    harness: harness.id.clone(),
                    model: Some(choice.value.clone()),
                    model_name: Some(choice.name.clone()),
                },
            });
        }
    }
    items
}

fn harness_item(harness: &Harness, own: bool) -> Item<Choice> {
    Item {
        label: harness.name.clone(),
        detail: if harness.default {
            "default".to_owned()
        } else {
            String::new()
        },
        current: own,
        value: Choice::HarnessModel {
            harness: harness.id.clone(),
            model: None,
            model_name: None,
        },
    }
}

fn choose_harness_model(
    app: &mut App,
    harness_id: String,
    model: Option<String>,
    model_name: Option<String>,
) {
    if app.thread.is_some() {
        return;
    }
    let harness_name = app
        .harnesses
        .iter()
        .find(|harness| harness.id == harness_id)
        .map_or_else(|| harness_id.clone(), |harness| harness.name.clone());
    if app.harness().map(|harness| harness.id.as_str()) != Some(harness_id.as_str()) {
        app.draft.inherited.options.clear();
    }
    app.draft.inherited.placement.harness = None;
    app.draft.inherited.placement.model = None;
    app.draft.inherited.placement.thinking = None;
    let project = app
        .settings
        .project
        .as_deref()
        .and_then(|path| app.workspace.as_ref()?.project(path));
    app.settings
        .set_harness(harness_id, project, &app.harnesses);
    let catalog = catalog(app);
    match (model, select_option(&catalog, OptionRole::Model)) {
        (Some(model), Some(option)) => {
            app.settings
                .set(&catalog, &option.id, OptionValue::Select(model));
        }
        (model, _) => {
            app.settings.model = model;
            app.settings.thinking = None;
        }
    }
    maybe_fetch_harness_options(app);
    match model_name {
        Some(name) => app.flash(format!("{harness_name} · {name}")),
        None => app.flash(format!("New threads use {harness_name}")),
    }
}

pub fn open_thinking(app: &mut App) {
    match option(app, OptionRole::Thinking).filter(has_choices) {
        Some(option) => app.pick = Some(choices_picker("Thinking", option)),
        None => app.flash("This model has no thinking levels"),
    }
}

pub fn open_settings(app: &mut App) {
    let items: Vec<Item<Choice>> = options(app)
        .into_iter()
        .filter(|option| option.role() == OptionRole::Other)
        .map(|option| Item {
            detail: [Some(value_name(&option)), option.description.clone()]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · "),
            label: option.name,
            current: false,
            value: Choice::Setting(option.id),
        })
        .collect();
    if items.is_empty() {
        app.flash("This harness has no other settings");
        return;
    }
    app.pick = Some(Picker::new("Settings", items));
}

pub(super) fn open_setting(app: &mut App, id: &str) {
    let Some(option) = options(app).into_iter().find(|option| option.id == id) else {
        return;
    };
    match (option.kind, &option.value) {
        (OptionKind::Boolean, OptionValue::Boolean(on)) => {
            let on = !on;
            app.flash(format!(
                "{}: {}",
                option.name,
                if on { "On" } else { "Off" }
            ));
            set_option(
                app,
                option.id,
                option.category.as_deref(),
                OptionValue::Boolean(on),
            );
        }
        _ if has_choices(&option) => {
            let title = option.name.clone();
            app.pick = Some(choices_picker(&title, option));
        }
        _ => app.flash(format!("{} has no choices", option.name)),
    }
}

pub fn registered_project(app: &App) -> Option<String> {
    app.state.as_ref().map_or_else(
        || {
            (!app.settings.register)
                .then(|| app.settings.project.clone())
                .flatten()
        },
        |state| state.project.clone(),
    )
}

pub fn launch_checkout(app: &App) -> Option<WorktreeTarget> {
    let chosen = app.settings.worktree.as_ref();
    if app.settings.register {
        return chosen.cloned();
    }
    let project = app.settings.project.as_deref();
    project
        .and_then(|path| app.workspace.as_ref()?.project(path))
        .map_or_else(
            || chosen.cloned(),
            |project| Some(project.settings.checkout(chosen)),
        )
}

pub fn open_worktrees(app: &mut App) {
    match registered_project(app) {
        Some(project) => app.fetch_worktrees(project),
        None if app.thread.is_none() && app.settings.project.is_some() => {
            pick_worktree(app, &[]);
        }
        None => app.flash("Only threads in a project can use worktrees"),
    }
}

pub fn open_branches(app: &mut App) {
    match registered_project(app) {
        Some(project) => app.fetch_branches(project),
        None => app.flash("Only registered projects can list branches"),
    }
}

pub fn pick_worktree(app: &mut App, worktrees: &[Worktree]) {
    let launched = app.state.is_some();
    let current = app
        .state
        .as_ref()
        .and_then(|state| state.worktree.as_ref())
        .map(|worktree| worktree.path.as_str());
    let effective = launch_checkout(app);
    let mut items = base_worktree_items(app, launched, current, effective.as_ref());
    items.extend(
        worktrees
            .iter()
            .filter(|wt| !wt.main)
            .map(|wt| worktree_item(wt, launched, current, effective.as_ref())),
    );
    items.extend(remove_worktree_item(worktrees));
    app.pick = Some(Picker::new("Worktree", items));
}

fn base_worktree_items(
    app: &App,
    launched: bool,
    current: Option<&str>,
    effective: Option<&WorktreeTarget>,
) -> Vec<Item<Choice>> {
    let explicit_base = matches!(
        app.settings.worktree,
        Some(WorktreeTarget::New { base: Some(_), .. })
    );
    let mut items = vec![
        Item {
            label: "Project checkout".to_owned(),
            detail: "the project's own directory".to_owned(),
            current: if launched {
                current.is_none()
            } else {
                matches!(effective, None | Some(WorktreeTarget::Local))
            },
            value: Choice::Worktree(WorktreeTarget::Local),
        },
        Item {
            label: "New worktree".to_owned(),
            detail: "a new branch from the checkout's HEAD".to_owned(),
            current: !launched
                && !explicit_base
                && matches!(effective, Some(WorktreeTarget::New { .. })),
            value: Choice::Worktree(WorktreeTarget::New {
                base: None,
                branch: None,
            }),
        },
    ];
    if let Some(project) = registered_project(app) {
        items.push(Item {
            label: "New worktree from branch…".to_owned(),
            detail: "choose a local or remote base branch".to_owned(),
            current: !launched && explicit_base,
            value: Choice::PickBranch { project },
        });
    }
    items
}

fn worktree_item(
    worktree: &Worktree,
    launched: bool,
    current: Option<&str>,
    effective: Option<&WorktreeTarget>,
) -> Item<Choice> {
    let busy = worktree.threads.len();
    let detail = [
        Some(worktree.path.clone()),
        (busy > 0).then(|| format!("{busy} thread{}", if busy == 1 { "" } else { "s" })),
        worktree.managed.then(|| "managed".to_owned()),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ");
    Item {
        label: worktree
            .branch
            .clone()
            .unwrap_or_else(|| "detached HEAD".to_owned()),
        detail,
        current: if launched {
            current == Some(worktree.path.as_str())
        } else {
            matches!(effective, Some(WorktreeTarget::Existing { path }) if *path == worktree.path)
        },
        value: Choice::Worktree(WorktreeTarget::Existing {
            path: worktree.path.clone(),
        }),
    }
}

fn remove_worktree_item(worktrees: &[Worktree]) -> Option<Item<Choice>> {
    let managed: Vec<Worktree> = worktrees
        .iter()
        .filter(|wt| !wt.main && wt.managed)
        .cloned()
        .collect();
    if managed.is_empty() {
        return None;
    }
    let count = managed.len();
    Some(Item {
        label: "Remove a worktree…".to_owned(),
        detail: format!(
            "{count} managed worktree{}",
            if count == 1 { "" } else { "s" }
        ),
        current: false,
        value: Choice::PickRemoveWorktree(managed),
    })
}

pub(super) fn pick_branches(app: &mut App, branches: Vec<GitBranch>, default: Option<&str>) {
    if branches.is_empty() {
        app.flash("No branches found");
        return;
    }
    let mut sorted = branches;
    sorted.sort_by(|left, right| {
        let is_default =
            |branch: &GitBranch| !branch.remote && default == Some(branch.name.as_str());
        is_default(right)
            .cmp(&is_default(left))
            .then(left.remote.cmp(&right.remote))
            .then(left.name.cmp(&right.name))
    });
    let items: Vec<Item<Choice>> = sorted
        .into_iter()
        .map(|branch| {
            let is_default = !branch.remote && default == Some(branch.name.as_str());
            let detail = [
                is_default.then(|| "default".to_owned()),
                branch.remote.then(|| "remote".to_owned()),
                branch.upstream.map(|upstream| format!("tracks {upstream}")),
                branch
                    .checked_out_elsewhere
                    .then(|| "checked out elsewhere".to_owned()),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ");
            Item {
                label: branch.name.clone(),
                detail,
                current: is_default,
                value: Choice::Worktree(WorktreeTarget::New {
                    base: Some(branch.name),
                    branch: None,
                }),
            }
        })
        .collect();
    app.pick = Some(Picker::new("New worktree from branch", items));
}

fn open_remove_worktree(app: &mut App, worktrees: Vec<Worktree>) {
    let items: Vec<Item<Choice>> = worktrees
        .into_iter()
        .map(|worktree| {
            let busy = worktree.threads.len();
            let detail = if busy > 0 {
                format!(
                    "{} · {busy} thread{} (in use)",
                    worktree.path,
                    if busy == 1 { "" } else { "s" }
                )
            } else {
                worktree.path.clone()
            };
            Item {
                label: worktree
                    .branch
                    .unwrap_or_else(|| "detached HEAD".to_owned()),
                detail,
                current: false,
                value: Choice::RemoveWorktree {
                    path: worktree.path,
                    force: false,
                },
            }
        })
        .collect();
    app.pick = Some(Picker::new("Remove worktree (branch is kept)", items));
}

pub(super) fn confirm_force_remove_worktree(app: &mut App, path: String) {
    app.pick = Some(Picker::new(
        "Worktree has local changes — force remove?",
        vec![
            Item {
                label: "Keep it".to_owned(),
                detail: String::new(),
                current: false,
                value: Choice::Cancel,
            },
            Item {
                label: "Force remove worktree".to_owned(),
                detail: format!("discards uncommitted changes in {path}; branch is kept"),
                current: false,
                value: Choice::RemoveWorktree { path, force: true },
            },
        ],
    ));
}

fn choose_worktree(app: &mut App, target: WorktreeTarget) {
    if let Some(thread) = app.thread {
        app.done_request(
            "move the thread",
            MoveThread {
                thread,
                worktree: target,
            },
        );
        app.flash("Moving the thread…");
        return;
    }
    app.flash(match &target {
        WorktreeTarget::Local => "New threads run in the project checkout".to_owned(),
        WorktreeTarget::New {
            base: Some(base), ..
        } => {
            format!("New threads run in a new worktree from {base}")
        }
        WorktreeTarget::New { .. } => "New threads run in a new worktree".to_owned(),
        WorktreeTarget::Existing { path } => format!("New threads run in {path}"),
    });
    app.draft.inherited.placement.worktree = None;
    app.settings.remote_base = false;
    app.settings.worktree = Some(target);
}

pub fn open_import(app: &mut App, args: &str) {
    if app.harnesses.is_empty() {
        app.flash("Loading harnesses…");
        return;
    }
    let query = args.trim();
    if !query.is_empty()
        && let Some(harness) = app.harnesses.iter().find(|harness| {
            harness.id.eq_ignore_ascii_case(query) || harness.name.eq_ignore_ascii_case(query)
        })
    {
        start_import_harness(app, harness.id.clone());
        return;
    }
    let current = app.harness().map(|harness| harness.id.as_str());
    let items: Vec<Item<Choice>> = app
        .harnesses
        .iter()
        .map(|harness| Item {
            label: harness.name.clone(),
            detail: String::new(),
            current: current == Some(harness.id.as_str()),
            value: Choice::ImportHarness(harness.id.clone()),
        })
        .collect();
    app.pick = Some(Picker::new("Import sessions from harness", items));
}

pub(super) fn start_import_harness(app: &mut App, harness: String) {
    let project = registered_project(app);
    app.import = ImportBrowser {
        harness: harness.clone(),
        project: project.clone(),
        sessions: Vec::new(),
        next: None,
    };
    app.fetch_harness_sessions(harness, project, None);
    app.flash("Loading saved sessions…");
}

pub fn show_import_sessions(app: &mut App, page: ImportPage) {
    let ImportPage {
        harness,
        supported,
        sessions,
        next,
        append,
    } = page;
    if app.import.harness != harness {
        return;
    }
    if !supported {
        app.flash("This harness cannot list saved sessions");
        return;
    }
    if append {
        for session in sessions {
            if !app
                .import
                .sessions
                .iter()
                .any(|existing| existing.id == session.id)
            {
                app.import.sessions.push(session);
            }
        }
    } else {
        app.import.sessions = sessions;
    }
    app.import.next = next;
    if app.import.sessions.is_empty() {
        app.flash("No saved sessions found");
        return;
    }
    let items = import_items(app);
    let harness_name = app
        .harnesses
        .iter()
        .find(|harness| harness.id == app.import.harness)
        .map_or_else(
            || app.import.harness.clone(),
            |harness| harness.name.clone(),
        );
    app.pick = Some(Picker::new(format!("Import · {harness_name}"), items));
}

fn import_items(app: &App) -> Vec<Item<Choice>> {
    let mut items: Vec<Item<Choice>> = app
        .import
        .sessions
        .iter()
        .map(|session| import_item(app, session))
        .collect();
    if let Some(cursor) = app.import.next.clone() {
        items.push(Item {
            label: "Load more sessions…".to_owned(),
            detail: String::new(),
            current: false,
            value: Choice::MoreSessions {
                harness: app.import.harness.clone(),
                project: app.import.project.clone(),
                cursor,
            },
        });
    }
    items
}

fn import_item(app: &App, session: &HarnessSession) -> Item<Choice> {
    let label = session
        .title
        .as_deref()
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .unwrap_or(&session.id)
        .to_owned();
    let detail = [
        Some(shorten_home(&session.cwd)),
        session.updated_at.clone(),
        session.thread.map(|_| "imported".to_owned()),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ");
    Item {
        label,
        detail,
        current: session.thread.is_some() && session.thread == app.thread,
        value: Choice::ImportSession(ImportChoice {
            harness: app.import.harness.clone(),
            session: session.id.clone(),
            project: app.import.project.clone(),
            title: session.title.clone(),
            existing: session.thread,
        }),
    }
}

pub fn open_environments(app: &mut App) {
    if app.environments.is_empty() {
        app.waiting = Waiting::Environments;
        app.fetch_environments();
        app.flash("Loading environments…");
        return;
    }
    app.waiting = Waiting::None;
    let items: Vec<Item<Choice>> = app
        .environments
        .iter()
        .map(|env| {
            let status = match env.status {
                EnvironmentStatus::Local => "local",
                EnvironmentStatus::Reachable => "reachable",
                EnvironmentStatus::Unreachable => "unreachable",
            }
            .to_owned();
            Item {
                label: env.id.clone(),
                detail: status,
                current: env.id == app.ctx.environment,
                value: Choice::Environment(env.id.clone()),
            }
        })
        .collect();
    app.pick = Some(Picker::new("Environments", items));
}

pub fn open_detach(app: &mut App) {
    if app.attachments.is_empty() {
        app.flash("No pending attachments");
        return;
    }
    let mut items: Vec<Item<Choice>> = app
        .attachments
        .iter()
        .enumerate()
        .map(|(index, att)| Item {
            label: att.name.clone(),
            detail: format!(
                "{} · {}",
                att.mime,
                present::format_bytes(att.bytes.len() as u64)
            ),
            current: false,
            value: Choice::Detach(Some(index)),
        })
        .collect();
    if app.attachments.len() > 1 {
        items.push(Item {
            label: "Remove all attachments".to_owned(),
            detail: format!("{} files", app.attachments.len()),
            current: false,
            value: Choice::Detach(None),
        });
    }
    app.pick = Some(Picker::new("Remove attachment", items));
}

pub fn pick_search(app: &mut App, query: &str, hits: Vec<SearchHit>) {
    let mut seen = std::collections::HashSet::new();
    let items: Vec<Item<Choice>> = hits
        .into_iter()
        .filter(|hit| seen.insert(hit.thread))
        .map(|hit| Item {
            label: app
                .workspace
                .as_ref()
                .and_then(|workspace| workspace.summary(hit.thread))
                .map_or_else(|| hit.thread.short(), |thread| thread.title.clone()),
            detail: truncate(hit.snippet.trim(), 120),
            current: Some(hit.thread) == app.thread,
            value: Choice::Thread(hit.thread),
        })
        .collect();
    if items.is_empty() {
        app.flash(format!("No thread mentions “{query}”"));
        return;
    }
    app.pick = Some(Picker::new(format!("Search: {query}"), items));
}

pub fn confirm_delete(app: &mut App) {
    let Some(thread) = app.thread else {
        app.flash("Nothing to delete yet");
        return;
    };
    let title = app.title().unwrap_or("this thread").to_owned();
    app.pick = Some(Picker::new(
        "Delete this thread?",
        vec![
            Item {
                label: "Keep it".to_owned(),
                detail: String::new(),
                current: false,
                value: Choice::Cancel,
            },
            Item {
                label: format!("Delete “{title}”"),
                detail: "its history goes; a clean worktree viz made goes too".to_owned(),
                current: false,
                value: Choice::Delete(thread),
            },
        ],
    ));
}

pub(super) fn resume_views(app: &App) -> Vec<ResumeView> {
    if app.settings.project.is_some() {
        vec![
            ResumeView::Project,
            ResumeView::Active,
            ResumeView::Done,
            ResumeView::Archived,
        ]
    } else {
        vec![ResumeView::Active, ResumeView::Done, ResumeView::Archived]
    }
}

pub fn open_threads(app: &mut App) {
    if app.workspace.is_none() {
        app.flash("Loading threads…");
        return;
    }
    let views = resume_views(app);
    let active_tab = views
        .iter()
        .position(|&view| view == app.resume_view)
        .unwrap_or(0);
    app.resume_view = views[active_tab];
    let tabs: Vec<String> = views.iter().map(|view| view.label().to_owned()).collect();
    let items = resume_items(app, app.resume_view);
    app.pick = Some(Picker::new(THREADS, items).with_tabs(TabMode::Threads, tabs, active_tab));
}

pub(super) fn resume_items(app: &App, view: ResumeView) -> Vec<Item<Choice>> {
    let Some(workspace) = &app.workspace else {
        return Vec::new();
    };
    let here_project = app.settings.project.as_deref();
    let mut threads: Vec<&ThreadSummary> = workspace
        .threads()
        .filter(|thread| {
            if !workspace.is_top_level(thread, Some(&app.ctx.environment)) {
                return false;
            }
            match view {
                ResumeView::Project => {
                    !thread.lifecycle.archived
                        && here_project.is_some()
                        && thread.project.as_deref() == here_project
                }
                ResumeView::Active => !thread.lifecycle.archived && thread.shelf != Shelf::Settled,
                ResumeView::Done => !thread.lifecycle.archived && thread.shelf == Shelf::Settled,
                ResumeView::Archived => thread.lifecycle.archived,
            }
        })
        .collect();

    let mut project_latest: HashMap<Option<&str>, i64> = HashMap::new();
    for thread in &threads {
        let key = thread.project.as_deref();
        project_latest
            .entry(key)
            .and_modify(|latest| *latest = (*latest).max(thread.updated_at))
            .or_insert(thread.updated_at);
    }
    threads.sort_by(|left, right| {
        let left_here = here_project.is_some() && left.project.as_deref() == here_project;
        let right_here = here_project.is_some() && right.project.as_deref() == here_project;
        let left_ts = project_latest
            .get(&left.project.as_deref())
            .copied()
            .unwrap_or(0);
        let right_ts = project_latest
            .get(&right.project.as_deref())
            .copied()
            .unwrap_or(0);
        right_here
            .cmp(&left_here)
            .then(right_ts.cmp(&left_ts))
            .then(left.project.cmp(&right.project))
            .then(right.updated_at.cmp(&left.updated_at))
    });

    let now = viz_client::time::now_ms();
    threads
        .into_iter()
        .map(|thread| resume_item(thread, workspace, view, now, app.thread))
        .collect()
}

pub fn pick_key(app: &mut App, key: KeyEvent) {
    if key.code == KeyCode::Esc {
        app.pick = None;
        return;
    }
    if key.code == KeyCode::Enter {
        if let Some(pick) = app.pick.take() {
            chose(app, pick);
        }
        return;
    }
    if key.code == KeyCode::Tab || key.code == KeyCode::BackTab {
        cycle_tab(app, key.code == KeyCode::BackTab);
        return;
    }
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let Some(pick) = &mut app.pick else {
        return;
    };
    if key.code == KeyCode::Up || (key.code == KeyCode::Char('p') && ctrl) {
        pick.up();
    } else if key.code == KeyCode::Down || (key.code == KeyCode::Char('n') && ctrl) {
        pick.down();
    } else if key.code == KeyCode::PageUp {
        pick.page_up();
    } else if key.code == KeyCode::PageDown {
        pick.page_down();
    } else if key.code == KeyCode::Backspace {
        pick.pop();
    } else if let KeyCode::Char(ch) = key.code
        && !ctrl
    {
        pick.push(ch);
    }
}

pub(super) fn cycle_tab(app: &mut App, backwards: bool) {
    let Some(pick) = &mut app.pick else {
        return;
    };
    if pick.tabs.is_empty() {
        return;
    }
    let count = pick.tabs.len();
    let delta: isize = if backwards { -1 } else { 1 };
    let next =
        usize::try_from((pick.active_tab.cast_signed() + delta).rem_euclid(count.cast_signed()))
            .unwrap_or(0);
    let mode = pick.mode;
    pick.active_tab = next;
    match mode {
        TabMode::None => {}
        TabMode::Threads => {
            let views = resume_views(app);
            if let Some(&view) = views.get(next) {
                app.resume_view = view;
                let items = resume_items(app, view);
                if let Some(pick) = &mut app.pick {
                    pick.replace_items(items);
                }
            }
        }
        TabMode::Models => {
            app.model_tab = next;
            let items = harness_model_items(app, next);
            if let Some(pick) = &mut app.pick {
                pick.replace_items(items);
            }
        }
    }
}

pub fn chose(app: &mut App, pick: Pick) {
    let Some(choice) = pick.into_selected() else {
        return;
    };
    match choice {
        Choice::Thread(thread) => app.switch_to(thread, None),
        Choice::Option {
            id,
            category,
            value,
        } => set_option(app, id, category.as_deref(), value),
        Choice::Setting(id) => open_setting(app, &id),
        Choice::HarnessModel {
            harness,
            model,
            model_name,
        } => {
            choose_harness_model(app, harness, model, model_name);
        }
        Choice::Worktree(target) => choose_worktree(app, target),
        Choice::PickBranch { project } => app.fetch_branches(project),
        Choice::PickRemoveWorktree(worktrees) => open_remove_worktree(app, worktrees),
        Choice::RemoveWorktree { path, force } => choose_remove_worktree(app, path, force),
        Choice::ImportHarness(harness) => start_import_harness(app, harness),
        Choice::ImportSession(import) => choose_import(app, import),
        Choice::MoreSessions {
            harness,
            project,
            cursor,
        } => {
            app.fetch_harness_sessions(harness, project, Some(cursor));
            app.flash("Loading more sessions…");
        }
        Choice::Environment(environment) => choose_environment(app, &environment),
        Choice::Detach(index) => choose_detach(app, index),
        Choice::Unqueue { run, edit } => super::queue::unqueue(app, run, edit),
        Choice::Delete(thread) => choose_delete(app, thread),
        Choice::ChildThread(task) => super::agents::describe_subagent(app, task),
        Choice::CancelChild(task) => super::agents::cancel_subagent(app, task),
        Choice::Cancel => {}
    }
}

fn choose_remove_worktree(app: &mut App, path: String, force: bool) {
    app.remove_worktree(RemoveWorktree { path, force });
    app.flash(if force {
        "Force removing worktree…"
    } else {
        "Removing worktree…"
    });
}

fn choose_import(app: &mut App, import: ImportChoice) {
    if let Some(thread) = import.existing {
        app.switch_to(thread, import.title);
    } else {
        app.import_session(ImportSession {
            harness: import.harness,
            session: import.session,
            project: import.project,
            title: import.title,
        });
        app.flash("Importing session…");
    }
}

fn choose_environment(app: &mut App, environment: &str) {
    if environment == app.ctx.environment {
        app.flash(format!("Already on {environment}"));
    } else {
        super::draft::leave_draft(app);
        app.reset_for_environment(environment);
    }
}

fn choose_detach(app: &mut App, index: Option<usize>) {
    if let Some(index) = index {
        if index < app.attachments.len() {
            let removed = app.attachments.remove(index);
            app.flash(format!("Removed {}", removed.name));
        }
    } else {
        let count = app.attachments.len();
        app.attachments.clear();
        app.flash(format!("Removed {count} attachments"));
    }
}

fn choose_delete(app: &mut App, thread: viz_client::protocol::ThreadId) {
    app.done_request(
        "delete the thread",
        DeleteThread {
            thread,
            remove_worktree: true,
        },
    );
    super::command::start_new(app, "── deleted; new thread ──");
}

fn resume_item(
    thread: &ThreadSummary,
    workspace: &viz_client::workspace::WorkspaceReplica,
    view: ResumeView,
    now: i64,
    current_thread: Option<viz_client::protocol::ThreadId>,
) -> Item<Choice> {
    let project_name = thread.project.as_deref().map(|path| {
        workspace
            .project(path)
            .map_or(path, |project| project.name.as_str())
    });
    let (glyph, status_text) = thread_badge(thread);
    let branch = thread
        .worktree
        .as_ref()
        .and_then(|wt| wt.branch.as_deref())
        .map(|branch| format!("⎇ {branch}"));
    let detail = [
        (view != ResumeView::Project)
            .then(|| project_name.map(str::to_owned))
            .flatten(),
        branch,
        Some(thread.harness_name.clone()),
        Some(present::relative_ago(thread.updated_at, now)),
        status_text.map(str::to_owned),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ");
    Item {
        label: format!("{glyph} {}", thread.title),
        detail,
        current: Some(thread.id) == current_thread,
        value: Choice::Thread(thread.id),
    }
}

fn thread_badge(thread: &ThreadSummary) -> (&'static str, Option<&'static str>) {
    if thread.lifecycle.archived {
        return ("▪", Some("archived"));
    }
    match thread.status {
        ThreadStatus::Working => ("●", Some("working")),
        ThreadStatus::Failed => ("✗", Some("failed")),
        ThreadStatus::Idle => match thread.attention {
            Some(Attention::Question) => ("◆", Some("has a question")),
            Some(Attention::Failure) => ("✗", Some("failed")),
            Some(Attention::Unread) => ("○", Some("unread")),
            None if thread.shelf == Shelf::Settled => ("✓", Some("done")),
            None => ("·", None),
        },
    }
}

fn shorten_home(path: &str) -> String {
    std::env::var("HOME")
        .ok()
        .filter(|home| !home.is_empty() && path.starts_with(home.as_str()))
        .map_or_else(
            || path.to_owned(),
            |home| format!("~{}", &path[home.len()..]),
        )
}

const fn has_choices(option: &ConfigOption) -> bool {
    !option.choices.is_empty()
}

fn choices_picker(title: &str, option: ConfigOption) -> Pick {
    let current = match &option.value {
        OptionValue::Select(value) => Some(value.clone()),
        OptionValue::Boolean(_) => None,
    };
    let items = option
        .choices
        .into_iter()
        .map(|choice| Item {
            current: current.as_deref() == Some(choice.value.as_str()),
            detail: [choice.group, choice.description]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · "),
            label: choice.name,
            value: Choice::Option {
                id: option.id.clone(),
                category: option.category.clone(),
                value: OptionValue::Select(choice.value),
            },
        })
        .collect();
    Picker::new(title, items)
}

fn value_name(option: &ConfigOption) -> String {
    match &option.value {
        OptionValue::Boolean(true) => "On".to_owned(),
        OptionValue::Boolean(false) => "Off".to_owned(),
        OptionValue::Select(value) => option
            .choices
            .iter()
            .find(|choice| choice.value == *value)
            .map_or_else(|| value.clone(), |choice| choice.name.clone()),
    }
}
