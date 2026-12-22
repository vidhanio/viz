//! New-thread, worktree, branch, and fork flow actions and dialog input.

use std::path::Path;

use crossterm::event::{KeyCode as Code, KeyEvent, KeyModifiers as Mods};
use viz_app::{EnvId, FleetState, ThreadKey, protocol::ThreadSummary};

use super::super::{App, connected};
use crate::{
    Effect, LaunchOrigin,
    dialog::{
        Dialog, GitOrigin, Item, PromptPurpose, TextInput, TextPrompt, WorkflowChoice,
        WorkflowDialog,
    },
    effect::MetadataChange,
};

impl App {
    pub(crate) fn summary(fleet: &FleetState, key: &ThreadKey) -> Option<ThreadSummary> {
        fleet
            .thread(key)
            .map(|view| view.detail().summary.clone())
            .or_else(|| fleet.summary(key).cloned())
    }

    pub(crate) fn open_new_thread_flow(&mut self, fleet: &FleetState) -> Vec<Effect> {
        let env = self.current_target().env().clone();
        if !connected(fleet, &env) {
            self.notice = format!("new thread: @{env} is disconnected");
            return vec![];
        }
        let items = self.new_thread_target_items(&env, fleet);
        self.dialogs
            .push(Dialog::Workflow(WorkflowDialog::new("New thread", items)));
        vec![]
    }

    pub(crate) fn new_thread_target_items(
        &self,
        env: &EnvId,
        fleet: &FleetState,
    ) -> Vec<Item<WorkflowChoice>> {
        let mut directories: Vec<(String, String)> = Vec::new();
        let active = self.active().filter(|key| &key.env == env);
        if let Some(summary) = active.and_then(|key| Self::summary(fleet, key)) {
            push_directory(&mut directories, &summary.cwd, "current");
        }
        if let Some(state) = fleet.env(env) {
            if let Some(snapshot) = state.workspace.snapshot() {
                for repo in &snapshot.pinned_repos {
                    push_directory(&mut directories, repo, "pinned");
                }
            }
            if env == &self.env && fleet.env(env).is_some_and(|state| state.local) {
                push_directory(&mut directories, &self.default_cwd, "workspace");
            }
            for thread in state.workspace.threads() {
                push_directory(&mut directories, &thread.cwd, "thread");
                push_directory(&mut directories, &thread.repo, "repo");
            }
        }
        let mut items = directories
            .into_iter()
            .map(|(path, hint)| Item {
                group: "Directories",
                label: path.clone(),
                hint,
                value: WorkflowChoice::NewThreadTarget {
                    env: env.clone(),
                    cwd: path,
                },
            })
            .collect::<Vec<_>>();
        items.push(Item {
            group: "Directories",
            label: "Enter directory…".into(),
            hint: "absolute path".into(),
            value: WorkflowChoice::EnterNewThreadDirectory { env: env.clone() },
        });
        items
    }

    pub(crate) fn open_worktree_picker(&mut self, fleet: &FleetState) -> Vec<Effect> {
        let Some(key) = self.active().cloned() else {
            self.notice = "worktrees: no active thread".into();
            return vec![];
        };
        let Some(summary) = Self::summary(fleet, &key) else {
            self.notice = "worktrees: no active thread".into();
            return vec![];
        };
        if !connected(fleet, &key.env) {
            self.notice = format!("worktrees: @{} is disconnected", key.env);
            return vec![];
        }
        self.begin_load_worktrees(key.env, summary.cwd, GitOrigin::WorktreePicker, "Worktrees")
    }

