//! Local slash-command dispatch and catalog picker actions.

use viz_app::{
    EnvId, FleetState, ThreadKey,
    commands::{LocalCommand, ParsedCommand},
    protocol::{
        HarnessInfo, HarnessOption, HarnessProbeState, Knowledge, OptionValue, Patch,
        ThreadSettings, ThreadStatus,
    },
};

use super::{App, LaunchOrigin, connected};
use crate::{
    Effect,
    attach::AttachmentMeta,
    dialog::{Dialog, SelectDialog, TextDialog},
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
                self.restore_persisted_composer();
                let target = self.current_target();
                self.open_model_picker(&target, fleet)
            }
            LocalCommand::Thinking => {
                self.restore_persisted_composer();
                let target = self.current_target();
                self.open_thinking_picker(&target, fleet)
            }
            LocalCommand::Attach => {
                self.restore_persisted_composer();
                let path = single_arg(&args);
                if path.is_empty() {
                    self.notice =
                        "attach: usage /attach <path> · relative to the thread working directory"
                            .into();
                    return vec![];
                }
                let target = self.current_target();
                vec![Effect::AttachFile { target, path }]
            }
            LocalCommand::Detach => {
                self.restore_persisted_composer();
                let arg = single_arg(&args);
                self.detach_command(&arg)
            }
        }
    }

    fn run_new_command(&mut self, prompt: &str, fleet: &FleetState) -> Vec<Effect> {
        self.set_composer("", 0);
        self.popup = None;
        self.dismissed_popup = None;
        if prompt.is_empty() {
            return self.create_empty_thread(fleet);
        }
        if self.launching.is_some() {
            self.notice = "new thread launch already in progress".into();
            return vec![];
        }
        if !connected(fleet, &self.env) {
            self.notice = format!("new thread: @{} is disconnected", self.env);
            return vec![];
        }
        self.launching = Some(LaunchOrigin::NewThread);
        self.scroll = 0;
        vec![Effect::LaunchNew {
            env: self.env.clone(),
            prompt: prompt.to_owned(),
        }]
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
                let (harness, settings) = summary.map_or_else(
                    || (None, ThreadSettings::default()),
                    |summary| (summary.harness, summary.settings),
                );
                let live_options = fleet
                    .thread(key)
                    .map(|view| view.detail().available_options.clone())
                    .unwrap_or_default();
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

    fn open_text_option(
        &mut self,
        target: &DraftTarget,
        id: &str,
        fleet: &FleetState,
    ) -> Vec<Effect> {
        let snapshot = self.target_snapshot(target, fleet);
        let harnesses = Self::env_harnesses(fleet, target.env());
        let harness = effective_harness(harnesses, snapshot.harness.as_deref());
        let name = harness
            .and_then(|info| info.options.iter().find(|option| option.id == id))
            .map_or_else(|| id.to_owned(), |option| option.name.clone());
        self.dialogs.push(Dialog::Text(TextDialog::new(
            target.clone(),
            id.to_owned(),
            &name,
        )));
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
            PickerAction::OpenTextOption { target, id } => {
                self.open_text_option(&target, &id, fleet)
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
        match target {
            DraftTarget::Thread(key) => {
                let snapshot = self.target_snapshot(&DraftTarget::Thread(key.clone()), fleet);
                if snapshot.harness.as_deref() == Some(harness) {
                    return vec![];
                }
                if thread_busy(fleet, &key) {
                    self.notice = "cannot switch harness while the thread is active".into();
                    return vec![];
                }
                vec![Effect::UpdateThread {
                    key,
                    harness: Patch::Set(harness.to_owned()),
                    settings: ThreadSettings::default(),
                }]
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
        vec![Effect::UpdateThread {
            key,
            harness: Patch::Unchanged,
            settings,
        }]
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
        vec![Effect::UpdateThread {
            key,
            harness: Patch::Unchanged,
            settings,
        }]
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
        vec![Effect::UpdateThread {
            key,
            harness: Patch::Unchanged,
            settings,
        }]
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
