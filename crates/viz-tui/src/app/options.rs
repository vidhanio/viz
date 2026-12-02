//! Harness options, merged harness/model picker, Git branch/worktree pickers,
//! session import, improved `/resume`, environment switching, and attachment
//! management.

use std::collections::HashMap;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use viz_client::{
    present,
    protocol::{
        Attention, ConfigOption, ConfigureThread, DeleteThread, DependentChoice, DependentOption,
        EnvironmentStatus, GitBranch, Harness, HarnessSession, HarnessStatus, ImportSession,
        MoveThread, OptionChoice, OptionKind, OptionValue, RemoveWorktree, SearchHit, Shelf,
        ThreadStatus, ThreadSummary, Worktree, WorktreeTarget,
    },
};

use super::{App, Choice, Effect, Job, Pick, THREADS};
use crate::picker::{Item, Picker, truncate};

/// Option categories with their own commands, left out of `/settings`.
const DEDICATED: &[&str] = &["model", "thought_level", "mode"];
/// Title of the unified harness/model picker so `Tab` can cycle harness filter.
const HARNESS_MODELS: &str = "Harness & Model";

/// Filter views for the `/resume` thread picker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ResumeView {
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

/// Paginated state while browsing a harness's saved sessions in `/import`.
#[derive(Debug, Clone, Default)]
pub(super) struct ImportBrowser {
    pub harness: String,
    pub project: Option<String>,
    pub sessions: Vec<HarnessSession>,
    pub next: Option<String>,
}

impl App {
    /// The live option of a category, or the catalog's for a new thread with
    /// the choices made so far.
    pub fn option(&self, category: &str) -> Option<ConfigOption> {
        if let Some(state) = &self.state {
            return state
                .options
                .iter()
                .find(|option| option.category.as_deref() == Some(category))
                .cloned();
        }
        if category == "thought_level"
            && let Some(dependent) = self.model_choice().and_then(|choice| choice.thinking)
        {
            return Some(ConfigOption {
                id: dependent.id,
                name: dependent.name,
                description: dependent.description,
                category: Some(category.to_owned()),
                kind: OptionKind::Select,
                value: self
                    .settings
                    .thinking
                    .clone()
                    .map_or(dependent.value, OptionValue::Select),
                choices: dependent
                    .choices
                    .into_iter()
                    .map(|choice| OptionChoice {
                        value: choice.value,
                        name: choice.name,
                        description: choice.description,
                        group: None,
                        thinking: None,
                    })
                    .collect(),
            });
        }
        let mut option = self
            .options()
            .into_iter()
            .find(|option| option.category.as_deref() == Some(category))?;
        let chosen = match category {
            "model" => self.settings.model.clone(),
            "thought_level" => self.settings.thinking.clone(),
            _ => None,
        };
        if let Some(chosen) = chosen {
            option.value = OptionValue::Select(chosen);
        }
        Some(option)
    }

    /// Every option of the current thread, or the next thread's catalog with
    /// the values chosen so far.
    pub(super) fn options(&self) -> Vec<ConfigOption> {
        if let Some(state) = &self.state {
            return state.options.clone();
        }
        let Some(harness) = self.harness() else {
            return Vec::new();
        };
        harness
            .options
            .iter()
            .cloned()
            .map(|mut option| {
                if let Some(value) = self.settings.options.get(&option.id) {
                    option.value = value.clone();
                }
                option
            })
            .collect()
    }

    pub(super) fn model_choice(&self) -> Option<OptionChoice> {
        let harness = self.harness()?;
        let option = harness
            .options
            .iter()
            .find(|option| option.category.as_deref() == Some("model"))?;
        let value = self
            .settings
            .model
            .clone()
            .or_else(|| match &option.value {
                OptionValue::Select(value) => Some(value.clone()),
                OptionValue::Boolean(_) => None,
            })?;
        option
            .choices
            .iter()
            .find(|choice| choice.value == value)
            .cloned()
    }

    /// The display name of an option's current value.
    pub fn current_value(&self, category: &str) -> Option<String> {
        self.option(category).map(|option| value_name(&option))
    }

    /// Sets an option on the thread, or remembers it for the next launch. A
    /// new model resets the thinking level and probes pre-launch options when
    /// the model's thinking levels haven't been cached yet.
    pub(super) fn set_option(&mut self, id: String, category: Option<&str>, value: OptionValue) {
        if let Some(thread) = self.thread {
            self.effects
                .push(Effect::Job(Job::Configure(ConfigureThread {
                    thread,
                    option: id,
                    value,
                })));
            return;
        }
        match (category, value) {
            (Some("model"), OptionValue::Select(value)) => {
                self.settings.model = Some(value);
                self.settings.thinking = None;
                self.maybe_fetch_harness_options();
            }
            (Some("thought_level"), OptionValue::Select(value)) => {
                self.settings.thinking = Some(value);
            }
            (_, value) => {
                self.settings.options.insert(id, value);
            }
        }
    }

