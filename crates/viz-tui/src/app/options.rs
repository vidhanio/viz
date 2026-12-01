//! Harness options and the pickers that choose them.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use viz_client::protocol::{
    AccessKind, Attention, ConfigOption, ConfigureThread, DeleteThread, ForkPoint, ForkThread,
    HarnessStatus, MoveThread, OptionChoice, OptionKind, OptionValue, SearchHit, SetThreadAccess,
    ThreadStatus, ThreadSummary, Worktree, WorktreeTarget,
};

use super::{App, Choice, Effect, Job, Pick, THREADS};
use crate::picker::{Item, Picker, truncate};

/// Option categories with their own commands, left out of `/settings`.
const DEDICATED: &[&str] = &["model", "thought_level", "mode"];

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
    fn options(&self) -> Vec<ConfigOption> {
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
    /// new model resets the thinking level, whose choices depend on it.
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
            }
            (Some("thought_level"), OptionValue::Select(value)) => {
                self.settings.thinking = Some(value);
            }
            (_, value) => {
                self.settings.options.insert(id, value);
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

    pub(super) fn open_models(&mut self) {
        match self.option("model").filter(has_choices) {
            Some(option) => self.pick = Some(choices_picker("Model", option)),
            None => self.flash("This harness has no models to choose"),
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

    pub(super) fn open_access(&mut self) {
        let (current, modes) = match &self.state {
            Some(state) => (
                Some(state.access.current.clone()),
                state.access.modes.clone(),
            ),
            None => (
                self.settings.access.clone(),
                self.harness()
                    .map(|harness| harness.access.clone())
                    .unwrap_or_default(),
            ),
        };
        if modes.is_empty() {
            self.flash("This harness has no access modes");
            return;
        }
        let items = modes
            .into_iter()
            .map(|mode| Item {
                current: current.as_ref() == Some(&mode),
                label: mode.label.clone(),
                detail: access_detail(mode.kind).to_owned(),
                value: Choice::Access(mode),
            })
            .collect();
        self.pick = Some(Picker::new("Access", items));
    }

    pub(super) fn open_harnesses(&mut self) {
        if self.harnesses.is_empty() {
            self.flash("Loading harnesses…");
            return;
        }
        let current = self.harness().map(|harness| harness.id.clone());
        let items = self
            .harnesses
            .iter()
            .map(|harness| Item {
                label: harness.name.clone(),
                detail: [
                    Some(status_label(&harness.status)),
                    harness.default.then(|| "default".to_owned()),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · "),
                current: current.as_deref() == Some(harness.id.as_str()),
                value: Choice::Harness(harness.id.clone()),
            })
            .collect();
        let title = if self.thread.is_some() {
            "Continue in another harness"
        } else {
            "Harness"
        };
        self.pick = Some(Picker::new(title, items));
    }

    /// Uses `id` for the next thread, or forks the current thread into it:
    /// a thread keeps the harness it launched with.
    fn choose_harness(&mut self, id: String) {
        let name = self
            .harnesses
            .iter()
            .find(|harness| harness.id == id)
            .map_or_else(|| id.clone(), |harness| harness.name.clone());
        let Some(thread) = self.thread else {
            self.settings.harness = Some(id);
            self.settings.model = None;
            self.settings.thinking = None;
            self.settings.access = None;
            self.settings.options.clear();
            self.flash(format!("New threads use {name}"));
            return;
        };
        if self.state.as_ref().is_some_and(|state| state.harness == id) {
            return;
        }
        self.effects.push(Effect::Job(Job::Fork(ForkThread {
            thread,
            point: ForkPoint::Head,
            worktree: None,
            harness: Some(id),
            title: None,
            request_id: None,
        })));
        self.flash(format!("Forking into {name}…"));
    }

    /// Lists the project's worktrees, or offers the two choices that need no
    /// list when the project is not registered yet.
    pub(super) fn open_worktrees(&mut self) {
        let project = match &self.state {
            Some(state) => state.project.clone(),
            None => (!self.settings.register)
                .then(|| self.settings.project.clone())
                .flatten(),
        };
        match project {
            Some(project) => self.effects.push(Effect::Job(Job::Worktrees { project })),
            None if self.thread.is_none() && self.settings.project.is_some() => {
                self.pick_worktree(&[]);
            }
            None => self.flash("Only threads in a project can use worktrees"),
        }
    }

    pub(super) fn pick_worktree(&mut self, worktrees: &[Worktree]) {
        let launched = self.state.as_ref();
        let current_path = launched
            .and_then(|state| state.worktree.as_ref())
            .map(|worktree| worktree.path.clone());
        let chosen = self.settings.worktree.as_ref();
        let mut items = vec![
            Item {
                label: "Project checkout".to_owned(),
                detail: "the project's own directory".to_owned(),
                current: match launched {
                    Some(_) => current_path.is_none(),
                    None => matches!(chosen, None | Some(WorktreeTarget::Local)),
                },
                value: Choice::Worktree(WorktreeTarget::Local),
            },
            Item {
                label: "New worktree".to_owned(),
                detail: "a new branch from the checkout's HEAD".to_owned(),
                current: launched.is_none() && matches!(chosen, Some(WorktreeTarget::New { .. })),
                value: Choice::Worktree(WorktreeTarget::New {
                    base: None,
                    branch: None,
                }),
            },
        ];
        items.extend(worktrees.iter().filter(|worktree| !worktree.main).map(|worktree| {
            let busy = worktree.threads.len();
            Item {
                label: worktree
                    .branch
                    .clone()
                    .unwrap_or_else(|| "detached HEAD".to_owned()),
                detail: if busy > 0 {
                    format!(
                        "{} · {busy} thread{}",
                        worktree.path,
                        if busy == 1 { "" } else { "s" }
                    )
                } else {
                    worktree.path.clone()
                },
                current: match launched {
                    Some(_) => current_path.as_deref() == Some(worktree.path.as_str()),
                    None => matches!(chosen, Some(WorktreeTarget::Existing { path }) if *path == worktree.path),
                },
                value: Choice::Worktree(WorktreeTarget::Existing {
                    path: worktree.path.clone(),
                }),
            }
        }));
        self.pick = Some(Picker::new("Worktree", items));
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
            WorktreeTarget::New { .. } => "New threads run in a new worktree".to_owned(),
            WorktreeTarget::Existing { path } => format!("New threads run in {path}"),
        });
        self.settings.worktree = Some(target);
    }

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

    pub(super) fn open_threads(&mut self) {
        let Some(workspace) = &self.workspace else {
            self.flash("Loading threads…");
            return;
        };
        let mut threads: Vec<&ThreadSummary> = workspace
            .threads
            .iter()
            .filter(|thread| !thread.lifecycle.archived && thread.parent.is_none())
            .collect();
        // Threads in this directory's project first, then the most recent.
        let project = self.settings.project.as_deref();
        threads.sort_by(|a, b| {
            let here =
                |thread: &ThreadSummary| thread.project.as_deref() == project && project.is_some();
            here(b).cmp(&here(a)).then(b.updated_at.cmp(&a.updated_at))
        });
        let now = jiff::Timestamp::now().as_millisecond();
        let projects = &workspace.projects;
        let items = threads
            .into_iter()
            .map(|thread| {
                let project = thread.project.as_deref().map(|path| {
                    projects
                        .iter()
                        .find(|project| project.path == path)
                        .map_or(path, |project| project.name.as_str())
                });
                let status = match thread.status {
                    ThreadStatus::Working => Some("working"),
                    ThreadStatus::Failed => Some("failed"),
                    ThreadStatus::Idle => thread.attention.map(|attention| match attention {
                        Attention::Approval => "needs approval",
                        Attention::Question => "has a question",
                        Attention::Failure => "failed",
                        Attention::Unread => "unread",
                    }),
                };
                let detail = [
                    project.map(str::to_owned),
                    Some(thread.harness_name.clone()),
                    Some(ago(now - thread.updated_at)),
                    status.map(str::to_owned),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · ");
                Item {
                    label: thread.title.clone(),
                    detail,
                    current: Some(thread.id) == self.thread,
                    value: Choice::Thread(thread.id),
                }
            })
            .collect();
        self.pick = Some(Picker::new(THREADS, items));
    }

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
            Some(Choice::Access(mode)) => match self.thread {
                Some(thread) => self.effects.push(Effect::Job(Job::Access(SetThreadAccess {
                    thread,
                    access: Some(mode),
                }))),
                None => self.settings.access = Some(mode),
            },
            Some(Choice::Harness(id)) => self.choose_harness(id),
            Some(Choice::Worktree(target)) => self.choose_worktree(target),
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

const fn access_detail(kind: AccessKind) -> &'static str {
    match kind {
        AccessKind::Full => "Approve everything",
        AccessKind::Auto => "The harness decides; asks about the rest",
        AccessKind::AcceptEdits => "Approve edits; ask for the rest",
        AccessKind::Ask => "Ask before acting",
        AccessKind::ReadOnly => "Read and plan only",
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
