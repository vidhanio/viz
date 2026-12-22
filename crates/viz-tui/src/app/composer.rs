//! Composer text/caret helpers, inline slash and `@` popup acceptance, paste
//! routing, and prompt submission.

use crossterm::event::{KeyCode as Code, KeyEvent, KeyModifiers as Mods};
use viz_app::{
    FleetState,
    commands::{self, suggest_commands},
    protocol::FileEntry,
};

use super::{App, Focus, LaunchOrigin, connected};
use crate::{
    Effect,
    dialog::{Dialog, single_line},
    popup::{InlinePopup, harness_commands},
};

/// Whether `text` is an in-progress local slash command rather than a prompt.
pub(super) fn is_local_command_draft(text: &str) -> bool {
    let Some(rest) = text.strip_prefix('/') else {
        return false;
    };
    if rest.contains(['\n', '\r']) {
        return false;
    }
    if rest.split_once(char::is_whitespace).is_some() {
        return commands::parse(text).is_some();
    }
    commands::LOCAL_COMMANDS
        .iter()
        .any(|spec| spec.matches_prefix(rest))
}

impl App {
    pub(crate) fn composer_text(&self) -> String {
        self.composer.lines().join("\n")
    }

    pub(crate) fn composer_caret(&self) -> usize {
        let (row, column) = self.composer.cursor();
        let mut offset = 0_usize;
        for (index, line) in self.composer.lines().iter().enumerate() {
            if index == row {
                offset = offset.saturating_add(
                    line.char_indices()
                        .nth(column)
                        .map_or(line.len(), |(byte, _)| byte),
                );
                break;
            }
            offset = offset.saturating_add(line.len()).saturating_add(1);
        }
        offset.min(self.composer_text().len())
    }

    pub(crate) fn set_composer(&mut self, text: &str, caret: usize) {
        let mut caret = caret.min(text.len());
        while caret > 0 && !text.is_char_boundary(caret) {
            caret = caret.saturating_sub(1);
        }
        let before = text.get(..caret).unwrap_or_default();
        let row = before.matches('\n').count();
        let column = before
            .rsplit('\n')
            .next()
            .unwrap_or_default()
            .chars()
            .count();
        let lines = text.split('\n').map(ToOwned::to_owned).collect::<Vec<_>>();
        self.composer.set_lines(lines, (row, column));
    }

    pub(crate) fn restore_after_local_command(&mut self) -> Vec<Effect> {
        let text = self
            .command_base
            .take()
            .unwrap_or_else(|| self.persisted_text.clone());
        let mut effects = Vec::new();
        if self.persisted_text != text {
            self.persisted_text.clone_from(&text);
            effects.push(Effect::Save(text.clone()));
        }
        let end = text.len();
        self.set_composer(&text, end);
        self.command_restore_on_esc = false;
        self.composer_touched = false;
        self.popup = None;
        self.dismissed_popup = None;
        effects
    }

    fn should_skip_save(text: &str) -> bool {
        !text.contains(['\n', '\r']) && commands::parse(text).is_some()
    }

    pub(crate) fn save(&mut self) -> Vec<Effect> {
        let text = self.composer_text();
        if text.is_empty() && self.command_base.is_some() {
            return self.restore_after_local_command();
        }
        let slash_single = text.starts_with('/') && !text.contains(['\n', '\r']);
        if !slash_single {
            self.command_base = None;
            self.command_restore_on_esc = false;
        } else if self.command_base.is_none() {
            self.command_restore_on_esc = !self.persisted_text.is_empty();
            self.command_base = Some(self.persisted_text.clone());
        }
        let transient_command = self.command_base.is_some()
            && (Self::should_skip_save(&text) || is_local_command_draft(&text));
        if transient_command || self.persisted_text == text {
            return vec![];
        }
        self.persisted_text.clone_from(&text);
        vec![Effect::Save(text)]
    }

    pub(crate) fn composing_local_command(&self) -> bool {
        self.command_base.is_some() && is_local_command_draft(&self.composer_text())
    }

    pub(crate) fn composer_changed(&mut self, fleet: &FleetState) -> Vec<Effect> {
        self.composer_touched = true;
        let mut effects = self.save();
        self.sync_completion(fleet, &mut effects);
        effects
    }

    pub(crate) fn sync_completion(&mut self, fleet: &FleetState, effects: &mut Vec<Effect>) {
        let text = self.composer_text();
        let caret = self.composer_caret();
        let active = self.active().cloned();
        let env = active
            .as_ref()
            .map_or_else(|| self.env.clone(), |key| key.env.clone());
        let new_harness = active
            .is_none()
            .then(|| {
                self.new_settings
                    .get(&env)
                    .and_then(|settings| settings.harness.clone())
            })
            .flatten();
        let commands = harness_commands(fleet, active.as_ref(), &env, new_harness.as_deref());
        let current = self.popup.take();
        let (next, sync) = crate::popup::sync_popup(
            current,
            self.dismissed_popup.as_ref(),
            &text,
            caret,
            fleet,
            active.as_ref(),
            &env,
            &self.default_cwd,
            &commands,
            &mut self.mention_request_next,
        );
        if next.is_some() {
            self.dismissed_popup = None;
        }
        self.popup = next;
        effects.extend(sync.effects);
    }

