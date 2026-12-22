//! Local slash-command dispatch and catalog picker actions.

use viz_app::{
    EnvId, FleetState, ThreadKey,
    commands::{LocalCommand, ParsedCommand},
    protocol::{
        HarnessInfo, HarnessOption, HarnessProbeState, Knowledge, OptionValue, Patch,
        ThreadSettings, ThreadStatus, ThreadSummary,
    },
};

use super::{App, LaunchOrigin, connected};
use crate::{
    Effect,
    attach::AttachmentMeta,
    dialog::{Dialog, SelectDialog},
    pickers::{
        DraftTarget, NewThreadSettings, PickerAction, attachment_picker_items, effective_harness,
        effective_model, harness_picker_items, model_picker_items, option_choice_items,
        option_picker_items, thinking_choices, thinking_picker_items,
    },
};

struct TargetSnapshot {
    harness: Option<String>,
    settings: ThreadSettings,
    live_options: Vec<HarnessOption>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingThreadUpdate {
    pub(crate) harness: Patch<String>,
    pub(crate) settings: ThreadSettings,
}

#[derive(Debug, Clone)]
pub struct PendingNewPrompt {
    pub env: EnvId,
    pub prompt: String,
    pub base: String,
    pub active: Option<ThreadKey>,
}

#[derive(Debug, Default)]
pub struct ThreadUpdateState {
    pub(crate) accepted: Option<ThreadSummary>,
    pub(crate) desired: Option<PendingThreadUpdate>,
    pub(crate) inflight: Option<PendingThreadUpdate>,
    pub(crate) baseline: Option<ThreadSummary>,
}

impl App {
    pub(crate) fn run_local_command(
        &mut self,
        parsed: ParsedCommand<'_>,
        fleet: &FleetState,
    ) -> Vec<Effect> {
        let args = parsed.args.to_owned();
        match parsed.command {
            LocalCommand::New => self.run_new_command(args.trim(), fleet),
            LocalCommand::Model => {
                let mut effects = self.restore_after_local_command();
                let target = self.current_target();
                effects.extend(self.open_model_picker(&target, fleet));
                effects
            }
            LocalCommand::Thinking => {
                let mut effects = self.restore_after_local_command();
                let target = self.current_target();
                effects.extend(self.open_thinking_picker(&target, fleet));
                effects
            }
            LocalCommand::Attach => {
                let mut effects = self.restore_after_local_command();
                let path = single_arg(&args);
                if path.is_empty() {
                    self.notice =
                        "attach: usage /attach <path> · relative to the thread working directory"
                            .into();
                    return effects;
                }
                let target = self.current_target();
                effects.push(Effect::AttachFile { target, path });
                effects
            }
            LocalCommand::Detach => {
                let mut effects = self.restore_after_local_command();
                let arg = single_arg(&args);
                effects.extend(self.detach_command(&arg));
                effects
            }
        }
    }

    fn run_new_command(&mut self, prompt: &str, fleet: &FleetState) -> Vec<Effect> {
        let mut effects = self.restore_after_local_command();
        let base = self.composer_text();
        if prompt.is_empty() {
            effects.extend(self.create_empty_thread(fleet));
            return effects;
        }
        if self.launching.is_some() {
            self.notice = "new thread launch already in progress".into();
            self.restore_new_prompt(prompt, &base);
            return effects;
        }
        if !connected(fleet, &self.env) {
            self.notice = format!("new thread: @{} is disconnected", self.env);
            self.restore_new_prompt(prompt, &base);
            return effects;
        }
        self.pending_new_prompt = Some(PendingNewPrompt {
            env: self.env.clone(),
            prompt: prompt.to_owned(),
            base,
            active: self.active().cloned(),
        });
        self.launching = Some(LaunchOrigin::NewThread);
        self.scroll = 0;
        effects.push(Effect::LaunchNew {
            env: self.env.clone(),
            prompt: prompt.to_owned(),
        });
        effects
    }