    /// Fetches model-dependent pre-launch options (`harnesses.options`) if the
    /// chosen model differs from the harness's default and has no cached
    /// thinking schema yet.
    pub(super) fn maybe_fetch_harness_options(&mut self) {
        if self.thread.is_some() {
            return;
        }
        let Some(harness) = self.harness() else {
            return;
        };
        let Some(model) = self.settings.model.clone() else {
            return;
        };
        let Some(model_opt) = harness
            .options
            .iter()
            .find(|opt| opt.category.as_deref() == Some("model"))
        else {
            return;
        };
        let is_default = matches!(&model_opt.value, OptionValue::Select(val) if *val == model);
        let has_thinking = model_opt
            .choices
            .iter()
            .find(|choice| choice.value == model)
            .is_some_and(|choice| choice.thinking.is_some());
        if !is_default && !has_thinking {
            self.effects.push(Effect::Job(Job::HarnessOptions {
                harness: harness.id.clone(),
                model,
            }));
        }
    }

    /// Merges newly probed pre-launch options into the cached harness catalog.
    pub(super) fn apply_harness_options(
        &mut self,
        harness_id: &str,
        model: &str,
        options: Vec<ConfigOption>,
    ) {
        let Some(harness) = self.harnesses.iter_mut().find(|h| h.id == harness_id) else {
            return;
        };
        if let Some(thinking_opt) = options
            .iter()
            .find(|opt| opt.category.as_deref() == Some("thought_level"))
        {
            let thinking = DependentOption {
                id: thinking_opt.id.clone(),
                name: thinking_opt.name.clone(),
                description: thinking_opt.description.clone(),
                value: thinking_opt.value.clone(),
                choices: thinking_opt
                    .choices
                    .iter()
                    .map(|choice| DependentChoice {
                        value: choice.value.clone(),
                        name: choice.name.clone(),
                        description: choice.description.clone(),
                    })
                    .collect(),
            };
            if let Some(model_opt) = harness
                .options
                .iter_mut()
                .find(|opt| opt.category.as_deref() == Some("model"))
                && let Some(choice) = model_opt
                    .choices
                    .iter_mut()
                    .find(|choice| choice.value == model)
            {
                choice.thinking = Some(thinking);
            }
        }
        // Merge any non-model/non-thinking options returned for the harness.
        for returned in options {
            if matches!(
                returned.category.as_deref(),
                Some("model" | "thought_level")
            ) {
                continue;
            }
            if let Some(existing) = harness.options.iter_mut().find(|opt| opt.id == returned.id) {
                *existing = returned;
            } else {
                harness.options.push(returned);
            }
        }
    }