    pub(crate) fn rebuild_popup(&mut self, fleet: &FleetState) {
        if self.popup.is_none() {
            return;
        }
        let text = self.composer_text();
        let active = self.active().cloned();
        let env = active
            .as_ref()
            .map_or_else(|| self.env.clone(), |key| key.env.clone());
        let new_harness = active
            .is_none()
            .then(|| {
                self.new_settings
                    .get(&env)
                    .and_then(|settings| settings.harness.clone())
            })
            .flatten();
        let commands = harness_commands(fleet, active.as_ref(), &env, new_harness.as_deref());
        let mut clear = false;
        match self.popup.as_mut() {
            Some(InlinePopup::Slash(slash)) => {
                if let Some(items) = suggest_commands(&text, &commands)
                    && !items.is_empty()
                {
                    slash.replace(items);
                } else {
                    clear = true;
                }
            }
            Some(InlinePopup::Mention(mention)) => mention.rebuild(fleet),
            None => {}
        }
        if clear {
            self.popup = None;
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "browse completion carries request identity, query, result, and fleet state"
    )]
    pub(crate) fn mention_files_loaded(
        &mut self,
        request_id: u64,
        env: &viz_app::EnvId,
        root: &str,
        query: &str,
        result: Result<Vec<FileEntry>, String>,
        fleet: &FleetState,
    ) {
        let mut error = None;
        if let Some(InlinePopup::Mention(popup)) = self.popup.as_mut()
            && popup.request_id() == request_id
            && popup.env() == env
            && popup.root() == root
            && popup.query() == query
        {
            match result {
                Ok(files) => popup.set_files(files, fleet),
                Err(message) => {
                    popup.set_files(Vec::new(), fleet);
                    error = Some(message);
                }
            }
        }
        if let Some(message) = error {
            self.notice = format!("mention: {message}");
        }
    }

    pub(crate) fn popup_key(&mut self, key: KeyEvent, fleet: &FleetState) -> Option<Vec<Effect>> {
        let popup = self.popup.as_ref()?;
        let selectable = match popup {
            InlinePopup::Slash(slash) => !slash.items().is_empty(),
            InlinePopup::Mention(mention) => !mention.items().is_empty(),
        };
        if !selectable && (key.code != Code::Esc || key.modifiers != Mods::NONE) {
            return None;
        }
        if key.code == Code::Esc && key.modifiers == Mods::NONE {
            self.dismiss_popup();
            return Some(vec![]);
        }
        if (key.code == Code::Up && key.modifiers == Mods::NONE)
            || (key.code == Code::Char('p') && key.modifiers == Mods::CONTROL)
        {
            if let Some(popup) = self.popup.as_mut() {
                popup.move_selection(false);
            }
            return Some(vec![]);
        }
        if (key.code == Code::Down && key.modifiers == Mods::NONE)
            || (key.code == Code::Char('n') && key.modifiers == Mods::CONTROL)
        {
            if let Some(popup) = self.popup.as_mut() {
                popup.move_selection(true);
            }
            return Some(vec![]);
        }
        let accept_tab = key.code == Code::Tab && key.modifiers == Mods::NONE;
        let accept_enter = key.code == Code::Enter && key.modifiers == Mods::NONE;
        if !accept_tab && !accept_enter {
            return None;
        }
        match self.popup.clone()? {
            InlinePopup::Slash(slash) => {
                if accept_enter {
                    let text = self.composer_text();
                    if let Some(item) = slash.selected_item()
                        && text.trim().eq_ignore_ascii_case(&item.label)
                    {
                        self.popup = None;
                        self.dismissed_popup = None;
                        return Some(self.submit(fleet));
                    }
                }
                Some(self.accept_slash_completion(fleet))
            }
            InlinePopup::Mention(_) => Some(self.accept_mention_completion(fleet)),
        }
    }

    fn dismiss_popup(&mut self) {
        let text = self.composer_text();
        if let Some(popup) = self.popup.take() {
            self.dismissed_popup = Some(popup.key(&text));
        }
    }

    fn accept_slash_completion(&mut self, fleet: &FleetState) -> Vec<Effect> {
        let Some(insert) = self.popup.as_ref().and_then(|popup| match popup {
            InlinePopup::Slash(slash) => slash.selected_item().map(|item| item.insert.clone()),
            InlinePopup::Mention(_) => None,
        }) else {
            return vec![];
        };
        let end = insert.len();
        self.popup = None;
        self.dismissed_popup = None;
        self.set_composer(&insert, end);
        self.composer_changed(fleet)
    }