    fn restore_new_prompt(&mut self, prompt: &str, base: &str) {
        let text = format!("/new {prompt}");
        self.set_composer(&text, text.len());
        self.command_base = Some(base.to_owned());
        self.command_restore_on_esc = true;
        self.composer_touched = false;
        self.popup = None;
        self.dismissed_popup = None;
    }

    pub(crate) fn launched(
        &mut self,
        env: &EnvId,
        origin: LaunchOrigin,
        result: Result<ThreadKey, String>,
        fleet: &FleetState,
    ) -> Vec<Effect> {
        self.launching = None;
        match result {
            Ok(key) => {
                self.pending_new_prompt = None;
                let _cleared = self.new_settings.remove(env);
                self.open(&key, fleet)
            }
            Err(error) => {
                let mut effects = Vec::new();
                if let Some(pending) = self.pending_new_prompt.take() {
                    if pending.env == *env
                        && self.env == pending.env
                        && origin == LaunchOrigin::NewThread
                        && self.active() == pending.active.as_ref()
                        && self.composer_text() == pending.base
                        && self.persisted_text == pending.base
                    {
                        self.restore_new_prompt(&pending.prompt, &pending.base);
                        self.notice = format!("new thread: {error}");
                    } else {
                        effects.push(Effect::RecoverNewThreadDraft {
                            env: pending.env.clone(),
                            text: format!("/new {}", pending.prompt),
                        });
                        self.notice = format!(
                            "new thread: {error} — Launch failed — prompt saved in new-thread draft"
                        );
                    }
                } else {
                    self.notice = format!("new thread: {error}");
                }
                effects
            }
        }
    }

    pub(crate) fn settings_update_in_flight(&self, key: &ThreadKey) -> bool {
        self.thread_updates
            .get(key)
            .is_some_and(|state| state.inflight.is_some())
    }

    pub(super) fn detach_from_action(&mut self) -> Vec<Effect> {
        let target = self.current_target();
        if self.draft_attachments.is_empty() {
            self.notice = "detach: no pending attachments".into();
            return vec![];
        }
        if self.draft_attachments.len() == 1 {
            return vec![Effect::DetachAttachment { target, index: 0 }];
        }
        self.open_attachment_picker(&target);
        vec![]
    }

    fn detach_command(&mut self, arg: &str) -> Vec<Effect> {
        let target = self.current_target();
        if self.draft_attachments.is_empty() {
            self.notice = "detach: no pending attachments".into();
            return vec![];
        }
        if arg.is_empty() {
            if self.draft_attachments.len() == 1 {
                return vec![Effect::DetachAttachment { target, index: 0 }];
            }
            self.open_attachment_picker(&target);
            return vec![];
        }
        if let Some(index) = match_attachment(&self.draft_attachments, arg) {
            return vec![Effect::DetachAttachment { target, index }];
        }
        self.notice = format!("detach: no attachment matches {arg:?}");
        vec![]
    }

    fn open_attachment_picker(&mut self, target: &DraftTarget) {
        let items = attachment_picker_items(&self.draft_attachments, target);
        if items.is_empty() {
            self.notice = "detach: no pending attachments".into();
            return;
        }
        self.dialogs.push(Dialog::Catalog(SelectDialog::new(
            "Remove attachment",
            items,
        )));
    }

    fn target_snapshot(&self, target: &DraftTarget, fleet: &FleetState) -> TargetSnapshot {
        match target {
            DraftTarget::Thread(key) => {
                let summary = fleet
                    .thread(key)
                    .map(|view| view.detail().summary.clone())
                    .or_else(|| fleet.summary(key).cloned());
                let live_harness = summary.as_ref().and_then(|summary| summary.harness.clone());
                let (mut harness, mut settings) = summary.map_or_else(
                    || (None, ThreadSettings::default()),
                    |summary| (summary.harness, summary.settings),
                );
                if let Some(state) = self.thread_updates.get(key) {
                    if let Some(accepted) = &state.accepted {
                        harness.clone_from(&accepted.harness);
                        settings.clone_from(&accepted.settings);
                    }
                    if let Some(desired) = &state.desired {
                        harness = desired.harness.clone().apply(harness);
                        settings.clone_from(&desired.settings);
                    }
                }
                let mut live_options = fleet
                    .thread(key)
                    .map(|view| view.detail().available_options.clone())
                    .unwrap_or_default();
                if harness != live_harness {
                    live_options.clear();
                }
                TargetSnapshot {
                    harness,
                    settings,
                    live_options,
                }
            }
            DraftTarget::New(env) => {
                let pending = self.new_settings.get(env).cloned().unwrap_or_default();
                TargetSnapshot {
                    harness: pending.harness.clone(),
                    settings: pending.thread_settings(),
                    live_options: Vec::new(),
                }
            }
        }
    }

