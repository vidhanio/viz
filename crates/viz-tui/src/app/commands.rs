//! Local slash-command dispatch and catalog picker actions.

use viz_app::{
    DraftTarget, EnvId, FleetState, ThreadKey,
    commands::{LocalCommand, ParsedCommand},
    protocol::{
        HarnessInfo, HarnessOption, Knowledge, OptionValue, Patch, ThreadSettings, ThreadStatus,
        ThreadSummary,
    },
};

use super::{App, LaunchOrigin, connected};
use crate::{
    Effect,
    attach::AttachmentMeta,
    dialog::{Dialog, SelectDialog, Status},
    pickers::{
        CatalogDialog, CatalogKind, NewThreadSettings, PickerAction, attachment_picker_items,
        effective_harness, effective_model, harness_name, harness_problem, model_name,
        model_picker_items, next_thinking, option_choice_items, option_picker_items,
        thinking_choices, thinking_picker_items,
    },
};

/// Settings a draft target will run with, including updates still on their way.
struct TargetSnapshot {
    harness: Option<String>,
    settings: ThreadSettings,
    live_options: Vec<HarnessOption>,
}

impl TargetSnapshot {
    fn harness<'a>(&self, harnesses: &'a [HarnessInfo]) -> Option<&'a HarnessInfo> {
        effective_harness(harnesses, self.harness.as_deref())
    }

    fn options<'a>(&'a self, harness: Option<&'a HarnessInfo>) -> &'a [HarnessOption] {
        harness
            .filter(|info| !info.options.is_empty())
            .map_or(&self.live_options, |info| &info.options)
    }
}