    pub(crate) fn open_worktree_mode(
        &mut self,
        env: EnvId,
        cwd: String,
        title: &'static str,
    ) -> Vec<Effect> {
        let items = vec![
            Item {
                group: "Worktree",
                label: "Current checkout".into(),
                hint: cwd.clone(),
                value: WorkflowChoice::WorktreeCurrent {
                    env: env.clone(),
                    cwd: cwd.clone(),
                },
            },
            Item {
                group: "Worktree",
                label: "Existing worktree…".into(),
                hint: "choose from git worktrees".into(),
                value: WorkflowChoice::WorktreeExisting {
                    env: env.clone(),
                    cwd: cwd.clone(),
                },
            },
            Item {
                group: "Worktree",
                label: "New branch / worktree…".into(),
                hint: "create an isolated managed worktree".into(),
                value: WorkflowChoice::WorktreeNewBranch { env, cwd },
            },
        ];
        self.replace_dialog_workflow(title, items);
        vec![]
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "launch flow carries the explicit target directory, branch, and title"
    )]
    pub(crate) fn launch_configured_in(
        &mut self,
        env: EnvId,
        cwd: String,
        worktree_branch: Option<String>,
        title: Option<String>,
        fleet: &FleetState,
    ) -> Vec<Effect> {
        if !connected(fleet, &env) {
            self.notice = format!("new thread: @{env} is disconnected");
            return vec![];
        }
        if self.launching.is_some() {
            self.notice = "new thread launch already in progress".into();
            return vec![];
        }
        self.launching = Some(LaunchOrigin::NewThread);
        self.scroll = 0;
        vec![Effect::LaunchThreadIn {
            env,
            cwd,
            worktree_branch,
            title,
        }]
    }

    pub(crate) fn launch_fork(
        &mut self,
        source: ThreadKey,
        title: Option<String>,
        worktree_branch: Option<String>,
        fleet: &FleetState,
    ) -> Vec<Effect> {
        if !connected(fleet, &source.env) {
            self.notice = format!("fork: @{} is disconnected", source.env);
            return vec![];
        }
        if self.settings_update_in_flight(&source) {
            self.notice = "Applying settings…".into();
            return vec![];
        }
        vec![Effect::ForkThread {
            source,
            title,
            worktree_branch,
        }]
    }

    pub(crate) fn workflow_key(&mut self, key: KeyEvent, fleet: &FleetState) -> Vec<Effect> {
        if key.code == Code::Esc {
            self.dialogs.pop();
            return vec![];
        }
        let choice = match self.dialogs.current() {
            Some(Dialog::Workflow(select)) => select.key(key).cloned(),
            _ => None,
        };
        let Some(choice) = choice else {
            return vec![];
        };
        self.commit_workflow_choice(choice, fleet)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one dispatcher handles every workflow select choice and its dialog transition"
    )]
    pub(crate) fn commit_workflow_choice(
        &mut self,
        choice: WorkflowChoice,
        fleet: &FleetState,
    ) -> Vec<Effect> {
        match choice {
            WorkflowChoice::Noop => vec![],
            WorkflowChoice::NewThreadTarget { env, cwd } => {
                self.open_worktree_mode(env, cwd, "Worktree")
            }
            WorkflowChoice::EnterNewThreadDirectory { env } => {
                self.dialogs.pop();
                self.dialogs.push(Dialog::Prompt(TextPrompt::new(
                    "New thread directory",
                    "Absolute path on the target environment",
                    TextInput::default(),
                    PromptPurpose::NewThreadDirectory { env },
                )));
                vec![]
            }
            WorkflowChoice::WorktreeCurrent { env, cwd } => {
                self.dialogs.pop();
                self.launch_configured_in(env, cwd, None, None, fleet)
            }
            WorkflowChoice::WorktreeExisting { env, cwd } => {
                self.begin_load_worktrees(env, cwd, GitOrigin::NewThread, "Existing worktree")
            }
            WorkflowChoice::WorktreeNewBranch { env, cwd } => {
                self.begin_load_branches(env, cwd, GitOrigin::NewThread)
            }
            WorkflowChoice::LaunchIn {
                env,
                cwd,
                worktree_branch,
            } => {
                self.dialogs.pop();
                self.launch_configured_in(env, cwd, worktree_branch, None, fleet)
            }
            WorkflowChoice::EnterNewThreadBranch { env, cwd } => {
                self.dialogs.pop();
                self.dialogs.push(Dialog::Prompt(TextPrompt::new(
                    "New branch name",
                    "Managed worktree branch, created from HEAD if absent",
                    TextInput::default(),
                    PromptPurpose::NewThreadBranch { env, cwd },
                )));
                vec![]
            }
            WorkflowChoice::ForkSameCheckout { source, title } => {
                self.dialogs.pop();
                self.launch_fork(source, title, None, fleet)
            }
            WorkflowChoice::ForkNewWorktree { source, title } => {
                self.dialogs.pop();
                self.dialogs.push(Dialog::Prompt(TextPrompt::new(
                    "Fork branch name",
                    "Isolated managed worktree branch for the fork",
                    TextInput::default(),
                    PromptPurpose::ForkBranch { source, title },
                )));
                vec![]
            }
            WorkflowChoice::OpenThread(key) => {
                self.dialogs.pop();
                self.open(&key, fleet)
            }
        }
    }

    pub(crate) fn open_fork_mode_dialog(
        &mut self,
        source: ThreadKey,
        title: Option<String>,
        fleet: &FleetState,
    ) -> Vec<Effect> {
        let cwd = Self::summary(fleet, &source).map(|summary| summary.cwd);
        let hint = cwd.unwrap_or_default();
        let items = vec![
            Item {
                group: "Worktree",
                label: "Same checkout".into(),
                hint,
                value: WorkflowChoice::ForkSameCheckout {
                    source: source.clone(),
                    title: title.clone(),
                },
            },
            Item {
                group: "Worktree",
                label: "New worktree…".into(),
                hint: "create an isolated managed worktree".into(),
                value: WorkflowChoice::ForkNewWorktree { source, title },
            },
        ];
        self.replace_dialog_workflow("Fork worktree", items);
        vec![]
    }

    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "unrelated terminal keys leave the single-line prompt unchanged"
    )]
    pub(crate) fn prompt_key(&mut self, key: KeyEvent, fleet: &FleetState) -> Vec<Effect> {
        if key.code == Code::Esc {
            self.dialogs.pop();
            return vec![];
        }
        if key.code == Code::Enter && key.modifiers == Mods::NONE {
            let Some(Dialog::Prompt(prompt)) = self.dialogs.current() else {
                return vec![];
            };
            let purpose = prompt.purpose.clone();
            let text = prompt.input.text().trim().to_owned();
            return self.submit_prompt(purpose, text, fleet);
        }
        let Some(Dialog::Prompt(prompt)) = self.dialogs.current() else {
            return vec![];
        };
        let mut changed = false;
        match key.code {
            Code::Char('u' | 'U') if key.modifiers == Mods::CONTROL => {
                prompt.input.clear();
                changed = true;
            }
            Code::Char(character)
                if !key.modifiers.contains(Mods::CONTROL)
                    && !key.modifiers.contains(Mods::ALT)
                    && !character.is_control() =>
            {
                prompt.input.insert_char(character);
                changed = true;
            }
            Code::Backspace => {
                prompt.input.backspace();
                changed = true;
            }
            Code::Delete => {
                prompt.input.delete();
                changed = true;
            }
            Code::Left => prompt.input.left(),
            Code::Right => prompt.input.right(),
            Code::Home => prompt.input.home(),
            Code::End => prompt.input.end(),
            _ => {}
        }
        if changed {
            prompt.clear_error();
        }
        vec![]
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one submit handler validates and transitions every inline text prompt purpose"
    )]
    pub(crate) fn submit_prompt(
        &mut self,
        purpose: PromptPurpose,
        text: String,
        fleet: &FleetState,
    ) -> Vec<Effect> {
        match purpose {
            PromptPurpose::RenameThread { key, original } => {
                if text.is_empty() {
                    self.fail_current_prompt("title cannot be empty");
                    return vec![];
                }
                if text == original.trim() {
                    self.dialogs.pop();
                    self.notice = "rename: title unchanged".into();
                    return vec![];
                }
                if !connected(fleet, &key.env) {
                    self.fail_current_prompt(format!("@{} is disconnected", key.env));
                    return vec![];
                }
                self.dialogs.pop();
                vec![Effect::UpdateMetadata {
                    key,
                    change: MetadataChange::Rename { title: text },
                }]
            }
            PromptPurpose::ForkTitle { source, original } => {
                let title = if text.is_empty() || text == original.trim() {
                    None
                } else {
                    Some(text)
                };
                self.open_fork_mode_dialog(source, title, fleet)
            }
            PromptPurpose::NewThreadDirectory { env } => {
                if text.is_empty() {
                    self.fail_current_prompt("directory cannot be empty");
                    return vec![];
                }
                if !Path::new(&text).is_absolute() {
                    self.fail_current_prompt("directory must be an absolute path");
                    return vec![];
                }
                if !connected(fleet, &env) {
                    self.fail_current_prompt(format!("@{env} is disconnected"));
                    return vec![];
                }
                self.open_worktree_mode(env, text, "Worktree")
            }
            PromptPurpose::NewThreadBranch { env, cwd } => {
                if !self.validate_branch_name(&text) {
                    return vec![];
                }
                if !connected(fleet, &env) {
                    self.fail_current_prompt(format!("@{env} is disconnected"));
                    return vec![];
                }
                self.dialogs.pop();
                self.launch_configured_in(env, cwd, Some(text), None, fleet)
            }
            PromptPurpose::ForkBranch { source, title } => {
                if !self.validate_branch_name(&text) {
                    return vec![];
                }
                if !connected(fleet, &source.env) {
                    self.fail_current_prompt(format!("@{} is disconnected", source.env));
                    return vec![];
                }
                self.dialogs.pop();
                self.launch_fork(source, title, Some(text), fleet)
            }
        }
    }

    pub(crate) fn validate_branch_name(&mut self, text: &str) -> bool {
        if text.is_empty() {
            self.fail_current_prompt("branch name cannot be empty");
            return false;
        }
        if text.chars().any(char::is_whitespace) {
            self.fail_current_prompt("branch name cannot contain whitespace");
            return false;
        }
        if text.starts_with('-') {
            self.fail_current_prompt("branch name cannot start with '-'");
            return false;
        }
        true
    }
}

fn push_directory(directories: &mut Vec<(String, String)>, path: &str, hint: &str) {
    let path = path.trim();
    if path.is_empty() {
        return;
    }
    if let Some((_, existing)) = directories.iter_mut().find(|(value, _)| value == path) {
        if existing.is_empty() {
            existing.clear();
            existing.push_str(hint);
        }
    } else {
        directories.push((path.to_owned(), hint.to_owned()));
    }
}