    fn env_harnesses<'a>(fleet: &'a FleetState, env: &EnvId) -> &'a [HarnessInfo] {
        fleet
            .env(env)
            .map_or(&[], |state| state.workspace.harnesses())
    }

    pub(super) fn open_harness_picker(
        &mut self,
        target: &DraftTarget,
        fleet: &FleetState,
    ) -> Vec<Effect> {
        let snapshot = self.target_snapshot(target, fleet);
        let harnesses = Self::env_harnesses(fleet, target.env());
        let items =
            harness_picker_items(harnesses, snapshot.harness.as_deref(), target, target.env());
        self.dialogs
            .push(Dialog::Catalog(SelectDialog::new("Choose harness", items)));
        vec![]
    }

    pub(super) fn open_model_picker(
        &mut self,
        target: &DraftTarget,
        fleet: &FleetState,
    ) -> Vec<Effect> {
        let snapshot = self.target_snapshot(target, fleet);
        let harnesses = Self::env_harnesses(fleet, target.env());
        let harness = effective_harness(harnesses, snapshot.harness.as_deref());
        let items = model_picker_items(harness, snapshot.settings.model.as_deref(), target);
        self.dialogs
            .push(Dialog::Catalog(SelectDialog::new("Choose model", items)));
        vec![]
    }

    pub(super) fn open_thinking_picker(
        &mut self,
        target: &DraftTarget,
        fleet: &FleetState,
    ) -> Vec<Effect> {
        let snapshot = self.target_snapshot(target, fleet);
        let harnesses = Self::env_harnesses(fleet, target.env());
        let harness = effective_harness(harnesses, snapshot.harness.as_deref());
        let model = effective_model(harness, snapshot.settings.model.as_deref());
        let items = thinking_picker_items(
            harness,
            model.as_deref(),
            snapshot.settings.thinking.as_deref(),
            &snapshot.live_options,
            target,
        );
        self.dialogs
            .push(Dialog::Catalog(SelectDialog::new("Thinking level", items)));
        vec![]
    }

    pub(super) fn open_options_picker(
        &mut self,
        target: &DraftTarget,
        fleet: &FleetState,
    ) -> Vec<Effect> {
        let snapshot = self.target_snapshot(target, fleet);
        let harnesses = Self::env_harnesses(fleet, target.env());
        let harness = effective_harness(harnesses, snapshot.harness.as_deref());
        let items = option_picker_items(
            harness,
            &snapshot.settings.options,
            &snapshot.live_options,
            target,
            target.env(),
        );
        self.dialogs
            .push(Dialog::Catalog(SelectDialog::new("Custom options", items)));
        vec![]
    }

    fn open_option_choices(
        &mut self,
        target: &DraftTarget,
        id: &str,
        fleet: &FleetState,
    ) -> Vec<Effect> {
        let snapshot = self.target_snapshot(target, fleet);
        let harnesses = Self::env_harnesses(fleet, target.env());
        let harness = effective_harness(harnesses, snapshot.harness.as_deref());
        let options = harness
            .filter(|info| !info.options.is_empty())
            .map_or(snapshot.live_options.as_slice(), |info| {
                info.options.as_slice()
            });
        let Some(option) = options.iter().find(|option| option.id == id).cloned() else {
            self.notice = format!("option {id:?} is not advertised by this harness");
            return vec![];
        };
        let current = snapshot.settings.options.get(id);
        let items = option_choice_items(&option, current, target);
        if items.is_empty() {
            self.notice = format!("option {id:?} has no selectable values");
            return vec![];
        }
        self.dialogs
            .push(Dialog::Catalog(SelectDialog::new("Option value", items)));
        vec![]
    }

    pub(crate) fn dispatch_picker_action(
        &mut self,
        action: PickerAction,
        fleet: &FleetState,
    ) -> Vec<Effect> {
        match action {
            PickerAction::RefreshCatalog { env } => {
                self.dialogs.pop();
                self.notice = format!("refreshing harness catalog · @{env}");
                vec![Effect::RefreshHarnesses { env }]
            }
            PickerAction::OpenHarnessPicker { target } => {
                self.dialogs.pop();
                self.open_harness_picker(&target, fleet)
            }
            PickerAction::OpenThinkingPicker { target } => {
                self.dialogs.pop();
                self.open_thinking_picker(&target, fleet)
            }
            PickerAction::OpenOptionsPicker { target } => {
                self.dialogs.pop();
                self.open_options_picker(&target, fleet)
            }
            PickerAction::OpenOptionChoices { target, id } => {
                self.open_option_choices(&target, &id, fleet)
            }
            PickerAction::ChooseHarness { target, harness } => {
                self.dialogs.pop();
                self.apply_harness(target, &harness, fleet)
            }
            PickerAction::ChooseModel { target, model } => {
                self.dialogs.pop();
                self.apply_model(target, model, fleet)
            }
            PickerAction::ChooseThinking { target, thinking } => {
                self.dialogs.pop();
                self.apply_thinking(target, thinking, fleet)
            }
            PickerAction::ChooseOption { target, id, value } => {
                self.dialogs.pop();
                self.apply_option(target, &id, value, fleet)
            }
            PickerAction::DetachAttachment { target, index } => {
                self.dialogs.pop();
                vec![Effect::DetachAttachment { target, index }]
            }
            PickerAction::Noop => {
                self.dialogs.pop();
                vec![]
            }
        }
    }

    fn apply_harness(
        &mut self,
        target: DraftTarget,
        harness: &str,
        fleet: &FleetState,
    ) -> Vec<Effect> {
        let harnesses = Self::env_harnesses(fleet, target.env());
        let Some(info) = harnesses.iter().find(|info| info.id == harness) else {
            self.notice = format!("unknown harness {harness:?}");
            return vec![];
        };
        match &info.probe_state {
            HarnessProbeState::NeedsAuth { message } => {
                self.notice = format!("harness {harness} needs authentication: {}", message.trim());
                return vec![];
            }
            HarnessProbeState::Unavailable { message } => {
                self.notice = format!("harness {harness} is unavailable: {}", message.trim());
                return vec![];
            }
            HarnessProbeState::Unprobed
            | HarnessProbeState::Probing
            | HarnessProbeState::Ready
            | HarnessProbeState::Stale { .. } => {}
        }
        let snapshot = self.target_snapshot(&target, fleet);
        let current =
            effective_harness(harnesses, snapshot.harness.as_deref()).map(|info| info.id.as_str());
        if current == Some(harness) {
            return vec![];
        }
        match target {
            DraftTarget::Thread(key) => {
                if thread_busy(fleet, &key) {
                    self.notice = "cannot switch harness while the thread is active".into();
                    return vec![];
                }
                self.submit_thread_update(
                    &key,
                    PendingThreadUpdate {
                        harness: Patch::Set(harness.to_owned()),
                        settings: ThreadSettings::default(),
                    },
                    fleet,
                )
            }
            DraftTarget::New(env) => {
                let pending = self.new_settings.entry(env).or_default();
                pending.harness = Some(harness.to_owned());
                pending.model = None;
                pending.thinking = None;
                pending.options.clear();
                vec![]
            }
        }
    }

    fn apply_model(
        &mut self,
        target: DraftTarget,
        model: Option<String>,
        fleet: &FleetState,
    ) -> Vec<Effect> {
        let snapshot = self.target_snapshot(&target, fleet);
        let harnesses = Self::env_harnesses(fleet, target.env());
        let harness = effective_harness(harnesses, snapshot.harness.as_deref());
        let mut settings = snapshot.settings.clone();
        settings.model = model;
        let effective = effective_model(harness, settings.model.as_deref());
        let mut reset_thinking = false;
        if let Some(thinking) = settings.thinking.as_deref() {
            let knowledge = thinking_choices(harness, effective.as_deref(), &snapshot.live_options);
            let compatible = matches!(
                &knowledge,
                Knowledge::Known(choices)
                    if choices.iter().any(|choice| choice.value == thinking)
            );
            if !compatible {
                settings.thinking = None;
                reset_thinking = true;
            }
        }
        if reset_thinking {
            self.notice = "thinking reset for selected model".into();
        }
        if let DraftTarget::New(env) = target {
            let pending = self.new_settings.entry(env).or_default();
            pending.model = settings.model;
            pending.thinking = settings.thinking;
            return vec![];
        }
        if settings == snapshot.settings {
            return vec![];
        }
        let DraftTarget::Thread(key) = target else {
            return vec![];
        };
        self.submit_thread_update(
            &key,
            PendingThreadUpdate {
                harness: Patch::Unchanged,
                settings,
            },
            fleet,
        )
    }

    fn apply_thinking(
        &mut self,
        target: DraftTarget,
        thinking: Option<String>,
        fleet: &FleetState,
    ) -> Vec<Effect> {
        let snapshot = self.target_snapshot(&target, fleet);
        let mut settings = snapshot.settings.clone();
        settings.thinking = thinking;
        if let DraftTarget::New(env) = target {
            let pending = self.new_settings.entry(env).or_default();
            pending.thinking = settings.thinking;
            return vec![];
        }
        if settings == snapshot.settings {
            return vec![];
        }
        let DraftTarget::Thread(key) = target else {
            return vec![];
        };
        self.submit_thread_update(
            &key,
            PendingThreadUpdate {
                harness: Patch::Unchanged,
                settings,
            },
            fleet,
        )
    }

    fn apply_option(
        &mut self,
        target: DraftTarget,
        id: &str,
        value: OptionValue,
        fleet: &FleetState,
    ) -> Vec<Effect> {
        if let DraftTarget::New(env) = target {
            let pending = self.new_settings.entry(env).or_default();
            let _previous = pending.options.insert(id.to_owned(), value);
            return vec![];
        }
        let snapshot = self.target_snapshot(&target, fleet);
        let mut settings = snapshot.settings.clone();
        let _previous = settings.options.insert(id.to_owned(), value);
        if settings == snapshot.settings {
            return vec![];
        }
        let DraftTarget::Thread(key) = target else {
            return vec![];
        };
        self.submit_thread_update(
            &key,
            PendingThreadUpdate {
                harness: Patch::Unchanged,
                settings,
            },
            fleet,
        )
    }

    fn submit_thread_update(
        &mut self,
        key: &ThreadKey,
        mut request: PendingThreadUpdate,
        fleet: &FleetState,
    ) -> Vec<Effect> {
        let baseline = Self::summary(fleet, key);
        let state = self.thread_updates.entry(key.clone()).or_default();
        if state.baseline.is_none() {
            state.baseline = baseline;
        }
        if matches!(request.harness, Patch::Unchanged)
            && let Some(desired) = state.desired.as_ref()
            && !matches!(desired.harness, Patch::Unchanged)
        {
            request.harness.clone_from(&desired.harness);
        }
        if state.desired.as_ref() == Some(&request) {
            return vec![];
        }
        self.notice = "Applying settings…".into();
        state.desired = Some(request.clone());
        if state.inflight.is_some() {
            return vec![];
        }
        state.inflight = Some(request.clone());
        vec![Effect::UpdateThread {
            key: key.clone(),
            harness: request.harness,
            settings: request.settings,
        }]
    }

    pub(crate) fn thread_updated(
        &mut self,
        key: &ThreadKey,
        result: Result<ThreadSummary, String>,
    ) -> Vec<Effect> {
        match result {
            Ok(summary) => {
                self.notice = "settings updated".into();
                let Some(state) = self.thread_updates.get_mut(key) else {
                    return vec![];
                };
                state.accepted = Some(summary.clone());
                let _completed = state.inflight.take();
                let Some(desired) = state.desired.clone() else {
                    return vec![];
                };
                let next_harness = match &desired.harness {
                    Patch::Set(id) if summary.harness.as_deref() == Some(id.as_str()) => {
                        Patch::Unchanged
                    }
                    Patch::Set(_) | Patch::Unchanged | Patch::Clear => desired.harness.clone(),
                };
                let target_harness = next_harness.clone().apply(summary.harness.clone());
                if target_harness == summary.harness && desired.settings == summary.settings {
                    state.desired = None;
                    return vec![];
                }
                let next = PendingThreadUpdate {
                    harness: next_harness,
                    settings: desired.settings,
                };
                state.desired = Some(next.clone());
                state.inflight = Some(next.clone());
                self.notice = "Applying settings…".into();
                vec![Effect::UpdateThread {
                    key: key.clone(),
                    harness: next.harness,
                    settings: next.settings,
                }]
            }
            Err(error) => {
                let _removed = self.thread_updates.remove(key);
                self.notice = format!("update failed: {error}");
                vec![]
            }
        }
    }

    pub(crate) fn prune_thread_updates(&mut self, fleet: &FleetState) {
        self.thread_updates.retain(|key, state| {
            if state.inflight.is_some() || state.desired.is_some() {
                return true;
            }
            let Some(summary) = fleet
                .thread(key)
                .map(|view| &view.detail().summary)
                .or_else(|| fleet.summary(key))
            else {
                return false;
            };
            let Some(accepted) = state.accepted.as_ref() else {
                return false;
            };
            if accepted.harness == summary.harness && accepted.settings == summary.settings {
                return false;
            }
            state.baseline.as_ref().is_some_and(|baseline| {
                baseline.harness == summary.harness && baseline.settings == summary.settings
            })
        });
    }

    pub(crate) fn launch_settings(
        &self,
        env: &EnvId,
        fallback_harness: Option<String>,
    ) -> (Option<String>, ThreadSettings) {
        let pending = self.new_settings.get(env).cloned().unwrap_or_default();
        let harness = pending.harness.clone().or(fallback_harness);
        (harness, pending.thread_settings())
    }

    pub(crate) fn pending_new_settings(&self, env: &EnvId) -> NewThreadSettings {
        self.new_settings.get(env).cloned().unwrap_or_default()
    }
}