/// The model line shown under the prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelLine {
    pub model: String,
    pub harness: String,
    pub thinking: Option<String>,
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
                effects.extend(self.open_catalog(CatalogKind::Models(target), fleet));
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
                    self.notice = "/attach needs a path".into();
                    return effects;
                }
                let target = self.current_target();
                effects.push(Effect::AttachFile { target, path });
                effects
            }
            LocalCommand::Detach => {
                let mut effects = self.restore_after_local_command();
                let arg = single_arg(&args);
                effects.extend(self.detach_command(&arg, fleet));
                effects
            }
        }
    }

    fn run_new_command(&mut self, prompt: &str, fleet: &FleetState) -> Vec<Effect> {
        let mut effects = self.restore_after_local_command();
        let base = self.composer_text();
        if prompt.is_empty() {
            effects.extend(self.go_home(fleet));
            return effects;
        }
        if self.launching.is_some() {
            self.notice = "Already starting a thread".into();
            self.restore_new_prompt(prompt, &base);
            return effects;
        }
        if !connected(fleet, &self.env) {
            self.notice = format!("@{} is offline", self.env);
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
                        self.notice = format!("Couldn't start thread: {error}");
                    } else {
                        effects.push(Effect::RecoverNewThreadDraft {
                            env: pending.env.clone(),
                            text: format!("/new {}", pending.prompt),
                        });
                        self.notice =
                            format!("Couldn't start thread: {error}. Your prompt was kept.");
                    }
                } else {
                    self.notice = format!("Couldn't start thread: {error}");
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

    /// Leaves the open threads behind for an empty prompt that continues in the
    /// same directory with the same model.
    pub(crate) fn go_home(&mut self, fleet: &FleetState) -> Vec<Effect> {
        let Some(key) = self.active().cloned() else {
            return vec![];
        };
        if let Some(summary) = Self::summary(fleet, &key) {
            let snapshot = self.target_snapshot(&DraftTarget::Thread(key.clone()), fleet);
            self.new_cwds.insert(key.env.clone(), summary.cwd);
            self.new_settings.insert(
                key.env.clone(),
                NewThreadSettings {
                    harness: snapshot.harness,
                    model: snapshot.settings.model,
                    thinking: snapshot.settings.thinking,
                    options: snapshot.settings.options,
                },
            );
        }
        self.tabs.deactivate();
        self.switched(Some(&key), fleet)
    }

    /// Where a new thread in the current environment starts, if known.
    pub(crate) fn new_thread_cwd(&self, fleet: &FleetState) -> &str {
        match self.new_cwds.get(&self.env) {
            Some(cwd) => cwd,
            None if fleet.env(&self.env).is_some_and(|env| env.local) => &self.default_cwd,
            None => "",
        }
    }

    pub(super) fn detach_from_action(&mut self, fleet: &FleetState) -> Vec<Effect> {
        let target = self.current_target();
        if self.draft_attachments.is_empty() {
            self.notice = "No attachments".into();
            return vec![];
        }
        if self.draft_attachments.len() == 1 {
            return vec![Effect::DetachAttachment { target, index: 0 }];
        }
        self.open_catalog(CatalogKind::Attachments(target), fleet)
    }

    fn detach_command(&mut self, arg: &str, fleet: &FleetState) -> Vec<Effect> {
        let target = self.current_target();
        if self.draft_attachments.is_empty() {
            self.notice = "No attachments".into();
            return vec![];
        }
        if arg.is_empty() {
            if self.draft_attachments.len() == 1 {
                return vec![Effect::DetachAttachment { target, index: 0 }];
            }
            return self.open_catalog(CatalogKind::Attachments(target), fleet);
        }
        if let Some(index) = match_attachment(&self.draft_attachments, arg) {
            return vec![Effect::DetachAttachment { target, index }];
        }
        self.notice = format!("No attachment matches {arg:?}");
        vec![]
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

    /// Model, harness, and thinking level `target` will run with.
    pub(crate) fn model_line(&self, target: &DraftTarget, fleet: &FleetState) -> Option<ModelLine> {
        let snapshot = self.target_snapshot(target, fleet);
        let harness = snapshot.harness(Self::env_harnesses(fleet, target.env()));
        let harness_label = harness
            .map(|info| harness_name(info).to_owned())
            .or_else(|| snapshot.harness.clone())?;
        let model = effective_model(harness, snapshot.settings.model.as_deref())
            .map(|model| model_name(harness, &model));
        Some(ModelLine {
            model: model.unwrap_or_else(|| "Default model".into()),
            harness: harness_label,
            thinking: snapshot.settings.thinking,
        })
    }

    /// Projects one catalog dialog from the live catalog.
    fn catalog_select(&self, kind: &CatalogKind, fleet: &FleetState) -> SelectDialog<PickerAction> {
        let target = kind.target();
        let snapshot = self.target_snapshot(target, fleet);
        let harnesses = Self::env_harnesses(fleet, target.env());
        let harness = snapshot.harness(harnesses);
        let settings = &snapshot.settings;
        match kind {
            CatalogKind::Models(target) => {
                let items =
                    model_picker_items(harnesses, harness, settings.model.as_deref(), target);
                let status = items.is_empty().then_some(Status::Empty("No harnesses"));
                SelectDialog::new("Switch model", items).with_status(status)
            }
            CatalogKind::Thinking { target, failure } => {
                let model = effective_model(harness, settings.model.as_deref());
                let (items, status) =
                    match thinking_choices(harness, model.as_deref(), &snapshot.live_options) {
                        Knowledge::Known(choices) => (
                            thinking_picker_items(&choices, settings.thinking.as_deref(), target),
                            None,
                        ),
                        Knowledge::Unsupported => {
                            (Vec::new(), Some(Status::Empty("No thinking levels")))
                        }
                        Knowledge::Unknown => (
                            Vec::new(),
                            Some(failure.clone().map_or(Status::Loading, Status::Error)),
                        ),
                    };
                SelectDialog::new("Thinking level", items).with_status(status)
            }
            CatalogKind::Options(target) => {
                let items =
                    option_picker_items(snapshot.options(harness), &settings.options, target);
                let status = items.is_empty().then_some(Status::Empty("No options"));
                SelectDialog::new("Model options", items).with_status(status)
            }
            CatalogKind::OptionChoices { target, id } => {
                let items = snapshot
                    .options(harness)
                    .iter()
                    .find(|option| &option.id == id)
                    .map(|option| option_choice_items(option, settings.options.get(id), target))
                    .unwrap_or_default();
                let status = items.is_empty().then_some(Status::Empty("No values"));
                SelectDialog::new("Model options", items).with_status(status)
            }
            CatalogKind::Attachments(target) => SelectDialog::new(
                "Remove attachment",
                attachment_picker_items(&self.draft_attachments, target),
            ),
        }
    }

    pub(super) fn open_catalog(&mut self, kind: CatalogKind, fleet: &FleetState) -> Vec<Effect> {
        self.popup = None;
        let select = self.catalog_select(&kind, fleet);
        self.dialogs
            .push(Dialog::Catalog(CatalogDialog { kind, select }));
        vec![]
    }

    /// Re-projects the open catalog dialog so late results appear in place.
    pub(super) fn refresh_catalog_dialog(&mut self, fleet: &FleetState) {
        let Some(Dialog::Catalog(dialog)) = self.dialogs.top() else {
            return;
        };
        let kind = dialog.kind.clone();
        let next = self.catalog_select(&kind, fleet);
        if let Some(Dialog::Catalog(dialog)) = self.dialogs.current() {
            dialog.select.refresh(next);
        }
    }

    /// What is known about the levels of the model `target` will run with,
    /// and the request that learns them when nothing is.
    fn thinking_knowledge(
        &self,
        target: &DraftTarget,
        fleet: &FleetState,
    ) -> (Knowledge<Vec<viz_app::protocol::OptionChoice>>, Vec<Effect>) {
        let snapshot = self.target_snapshot(target, fleet);
        let harness = snapshot.harness(Self::env_harnesses(fleet, target.env()));
        let model = effective_model(harness, snapshot.settings.model.as_deref());
        let knowledge = thinking_choices(harness, model.as_deref(), &snapshot.live_options);
        let effects = match (&knowledge, harness, model) {
            (Knowledge::Unknown, Some(harness), Some(model)) => vec![Effect::DiscoverThinking {
                env: target.env().clone(),
                harness: harness.id.clone(),
                model,
            }],
            _ => Vec::new(),
        };
        (knowledge, effects)
    }

    pub(super) fn open_thinking_picker(
        &mut self,
        target: &DraftTarget,
        fleet: &FleetState,
    ) -> Vec<Effect> {
        let (_knowledge, mut effects) = self.thinking_knowledge(target, fleet);
        let kind = CatalogKind::Thinking {
            target: target.clone(),
            failure: None,
        };
        effects.extend(self.open_catalog(kind, fleet));
        effects
    }

    /// Steps to the next level, or asks for the levels when they are unknown.
    pub(super) fn cycle_thinking(&mut self, fleet: &FleetState) -> Vec<Effect> {
        let target = self.current_target();
        match self.thinking_knowledge(&target, fleet).0 {
            Knowledge::Known(choices) => {
                let current = self.target_snapshot(&target, fleet).settings.thinking;
                let next = next_thinking(&choices, current.as_deref());
                self.apply_thinking(&target, next, fleet)
            }
            Knowledge::Unsupported => {
                self.notice = "No thinking levels for this model".into();
                vec![]
            }
            Knowledge::Unknown => self.open_thinking_picker(&target, fleet),
        }
    }

    pub(super) fn thinking_discovered(
        &mut self,
        env: &EnvId,
        harness: &str,
        model: &str,
        result: Result<(), String>,
        fleet: &FleetState,
    ) {
        let Err(error) = result else {
            return;
        };
        let Some(Dialog::Catalog(CatalogDialog {
            kind: CatalogKind::Thinking { target, .. },
            ..
        })) = self.dialogs.top()
        else {
            return;
        };
        let snapshot = self.target_snapshot(target, fleet);
        let info = snapshot.harness(Self::env_harnesses(fleet, target.env()));
        let still_wanted = target.env() == env
            && info.is_some_and(|info| info.id == harness)
            && effective_model(info, snapshot.settings.model.as_deref()).as_deref() == Some(model);
        if still_wanted
            && let Some(Dialog::Catalog(CatalogDialog {
                kind: CatalogKind::Thinking { failure, .. },
                ..
            })) = self.dialogs.current()
        {
            *failure = Some(error);
            self.refresh_catalog_dialog(fleet);
        }
    }

    pub(crate) fn dispatch_picker_action(
        &mut self,
        action: PickerAction,
        fleet: &FleetState,
    ) -> Vec<Effect> {
        match action {
            PickerAction::RefreshCatalog { env } => vec![Effect::RefreshHarnesses { env }],
            PickerAction::OpenOptionChoices { target, id } => {
                self.open_catalog(CatalogKind::OptionChoices { target, id }, fleet)
            }
            PickerAction::ChooseModel {
                target,
                harness,
                model,
            } => {
                self.dialogs.pop();
                self.choose_model(&target, &harness, model, fleet)
            }
            PickerAction::ChooseThinking { target, thinking } => {
                self.dialogs.pop();
                self.apply_thinking(&target, thinking, fleet)
            }
            PickerAction::ChooseOption { target, id, value } => {
                self.dialogs.pop();
                self.apply_option(&target, &id, value, fleet)
            }
            PickerAction::DetachAttachment { target, index } => {
                self.dialogs.pop();
                vec![Effect::DetachAttachment { target, index }]
            }
        }
    }

    /// Applies a model, moving to its harness when it belongs to another one,
    /// and learns or offers its thinking levels next.
    fn choose_model(
        &mut self,
        target: &DraftTarget,
        harness: &str,
        model: Option<String>,
        fleet: &FleetState,
    ) -> Vec<Effect> {
        let harnesses = Self::env_harnesses(fleet, target.env());
        let Some(info) = harnesses.iter().find(|info| info.id == harness) else {
            self.notice = format!("{harness} is gone");
            return vec![];
        };
        if let Some(problem) = harness_problem(&info.probe_state) {
            self.notice = format!("{}: {problem}", harness_name(info));
            return vec![];
        }
        let snapshot = self.target_snapshot(target, fleet);
        let switching = snapshot.harness(harnesses).map(|info| info.id.as_str()) != Some(harness);
        if switching
            && let DraftTarget::Thread(key) = target
            && thread_busy(fleet, key)
        {
            self.notice = "Can't switch harness while it's working".into();
            return vec![];
        }
        let settings = if switching {
            ThreadSettings {
                model,
                ..ThreadSettings::default()
            }
        } else {
            let mut settings = snapshot.settings.clone();
            settings.model = model;
            let effective = effective_model(Some(info), settings.model.as_deref());
            let levels = thinking_choices(Some(info), effective.as_deref(), &snapshot.live_options);
            settings.thinking = settings.thinking.filter(|thinking| {
                matches!(&levels, Knowledge::Known(choices)
                    if choices.iter().any(|choice| &choice.value == thinking))
            });
            settings
        };
        let mut effects = self.apply_settings(
            target,
            if switching {
                Patch::Set(harness.to_owned())
            } else {
                Patch::Unchanged
            },
            settings,
            fleet,
        );
        let (knowledge, discover) = self.thinking_knowledge(target, fleet);
        effects.extend(discover);
        if matches!(&knowledge, Knowledge::Known(choices) if !choices.is_empty()) {
            effects.extend(self.open_thinking_picker(target, fleet));
        }
        effects
    }

    /// Records settings for the next thread, or sends them to an existing one.
    fn apply_settings(
        &mut self,
        target: &DraftTarget,
        harness: Patch<String>,
        settings: ThreadSettings,
        fleet: &FleetState,
    ) -> Vec<Effect> {
        match target {
            DraftTarget::New(env) => {
                // A model only means something on its harness, so pin both.
                let current = self
                    .target_snapshot(target, fleet)
                    .harness(Self::env_harnesses(fleet, env))
                    .map(|info| info.id.clone());
                let pending = self.new_settings.entry(env.clone()).or_default();
                pending.harness = harness.apply(current);
                pending.model = settings.model;
                pending.thinking = settings.thinking;
                pending.options = settings.options;
                vec![]
            }
            DraftTarget::Thread(key) => {
                if matches!(harness, Patch::Unchanged)
                    && settings == self.target_snapshot(target, fleet).settings
                {
                    return vec![];
                }
                self.submit_thread_update(key, PendingThreadUpdate { harness, settings }, fleet)
            }
        }
    }

    fn apply_thinking(
        &mut self,
        target: &DraftTarget,
        thinking: Option<String>,
        fleet: &FleetState,
    ) -> Vec<Effect> {
        let settings = ThreadSettings {
            thinking,
            ..self.target_snapshot(target, fleet).settings
        };
        self.apply_settings(target, Patch::Unchanged, settings, fleet)
    }

    fn apply_option(
        &mut self,
        target: &DraftTarget,
        id: &str,
        value: OptionValue,
        fleet: &FleetState,
    ) -> Vec<Effect> {
        let mut settings = self.target_snapshot(target, fleet).settings;
        let _previous = settings.options.insert(id.to_owned(), value);
        self.apply_settings(target, Patch::Unchanged, settings, fleet)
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
                    return self.send_queued(key);
                }
                let next = PendingThreadUpdate {
                    harness: next_harness,
                    settings: desired.settings,
                };
                state.desired = Some(next.clone());
                state.inflight = Some(next.clone());
                vec![Effect::UpdateThread {
                    key: key.clone(),
                    harness: next.harness,
                    settings: next.settings,
                }]
            }
            Err(error) => {
                let _removed = self.thread_updates.remove(key);
                self.queued_sends.remove(key);
                self.notice = format!("Couldn't change settings: {error}");
                vec![]
            }
        }
    }

    /// Sends the prompt that was entered while settings were being applied.
    fn send_queued(&mut self, key: &ThreadKey) -> Vec<Effect> {
        if !self.queued_sends.remove(key) {
            return vec![];
        }
        self.in_flight.insert(key.clone());
        vec![Effect::Send(key.clone())]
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