    fn accept_mention_completion(&mut self, fleet: &FleetState) -> Vec<Effect> {
        let text = self.composer_text();
        let accepted = match self.popup.as_ref() {
            Some(InlinePopup::Mention(popup)) => popup.accept(&text),
            Some(InlinePopup::Slash(_)) | None => None,
        };
        let Some((updated, caret)) = accepted else {
            return vec![];
        };
        self.popup = None;
        self.dismissed_popup = None;
        self.set_composer(&updated, caret);
        let mut effects = self.save();
        self.sync_completion(fleet, &mut effects);
        effects
    }

    pub(crate) fn edited(&mut self, text: &str, fleet: &FleetState) -> Vec<Effect> {
        self.restore(text);
        self.composer_touched = true;
        self.popup = None;
        self.dismissed_popup = None;
        let skip = Self::should_skip_save(text);
        self.command_base = if skip {
            Some(self.persisted_text.clone())
        } else {
            text.clone_into(&mut self.persisted_text);
            None
        };
        let mut effects = if skip {
            vec![]
        } else {
            vec![Effect::Save(text.to_owned())]
        };
        self.sync_completion(fleet, &mut effects);
        effects
    }

    pub(crate) fn paste(&mut self, text: &str, fleet: &FleetState) -> Vec<Effect> {
        match self.dialogs.current() {
            Some(Dialog::Form(form)) => {
                if self.geometry.form_safe != Some(false) {
                    let _changed = form.paste(text);
                }
                vec![]
            }
            Some(Dialog::Picker(select)) => {
                select.append_query(text);
                vec![]
            }
            Some(Dialog::Help(select)) => {
                select.append_query(text);
                vec![]
            }
            Some(Dialog::Catalog(select)) => {
                select.append_query(text);
                vec![]
            }
            Some(Dialog::Search(_)) => self.search_paste(text, fleet),
            Some(Dialog::Prompt(prompt)) => {
                prompt.input.insert_str(&single_line(text));
                prompt.clear_error();
                vec![]
            }
            Some(Dialog::Workflow(select)) => {
                select.append_query(text);
                vec![]
            }
            Some(Dialog::Usage(_) | Dialog::Confirm(_)) => vec![],
            None => match self.focus {
                Focus::Composer => {
                    self.composer.insert_str(text);
                    self.composer_changed(fleet)
                }
                Focus::Sidebar => {
                    self.sidebar.query.push_str(&single_line(text));
                    self.sidebar.index = 0;
                    vec![]
                }
                Focus::Context => vec![],
            },
        }
    }

    pub(crate) fn submit(&mut self, fleet: &FleetState) -> Vec<Effect> {
        let text = self.composer_text();
        if !text.contains(['\n', '\r'])
            && let Some(parsed) = commands::parse(&text)
        {
            return self.run_local_command(parsed, fleet);
        }
        if self.command_base.is_some() && text != self.persisted_text {
            self.notice = format!("unrecognized command {text:?} — press Esc to cancel");
            return vec![];
        }
        let has_text = !text.trim().is_empty();
        let has_attachments = !self.draft_attachments.is_empty();
        if !has_text && !has_attachments {
            return vec![];
        }
        let mut effects = Vec::new();
        if let Some(key) = self.active().cloned() {
            if self.in_flight.contains(&key) {
                self.notice = "send already in progress".into();
                return vec![];
            }
            if self.settings_update_in_flight(&key) {
                self.notice = "Applying settings…".into();
                return vec![];
            }
            if !connected(fleet, &key.env) {
                self.notice = format!("send failed: @{} is disconnected", key.env);
                return vec![];
            }
            self.popup = None;
            self.dismissed_popup = None;
            self.command_base = None;
            self.in_flight.insert(key.clone());
            self.scroll = 0;
            effects.push(Effect::Send(key));
        } else {
            if self.launching.is_some() {
                self.notice = "new thread launch already in progress".into();
                return vec![];
            }
            if !connected(fleet, &self.env) {
                self.notice = format!("new thread: @{} is disconnected", self.env);
                return vec![];
            }
            self.popup = None;
            self.dismissed_popup = None;
            self.command_base = None;
            self.launching = Some(LaunchOrigin::NewThread);
            self.scroll = 0;
            effects.push(Effect::LaunchDraft {
                env: self.env.clone(),
                origin: LaunchOrigin::NewThread,
            });
        }
        effects
    }

    pub(crate) fn create_empty_thread(&mut self, fleet: &FleetState) -> Vec<Effect> {
        if self.launching.is_some() {
            self.notice = "new thread launch already in progress".into();
            return vec![];
        }
        if !connected(fleet, &self.env) {
            self.notice = format!("new thread: @{} is disconnected", self.env);
            return vec![];
        }
        self.launching = Some(LaunchOrigin::NewThread);
        vec![Effect::CreateEmptyThread(self.env.clone())]
    }

    pub(crate) fn composer_input_key(&mut self, key: KeyEvent, fleet: &FleetState) -> Vec<Effect> {
        let _changed = self.composer.input(key);
        self.composer_changed(fleet)
    }
}