fn single_arg(args: &str) -> String {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Some(parts) = shlex::split(trimmed)
        && parts.len() == 1
        && let Some(part) = parts.into_iter().next()
    {
        return part;
    }
    trimmed.to_owned()
}

fn match_attachment(attachments: &[AttachmentMeta], arg: &str) -> Option<usize> {
    if let Some(index) = attachments
        .iter()
        .position(|attachment| attachment.name == arg)
        .or_else(|| {
            attachments
                .iter()
                .position(|attachment| attachment.name.eq_ignore_ascii_case(arg))
        })
    {
        return Some(index);
    }
    let number: usize = arg.trim_start_matches('#').parse().ok()?;
    if (1..=attachments.len()).contains(&number) {
        Some(number.saturating_sub(1))
    } else if number < attachments.len() {
        Some(number)
    } else {
        None
    }
}

fn thread_busy(fleet: &FleetState, key: &ThreadKey) -> bool {
    let status = fleet
        .thread(key)
        .map(|view| view.detail().summary.status)
        .or_else(|| fleet.summary(key).map(|summary| summary.status));
    status.is_some_and(|status| {
        matches!(
            status,
            ThreadStatus::Working | ThreadStatus::Steering | ThreadStatus::WaitingQuestion
        )
    }) || fleet
        .thread(key)
        .is_some_and(|view| view.detail().running_turn.is_some())
}