    pub(super) fn cycle(&mut self, category: &str, label: &str) {
        let Some(option) = self
            .option(category)
            .filter(|option| !option.choices.is_empty())
        else {
            self.flash(format!("This harness has no {label} to choose"));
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
        self.flash(format!("{}: {}", option.name, choice.name));
        self.set_option(
            option.id,
            option.category.as_deref(),
            OptionValue::Select(choice.value),
        );
    }

    pub(super) fn cycle_thinking(&mut self) {
        self.cycle("thought_level", "thinking levels");
    }

    pub(super) fn cycle_model(&mut self) {
        self.cycle("model", "models");
    }

    /// Unified Harness & Model picker before launch, or the thread's own model
    /// picker once launched.
    pub(super) fn open_models(&mut self) {
        if self.thread.is_some() {
            match self.option("model").filter(has_choices) {
                Some(option) => {
                    let title = self.harness().map_or_else(
                        || "Model".to_owned(),
                        |harness| format!("Model ({}; /new to change harness)", harness.name),
                    );
                    self.pick = Some(choices_picker(&title, option));
                }
                None => self.flash("This harness has no models to choose"),
            }
            return;
        }
        if self.harnesses.is_empty() {
            self.flash("Loading harnesses…");
            return;
        }
        self.model_tab = 0;
        self.open_harness_model_picker();
    }

    fn open_harness_model_picker(&mut self) {
        let mut tabs = vec!["All".to_owned()];
        tabs.extend(self.harnesses.iter().map(|h| h.name.clone()));
        let active = self.model_tab.min(tabs.len().saturating_sub(1));
        self.model_tab = active;
        let items = self.harness_model_items(active);
        let picker = if tabs.len() > 2 {
            Picker::new(HARNESS_MODELS, items).with_tabs(tabs, active)
        } else {
            Picker::new(HARNESS_MODELS, items)
        };
        self.pick = Some(picker);
    }

    fn harness_model_items(&self, tab: usize) -> Vec<Item<Choice>> {
        let current_harness = self.harness().map(|h| h.id.as_str());
        let current_model = self.option("model").and_then(|opt| match opt.value {
            OptionValue::Select(val) => Some(val),
            OptionValue::Boolean(_) => None,
        });
        let harnesses: Vec<&Harness> = if tab == 0 {
            self.harnesses.iter().collect()
        } else {
            self.harnesses.get(tab - 1).into_iter().collect()
        };
        let mut items = Vec::new();
        for harness in harnesses {
            let own = current_harness == Some(harness.id.as_str());
            let model_opt = harness
                .options
                .iter()
                .find(|opt| opt.category.as_deref() == Some("model") && has_choices(opt));
            if let Some(model_opt) = model_opt {
                for choice in &model_opt.choices {
                    let is_current = own && current_model.as_deref() == Some(choice.value.as_str());
                    let label = if tab == 0 {
                        format!("{} · {}", harness.name, choice.name)
                    } else {
                        choice.name.clone()
                    };
                    let detail = [
                        choice.group.clone(),
                        choice.description.clone(),
                        (!matches!(harness.status, HarnessStatus::Ready))
                            .then(|| status_label(&harness.status)),
                    ]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(" · ");
                    items.push(Item {
                        label,
                        detail,
                        preview: None,
                        current: is_current,
                        value: Choice::HarnessModel {
                            harness: harness.id.clone(),
                            model: Some(choice.value.clone()),
                            model_name: Some(choice.name.clone()),
                        },
                    });
                }
            } else {
                let detail = [
                    Some(status_label(&harness.status)),
                    harness.default.then(|| "default".to_owned()),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · ");
                items.push(Item {
                    label: harness.name.clone(),
                    detail,
                    preview: None,
                    current: own,
                    value: Choice::HarnessModel {
                        harness: harness.id.clone(),
                        model: None,
                        model_name: None,
                    },
                });
            }
        }
        items
    }

    /// Selects both harness and (optionally) model for the next thread.
    fn choose_harness_model(
        &mut self,
        harness_id: String,
        model: Option<String>,
        model_name: Option<String>,
    ) {
        if self.thread.is_some() {
            return;
        }
        let harness_changed = self.harness().map(|h| h.id.as_str()) != Some(harness_id.as_str());
        let harness_name = self
            .harnesses
            .iter()
            .find(|h| h.id == harness_id)
            .map_or_else(|| harness_id.clone(), |h| h.name.clone());
        self.settings.harness = Some(harness_id);
        self.settings.model = model;
        self.settings.thinking = None;
        if harness_changed {
            self.settings.options.clear();
        }
        self.maybe_fetch_harness_options();
        match model_name {
            Some(name) => self.flash(format!("{harness_name} · {name}")),
            None => self.flash(format!("New threads use {harness_name}")),
        }
    }

    pub(super) fn open_thinking(&mut self) {
        match self.option("thought_level").filter(has_choices) {
            Some(option) => self.pick = Some(choices_picker("Thinking", option)),
            None => self.flash("This model has no thinking levels"),
        }
    }

    /// Lists the harness's options other than model, thinking, and access.
    pub(super) fn open_settings(&mut self) {
        let items: Vec<Item<Choice>> = self
            .options()
            .into_iter()
            .filter(|option| {
                option
                    .category
                    .as_deref()
                    .is_none_or(|category| !DEDICATED.contains(&category))
            })
            .map(|option| Item {
                detail: [Some(value_name(&option)), option.description.clone()]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(" · "),
                label: option.name,
                preview: None,
                current: false,
                value: Choice::Setting(option.id),
            })
            .collect();
        if items.is_empty() {
            self.flash("This harness has no other settings");
            return;
        }
        self.pick = Some(Picker::new("Settings", items));
    }

    /// Toggles a boolean option, or lists a select option's choices.
    fn open_setting(&mut self, id: &str) {
        let Some(option) = self.options().into_iter().find(|option| option.id == id) else {
            return;
        };
        match (option.kind, &option.value) {
            (OptionKind::Boolean, OptionValue::Boolean(on)) => {
                let on = !on;
                self.flash(format!(
                    "{}: {}",
                    option.name,
                    if on { "On" } else { "Off" }
                ));
                self.set_option(
                    option.id,
                    option.category.as_deref(),
                    OptionValue::Boolean(on),
                );
            }
            _ if has_choices(&option) => {
                let title = option.name.clone();
                self.pick = Some(choices_picker(&title, option));
            }
            _ => self.flash(format!("{} has no choices", option.name)),
        }
    }

    // ----- Git worktrees & branches ------------------------------------

    pub(super) fn registered_project(&self) -> Option<String> {
        self.state.as_ref().map_or_else(
            || {
                (!self.settings.register)
                    .then(|| self.settings.project.clone())
                    .flatten()
            },
            |state| state.project.clone(),
        )
    }

    /// Lists the project's worktrees, or offers the two choices that need no
    /// list when the project is not registered yet.
    pub(super) fn open_worktrees(&mut self) {
        match self.registered_project() {
            Some(project) => self.effects.push(Effect::Job(Job::Worktrees { project })),
            None if self.thread.is_none() && self.settings.project.is_some() => {
                self.pick_worktree(Vec::new());
            }
            None => self.flash("Only threads in a project can use worktrees"),
        }
    }

    /// Lists local and remote branches for the current project (`/branch`).
    pub(super) fn open_branches(&mut self) {
        match self.registered_project() {
            Some(project) => self.effects.push(Effect::Job(Job::Branches { project })),
            None => self.flash("Only registered projects can list branches"),
        }
    }

    pub(super) fn pick_worktree(&mut self, worktrees: Vec<Worktree>) {
        let launched = self.state.as_ref();
        let current_path = launched
            .and_then(|state| state.worktree.as_ref())
            .map(|worktree| worktree.path.clone());
        let chosen = self.settings.worktree.as_ref();
        let mut items = vec![
            Item {
                label: "Project checkout".to_owned(),
                detail: "the project's own directory".to_owned(),
                preview: None,
                current: match launched {
                    Some(_) => current_path.is_none(),
                    None => matches!(chosen, None | Some(WorktreeTarget::Local)),
                },
                value: Choice::Worktree(WorktreeTarget::Local),
            },
            Item {
                label: "New worktree".to_owned(),
                detail: "a new branch from the checkout's HEAD".to_owned(),
                preview: None,
                current: launched.is_none()
                    && matches!(chosen, Some(WorktreeTarget::New { base: None, .. })),
                value: Choice::Worktree(WorktreeTarget::New {
                    base: None,
                    branch: None,
                }),
            },
        ];
        if let Some(project) = self.registered_project() {
            items.push(Item {
                label: "New worktree from branch…".to_owned(),
                detail: "choose a local or remote base branch".to_owned(),
                preview: None,
                current: launched.is_none()
                    && matches!(chosen, Some(WorktreeTarget::New { base: Some(_), .. })),
                value: Choice::PickBranch { project },
            });
        }
        items.extend(worktrees.iter().filter(|worktree| !worktree.main).map(|worktree| {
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
                preview: None,
                current: match launched {
                    Some(_) => current_path.as_deref() == Some(worktree.path.as_str()),
                    None => matches!(chosen, Some(WorktreeTarget::Existing { path }) if *path == worktree.path),
                },
                value: Choice::Worktree(WorktreeTarget::Existing {
                    path: worktree.path.clone(),
                }),
            }
        }));
        let managed: Vec<Worktree> = worktrees
            .into_iter()
            .filter(|wt| !wt.main && wt.managed)
            .collect();
        if !managed.is_empty() {
            items.push(Item {
                label: "Remove a worktree…".to_owned(),
                detail: format!(
                    "{} managed worktree{}",
                    managed.len(),
                    if managed.len() == 1 { "" } else { "s" }
                ),
                preview: None,
                current: false,
                value: Choice::PickRemoveWorktree(managed),
            });
        }
        self.pick = Some(Picker::new("Worktree", items));
    }

    pub(super) fn pick_branches(&mut self, branches: Vec<GitBranch>, default: Option<&str>) {
        if branches.is_empty() {
            self.flash("No branches found");
            return;
        }
        let mut sorted = branches;
        sorted.sort_by(|a, b| {
            let is_default =
                |branch: &GitBranch| !branch.remote && default == Some(branch.name.as_str());
            is_default(b)
                .cmp(&is_default(a))
                .then(a.remote.cmp(&b.remote))
                .then(a.name.cmp(&b.name))
        });
        let items: Vec<Item<Choice>> = sorted
            .into_iter()
            .map(|branch| {
                let is_default = !branch.remote && default == Some(branch.name.as_str());
                let detail = [
                    is_default.then(|| "default".to_owned()),
                    branch.remote.then(|| "remote".to_owned()),
                    branch.upstream.map(|u| format!("tracks {u}")),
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
                    preview: None,
                    current: is_default,
                    value: Choice::Worktree(WorktreeTarget::New {
                        base: Some(branch.name),
                        branch: None,
                    }),
                }
            })
            .collect();
        self.pick = Some(Picker::new("New worktree from branch", items));
    }

    fn open_remove_worktree(&mut self, worktrees: Vec<Worktree>) {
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
                    preview: None,
                    current: false,
                    value: Choice::RemoveWorktree {
                        path: worktree.path,
                        force: false,
                    },
                }
            })
            .collect();
        self.pick = Some(Picker::new("Remove worktree (branch is kept)", items));
    }

    pub(super) fn confirm_force_remove_worktree(&mut self, path: String) {
        self.pick = Some(Picker::new(
            "Worktree has local changes — force remove?",
            vec![
                Item {
                    label: "Keep it".to_owned(),
                    detail: String::new(),
                    preview: None,
                    current: false,
                    value: Choice::Cancel,
                },
                Item {
                    label: "Force remove worktree".to_owned(),
                    detail: format!("discards uncommitted changes in {path}; branch is kept"),
                    preview: None,
                    current: false,
                    value: Choice::RemoveWorktree { path, force: true },
                },
            ],
        ));
    }

    /// Moves the thread there, or runs the next thread there. The server
    /// refuses to move a thread while it works.
    fn choose_worktree(&mut self, target: WorktreeTarget) {
        if let Some(thread) = self.thread {
            self.effects.push(Effect::Job(Job::Move(MoveThread {
                thread,
                worktree: target,
            })));
            self.flash("Moving the thread…");
            return;
        }
        self.flash(match &target {
            WorktreeTarget::Local => "New threads run in the project checkout".to_owned(),
            WorktreeTarget::New {
                base: Some(base), ..
            } => {
                format!("New threads run in a new worktree from {base}")
            }
            WorktreeTarget::New { .. } => "New threads run in a new worktree".to_owned(),
            WorktreeTarget::Existing { path } => format!("New threads run in {path}"),
        });
        self.settings.worktree = Some(target);
    }

    // ----- Import sessions ---------------------------------------------

    pub(super) fn open_import(&mut self, args: &str) {
        if self.harnesses.is_empty() {
            self.flash("Loading harnesses…");
            return;
        }
        let query = args.trim();
        if !query.is_empty()
            && let Some(harness) = self
                .harnesses
                .iter()
                .find(|h| h.id.eq_ignore_ascii_case(query) || h.name.eq_ignore_ascii_case(query))
        {
            self.start_import_harness(harness.id.clone());
            return;
        }
        let current = self.harness().map(|h| h.id.as_str());
        let items: Vec<Item<Choice>> = self
            .harnesses
            .iter()
            .map(|harness| Item {
                label: harness.name.clone(),
                detail: status_label(&harness.status),
                preview: None,
                current: current == Some(harness.id.as_str()),
                value: Choice::ImportHarness(harness.id.clone()),
            })
            .collect();
        self.pick = Some(Picker::new("Import sessions from harness", items));
    }

    fn start_import_harness(&mut self, harness: String) {
        let project = self.registered_project();
        self.import = ImportBrowser {
            harness: harness.clone(),
            project: project.clone(),
            sessions: Vec::new(),
            next: None,
        };
        self.effects.push(Effect::Job(Job::HarnessSessions {
            harness,
            project,
            cursor: None,
        }));
        self.flash("Loading saved sessions…");
    }

    pub(super) fn show_import_sessions(
        &mut self,
        harness: &str,
        supported: bool,
        sessions: Vec<HarnessSession>,
        next: Option<String>,
        append: bool,
    ) {
        if self.import.harness != harness {
            return;
        }
        if !supported {
            self.flash("This harness cannot list saved sessions");
            return;
        }
        if append {
            for session in sessions {
                if !self.import.sessions.iter().any(|s| s.id == session.id) {
                    self.import.sessions.push(session);
                }
            }
        } else {
            self.import.sessions = sessions;
        }
        self.import.next = next;
        if self.import.sessions.is_empty() {
            self.flash("No saved sessions found");
            return;
        }
        let mut items: Vec<Item<Choice>> = self
            .import
            .sessions
            .iter()
            .map(|session| {
                let label = session
                    .title
                    .as_deref()
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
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
                let preview = Some(format!("{} · {} ({})", label, session.cwd, session.id));
                Item {
                    label,
                    detail,
                    preview,
                    current: session.thread.is_some() && session.thread == self.thread,
                    value: Choice::ImportSession {
                        harness: self.import.harness.clone(),
                        session: session.id.clone(),
                        project: self.import.project.clone(),
                        title: session.title.clone(),
                        existing: session.thread,
                    },
                }
            })
            .collect();
        if let Some(cursor) = self.import.next.clone() {
            items.push(Item {
                label: "Load more sessions…".to_owned(),
                detail: String::new(),
                preview: None,
                current: false,
                value: Choice::MoreSessions {
                    harness: self.import.harness.clone(),
                    project: self.import.project.clone(),
                    cursor,
                },
            });
        }
        let harness_name = self
            .harnesses
            .iter()
            .find(|h| h.id == self.import.harness)
            .map_or_else(|| self.import.harness.clone(), |h| h.name.clone());
        self.pick = Some(Picker::new(format!("Import · {harness_name}"), items));
    }

    // ----- Environments ------------------------------------------------

    pub(super) fn open_environments(&mut self) {
        if self.environments.is_empty() {
            self.effects.push(Effect::Job(Job::Environments));
            self.flash("Loading environments…");
            return;
        }
        let items: Vec<Item<Choice>> = self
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
                    preview: None,
                    current: env.id == self.ctx.environment,
                    value: Choice::Environment(env.id.clone()),
                }
            })
            .collect();
        self.pick = Some(Picker::new("Environments", items));
    }

    // ----- Attachments -------------------------------------------------

    pub(super) fn open_detach(&mut self) {
        if self.attachments.is_empty() {
            self.flash("No pending attachments");
            return;
        }
        let mut items: Vec<Item<Choice>> = self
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
                preview: None,
                current: false,
                value: Choice::Detach(Some(index)),
            })
            .collect();
        if self.attachments.len() > 1 {
            items.push(Item {
                label: "Remove all attachments".to_owned(),
                detail: format!("{} files", self.attachments.len()),
                preview: None,
                current: false,
                value: Choice::Detach(None),
            });
        }
        self.pick = Some(Picker::new("Remove attachment", items));
    }

    // ----- Search & Delete ---------------------------------------------

    pub(super) fn pick_search(&mut self, query: &str, hits: Vec<SearchHit>) {
        let mut seen = std::collections::HashSet::new();
        let items: Vec<Item<Choice>> = hits
            .into_iter()
            .filter(|hit| seen.insert(hit.thread))
            .map(|hit| Item {
                label: self
                    .workspace
                    .as_ref()
                    .and_then(|workspace| {
                        workspace
                            .threads
                            .iter()
                            .find(|thread| thread.id == hit.thread)
                    })
                    .map_or_else(|| hit.thread.short(), |thread| thread.title.clone()),
                detail: truncate(hit.snippet.trim(), 120),
                preview: None,
                current: Some(hit.thread) == self.thread,
                value: Choice::Thread(hit.thread),
            })
            .collect();
        if items.is_empty() {
            self.flash(format!("No thread mentions “{query}”"));
            return;
        }
        self.pick = Some(Picker::new(format!("Search: {query}"), items));
    }

    pub(super) fn confirm_delete(&mut self) {
        let Some(thread) = self.thread else {
            self.flash("Nothing to delete yet");
            return;
        };
        let title = self.title().unwrap_or("this thread").to_owned();
        self.pick = Some(Picker::new(
            "Delete this thread?",
            vec![
                Item {
                    label: "Keep it".to_owned(),
                    detail: String::new(),
                    preview: None,
                    current: false,
                    value: Choice::Cancel,
                },
                Item {
                    label: format!("Delete “{title}”"),
                    detail: "its history goes; a clean worktree viz made goes too".to_owned(),
                    preview: None,
                    current: false,
                    value: Choice::Delete(thread),
                },
            ],
        ));
    }

    // ----- Improved /resume --------------------------------------------

    fn resume_views(&self) -> Vec<ResumeView> {
        if self.settings.project.is_some() {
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

    pub(super) fn open_threads(&mut self) {
        if self.workspace.is_none() {
            self.flash("Loading threads…");
            return;
        }
        let views = self.resume_views();
        let active_tab = views
            .iter()
            .position(|&v| v == self.resume_view)
            .unwrap_or(0);
        self.resume_view = views[active_tab];
        let tabs: Vec<String> = views.iter().map(|v| v.label().to_owned()).collect();
        let items = self.resume_items(self.resume_view);
        self.pick = Some(Picker::new(THREADS, items).with_tabs(tabs, active_tab));
    }

    fn resume_items(&self, view: ResumeView) -> Vec<Item<Choice>> {
        let Some(workspace) = &self.workspace else {
            return Vec::new();
        };
        let here_project = self.settings.project.as_deref();
        let mut threads: Vec<&ThreadSummary> = workspace
            .threads
            .iter()
            .filter(|thread| {
                if thread.parent.is_some() {
                    return false;
                }
                match view {
                    ResumeView::Project => {
                        !thread.lifecycle.archived
                            && here_project.is_some()
                            && thread.project.as_deref() == here_project
                    }
                    ResumeView::Active => {
                        !thread.lifecycle.archived && thread.shelf != Shelf::Settled
                    }
                    ResumeView::Done => {
                        !thread.lifecycle.archived && thread.shelf == Shelf::Settled
                    }
                    ResumeView::Archived => thread.lifecycle.archived,
                }
            })
            .collect();

        // Group by project: current project first, then projects by most recent
        // activity, then threads by updated_at descending within each project.
        let mut project_latest: HashMap<Option<&str>, i64> = HashMap::new();
        for thread in &threads {
            let key = thread.project.as_deref();
            project_latest
                .entry(key)
                .and_modify(|latest| *latest = (*latest).max(thread.updated_at))
                .or_insert(thread.updated_at);
        }
        threads.sort_by(|a, b| {
            let a_here = here_project.is_some() && a.project.as_deref() == here_project;
            let b_here = here_project.is_some() && b.project.as_deref() == here_project;
            let a_proj_ts = project_latest
                .get(&a.project.as_deref())
                .copied()
                .unwrap_or(0);
            let b_proj_ts = project_latest
                .get(&b.project.as_deref())
                .copied()
                .unwrap_or(0);
            b_here
                .cmp(&a_here)
                .then(b_proj_ts.cmp(&a_proj_ts))
                .then(a.project.cmp(&b.project))
                .then(b.updated_at.cmp(&a.updated_at))
        });

        let now = jiff::Timestamp::now().as_millisecond();
        let projects = &workspace.projects;
        threads
            .into_iter()
            .map(|thread| resume_item(thread, projects, view, now, self.thread))
            .collect()
    }

    // ----- Picker keys & selection -------------------------------------

    pub(super) fn pick_key(&mut self, key: KeyEvent) {
        let Some(pick) = &mut self.pick else {
            return;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => {
                self.pick = None;
            }
            KeyCode::Enter => {
                if let Some(pick) = self.pick.take() {
                    self.chose(pick);
                }
            }
            KeyCode::Tab | KeyCode::BackTab if !pick.tabs.is_empty() => {
                let delta: isize = if key.code == KeyCode::BackTab { -1 } else { 1 };
                let count = pick.tabs.len();
                let next = usize::try_from(
                    (pick.active_tab.cast_signed() + delta).rem_euclid(count.cast_signed()),
                )
                .unwrap_or(0);
                let title = pick.title.clone();
                pick.active_tab = next;
                if title == THREADS {
                    let views = self.resume_views();
                    if let Some(&view) = views.get(next) {
                        self.resume_view = view;
                        let items = self.resume_items(view);
                        if let Some(pick) = &mut self.pick {
                            pick.replace_items(items);
                        }
                    }
                } else if title == HARNESS_MODELS {
                    self.model_tab = next;
                    let items = self.harness_model_items(next);
                    if let Some(pick) = &mut self.pick {
                        pick.replace_items(items);
                    }
                }
            }
            KeyCode::Up => pick.up(),
            KeyCode::Char('p') if ctrl => pick.up(),
            KeyCode::Down => pick.down(),
            KeyCode::Char('n') if ctrl => pick.down(),
            KeyCode::PageUp => pick.page_up(),
            KeyCode::PageDown => pick.page_down(),
            KeyCode::Backspace => pick.pop(),
            KeyCode::Char(ch) if !ctrl => pick.push(ch),
            _ => {}
        }
    }

    pub(super) fn chose(&mut self, pick: Pick) {
        match pick.into_selected() {
            Some(Choice::Thread(thread)) => self.switch_to(thread, None),
            Some(Choice::Option {
                id,
                category,
                value,
            }) => self.set_option(id, category.as_deref(), value),
            Some(Choice::Setting(id)) => self.open_setting(&id),
            Some(Choice::HarnessModel {
                harness,
                model,
                model_name,
            }) => self.choose_harness_model(harness, model, model_name),
            Some(Choice::Worktree(target)) => self.choose_worktree(target),
            Some(Choice::PickBranch { project }) => {
                self.effects.push(Effect::Job(Job::Branches { project }));
            }
            Some(Choice::PickRemoveWorktree(worktrees)) => self.open_remove_worktree(worktrees),
            Some(Choice::RemoveWorktree { path, force }) => {
                self.effects
                    .push(Effect::Job(Job::RemoveWorktree(RemoveWorktree {
                        path,
                        force,
                    })));
                self.flash(if force {
                    "Force removing worktree…"
                } else {
                    "Removing worktree…"
                });
            }
            Some(Choice::ImportHarness(harness)) => self.start_import_harness(harness),
            Some(Choice::ImportSession {
                harness,
                session,
                project,
                title,
                existing,
            }) => {
                if let Some(thread) = existing {
                    self.switch_to(thread, title);
                } else {
                    self.effects
                        .push(Effect::Job(Job::ImportSession(ImportSession {
                            harness,
                            session,
                            project,
                            title,
                        })));
                    self.flash("Importing session…");
                }
            }
            Some(Choice::MoreSessions {
                harness,
                project,
                cursor,
            }) => {
                self.effects.push(Effect::Job(Job::HarnessSessions {
                    harness,
                    project,
                    cursor: Some(cursor),
                }));
                self.flash("Loading more sessions…");
            }
            Some(Choice::Environment(env)) => {
                if env == self.ctx.environment {
                    self.flash(format!("Already on {env}"));
                } else {
                    self.leave_draft();
                    self.effects.push(Effect::SwitchEnvironment(env));
                }
            }
            Some(Choice::Detach(Some(index))) => {
                if index < self.attachments.len() {
                    let removed = self.attachments.remove(index);
                    self.flash(format!("Removed {}", removed.name));
                }
            }
            Some(Choice::Detach(None)) => {
                let count = self.attachments.len();
                self.attachments.clear();
                self.flash(format!("Removed {count} attachments"));
            }
            Some(Choice::Delete(thread)) => {
                self.effects.push(Effect::Job(Job::Delete(DeleteThread {
                    thread,
                    remove_worktree: true,
                })));
                self.start_new("── deleted; new thread ──");
            }
            Some(Choice::Task(task)) => self.describe_task(task),
            Some(Choice::CancelTask(task)) => self.cancel_task(task),
            Some(Choice::Cancel) | None => {}
        }
    }
}

fn resume_item(
    thread: &ThreadSummary,
    projects: &[viz_client::protocol::Project],
    view: ResumeView,
    now: i64,
    current_thread: Option<viz_client::protocol::ThreadId>,
) -> Item<Choice> {
    let project_name = thread.project.as_deref().map(|path| {
        projects
            .iter()
            .find(|project| project.path == path)
            .map_or(path, |project| project.name.as_str())
    });
    let (glyph, status_text) = thread_badge(thread);
    let branch = thread
        .worktree
        .as_ref()
        .and_then(|wt| wt.branch.as_deref())
        .map(|b| format!("⎇ {b}"));
    let detail = [
        (view != ResumeView::Project)
            .then(|| project_name.map(str::to_owned))
            .flatten(),
        branch.clone(),
        Some(thread.harness_name.clone()),
        Some(ago(now - thread.updated_at)),
        status_text.map(str::to_owned),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ");
    let preview = [
        Some(thread.title.clone()),
        thread.project.as_deref().map(shorten_home),
        branch,
        Some(thread.model.as_deref().map_or_else(
            || thread.harness_name.clone(),
            |m| format!("{} / {m}", thread.harness_name),
        )),
        status_text.map(str::to_owned),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ");
    Item {
        label: format!("{glyph} {}", thread.title),
        detail,
        preview: Some(preview),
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

/// A picker over a select option's choices.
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
            preview: None,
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

/// The display name of an option's value.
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

fn status_label(status: &HarnessStatus) -> String {
    match status {
        HarnessStatus::Ready => "ready".to_owned(),
        HarnessStatus::Unchecked => "not checked yet".to_owned(),
        HarnessStatus::NotInstalled { .. } => "not installed".to_owned(),
        HarnessStatus::SignedOut { .. } => "signed out".to_owned(),
        HarnessStatus::LimitReached { reset, .. } => reset.as_ref().map_or_else(
            || "limit reached".to_owned(),
            |reset| format!("limit reached, {reset}"),
        ),
        HarnessStatus::Failed { message } => message.clone(),
    }
}

/// A duration in milliseconds as `5m`, `3h`, or `2d` ago.
fn ago(millis: i64) -> String {
    let seconds = millis / 1000;
    match seconds {
        ..60 => "just now".to_owned(),
        60..3600 => format!("{}m ago", seconds / 60),
        3600..86_400 => format!("{}h ago", seconds / 3600),
        _ => format!("{}d ago", seconds / 86_400),
    }
}
