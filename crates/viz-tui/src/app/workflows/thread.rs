//! Thread management, subagent, search, usage, and delete/confirm dialog
//! actions.

use crossterm::event::{KeyCode as Code, KeyEvent, KeyEventKind, KeyModifiers as Mods};
use viz_app::{
    EnvId, FleetState, ThreadContext, ThreadKey, protocol::ThreadStatus, short_thread_id,
};

use super::super::{App, connected};
use crate::{
    Effect,
    dialog::{
        ConfirmDialog, Dialog, Item, PromptPurpose, SearchDialog, TextInput, TextPrompt,
        UsageDialog, WorkflowChoice, WorkflowDialog,
    },
    effect::MetadataChange,
};

impl App {
    pub(crate) fn open_rename(&mut self, fleet: &FleetState) -> Vec<Effect> {
        let Some(key) = self.active().cloned() else {
            self.notice = "No thread open".into();
            return vec![];
        };
        let Some(summary) = Self::summary(fleet, &key) else {
            self.notice = "No thread open".into();
            return vec![];
        };
        let title = summary.title;
        self.dialogs.push(Dialog::Prompt(TextPrompt::new(
            "Rename thread",
            "",
            TextInput::new(title.clone()),
            PromptPurpose::RenameThread {
                key,
                original: title,
            },
        )));
        vec![]
    }

    pub(crate) fn archive_active(&mut self, archived: bool, fleet: &FleetState) -> Vec<Effect> {
        let Some(key) = self.active().cloned() else {
            self.notice = "No thread open".into();
            return vec![];
        };
        let Some(summary) = Self::summary(fleet, &key) else {
            self.notice = "No thread open".into();
            return vec![];
        };
        if summary.archived == archived {
            return vec![];
        }
        if !connected(fleet, &key.env) {
            self.notice = format!("@{} is offline", key.env);
            return vec![];
        }
        let change = if archived {
            MetadataChange::Archive
        } else {
            MetadataChange::Unarchive
        };
        vec![Effect::UpdateMetadata { key, change }]
    }

    pub(crate) fn toggle_unread_active(&mut self, fleet: &FleetState) -> Vec<Effect> {
        let Some(key) = self.active().cloned() else {
            self.notice = "No thread open".into();
            return vec![];
        };
        let Some(summary) = Self::summary(fleet, &key) else {
            self.notice = "No thread open".into();
            return vec![];
        };
        if !connected(fleet, &key.env) {
            self.notice = format!("@{} is offline", key.env);
            return vec![];
        }
        let next = !summary.unread;
        if next {
            self.read_intent.mark_manual_unread();
        } else {
            self.read_intent.mark_read();
        }
        vec![Effect::UpdateMetadata {
            key,
            change: MetadataChange::SetUnread(next),
        }]
    }

    pub(crate) fn open_delete_confirm(&mut self, fleet: &FleetState) -> Vec<Effect> {
        let Some(key) = self.active().cloned() else {
            self.notice = "No thread open".into();
            return vec![];
        };
        let Some(summary) = Self::summary(fleet, &key) else {
            self.notice = "No thread open".into();
            return vec![];
        };
        let title = crate::threads::title(&summary);
        self.dialogs.push(Dialog::Confirm(ConfirmDialog::new(
            key,
            title,
            summary.worktree,
        )));
        vec![]
    }

    pub(crate) fn open_fork(&mut self, fleet: &FleetState) -> Vec<Effect> {
        let Some(source) = self.active().cloned() else {
            self.notice = "No thread open".into();
            return vec![];
        };
        let Some(summary) = Self::summary(fleet, &source) else {
            self.notice = "No thread open".into();
            return vec![];
        };
        if self.settings_update_in_flight(&source) {
            self.notice = "Settings are still being applied".into();
            return vec![];
        }
        let title = summary.title;
        self.dialogs.push(Dialog::Prompt(TextPrompt::new(
            "Fork thread",
            "",
            TextInput::new(title.clone()),
            PromptPurpose::ForkTitle {
                source,
                original: title,
            },
        )));
        vec![]
    }

    pub(crate) fn open_usage(&mut self) -> Vec<Effect> {
        self.dialogs.push(Dialog::Usage(UsageDialog::new()));
        vec![]
    }

    pub(crate) fn open_search(&mut self) -> Vec<Effect> {
        self.dialogs.push(Dialog::Search(SearchDialog::new()));
        vec![]
    }

    #[expect(
        clippy::too_many_lines,
        reason = "subagent switcher projects parent and child rows in one builder"
    )]
    pub(crate) fn open_subagents(&mut self, fleet: &FleetState) -> Vec<Effect> {
        let Some(key) = self.active().cloned() else {
            self.notice = "No thread open".into();
            return vec![];
        };
        let mut items = Vec::new();
        if let Some(summary) = Self::summary(fleet, &key)
            && let Some(parent) = &summary.parent
        {
            let parent_env = fleet
                .resolve_env(&parent.env)
                .cloned()
                .or_else(|| EnvId::parse(&parent.env).ok())
                .unwrap_or_else(|| key.env.clone());
            let parent_key = ThreadKey::new(parent_env.clone(), parent.thread_id.clone());
            let parent_summary = Self::summary(fleet, &parent_key);
            let title = parent_summary
                .as_ref()
                .map_or_else(|| short_thread_id(&parent.thread_id), crate::threads::title);
            let status = parent_summary
                .as_ref()
                .map_or(ThreadStatus::Idle, |parent| parent.status);
            items.push(Item::new(
                "Parent",
                format!("{} {title}", status_glyph(status)),
                WorkflowChoice::OpenThread(parent_key),
            ));
        }
        if let Some(context) = ThreadContext::project(fleet, &key, &[]) {
            for child in context.subagents {
                let hint = child.env_badge.unwrap_or_default();
                items.push(
                    Item::new(
                        "Subagents",
                        format!("{} {}", status_glyph(child.status), child.title),
                        WorkflowChoice::OpenThread(child.key),
                    )
                    .hint(hint),
                );
            }
        }
        self.dialogs
            .push(Dialog::Workflow(WorkflowDialog::new("Subagents", items)));
        vec![]
    }

    pub(crate) fn jump_to_parent(&mut self, fleet: &FleetState) -> Vec<Effect> {
        let Some(key) = self.active().cloned() else {
            self.notice = "No thread open".into();
            return vec![];
        };
        let Some(parent) = Self::summary(fleet, &key).and_then(|summary| summary.parent) else {
            self.notice = "No parent thread".into();
            return vec![];
        };
        let env = fleet
            .resolve_env(&parent.env)
            .cloned()
            .or_else(|| EnvId::parse(&parent.env).ok())
            .unwrap_or_else(|| key.env.clone());
        let parent_key = ThreadKey::new(env, parent.thread_id);
        self.open(&parent_key, fleet)
    }

    pub(crate) fn toggle_archived(&mut self) -> Vec<Effect> {
        self.sidebar.show_archived = !self.sidebar.show_archived;
        self.notice = if self.sidebar.show_archived {
            "Archived threads shown".into()
        } else {
            "Archived threads hidden".into()
        };
        vec![]
    }

    #[expect(
        clippy::too_many_lines,
        clippy::wildcard_enum_match_arm,
        reason = "one search modal key handler covers navigation, query edits, and unrelated keys"
    )]
    pub(crate) fn search_key(&mut self, key: KeyEvent, fleet: &FleetState) -> Vec<Effect> {
        match key.code {
            Code::Esc => {
                self.dialogs.pop();
                return vec![];
            }
            Code::Enter if key.modifiers == Mods::NONE => {
                let row = match self.dialogs.current() {
                    Some(Dialog::Search(search)) => search.selected_hit().cloned(),
                    _ => None,
                };
                let Some(row) = row else {
                    return vec![];
                };
                self.dialogs.pop();
                return self.jump_to_search_hit(row, fleet);
            }
            Code::Up => {
                if let Some(Dialog::Search(search)) = self.dialogs.current() {
                    search.move_selection(false);
                }
                return vec![];
            }
            Code::Char('p' | 'P') if key.modifiers == Mods::CONTROL => {
                if let Some(Dialog::Search(search)) = self.dialogs.current() {
                    search.move_selection(false);
                }
                return vec![];
            }
            Code::Down => {
                if let Some(Dialog::Search(search)) = self.dialogs.current() {
                    search.move_selection(true);
                }
                return vec![];
            }
            Code::Char('n' | 'N') if key.modifiers == Mods::CONTROL => {
                if let Some(Dialog::Search(search)) = self.dialogs.current() {
                    search.move_selection(true);
                }
                return vec![];
            }
            _ => {}
        }
        let changed = match self.dialogs.current() {
            Some(Dialog::Search(search)) => match key.code {
                Code::Backspace => {
                    search.backspace();
                    true
                }
                Code::Char('u' | 'U') if key.modifiers == Mods::CONTROL => {
                    search.clear_query();
                    true
                }
                Code::Char(character)
                    if !key.modifiers.contains(Mods::CONTROL)
                        && !key.modifiers.contains(Mods::ALT)
                        && !character.is_control() =>
                {
                    search.append(&character.to_string());
                    true
                }
                _ => false,
            },
            _ => false,
        };
        if changed {
            self.emit_search(fleet)
        } else {
            vec![]
        }
    }

    pub(crate) fn search_paste(&mut self, text: &str, fleet: &FleetState) -> Vec<Effect> {
        if let Some(Dialog::Search(search)) = self.dialogs.current() {
            search.append(text);
            self.emit_search(fleet)
        } else {
            vec![]
        }
    }

    pub(crate) fn emit_search(&mut self, fleet: &FleetState) -> Vec<Effect> {
        let Some(Dialog::Search(search)) = self.dialogs.current() else {
            return vec![];
        };
        let query = search.query().trim().to_owned();
        if query.is_empty() {
            return vec![];
        }
        let envs = fleet
            .envs()
            .iter()
            .filter(|env| env.is_connected())
            .map(|env| env.id.clone())
            .collect::<Vec<_>>();
        if envs.is_empty() {
            search.fail_without_search("Everything is offline");
            return vec![];
        }
        self.workflow.search_next = self.workflow.search_next.saturating_add(1);
        let request_id = self.workflow.search_next;
        search.mark_loading(request_id);
        vec![Effect::Search {
            request_id,
            query,
            envs,
        }]
    }

    #[expect(
        clippy::wildcard_enum_match_arm,
        clippy::too_many_lines,
        reason = "unrelated keys leave the usage overlay unchanged; one match handles scrolling and refresh"
    )]
    pub(crate) fn usage_key(&mut self, key: KeyEvent, fleet: &FleetState) -> Vec<Effect> {
        match key.code {
            Code::Esc | Code::Char('q' | 'Q') => {
                self.dialogs.pop();
                vec![]
            }
            Code::Char('r' | 'R') => {
                let envs = fleet
                    .envs()
                    .iter()
                    .filter(|env| env.is_connected())
                    .map(|env| env.id.clone())
                    .collect::<Vec<_>>();
                if envs.is_empty() {
                    if let Some(Dialog::Usage(usage)) = self.dialogs.current() {
                        usage.fail_without_envs("Everything is offline");
                    }
                    return vec![];
                }
                self.workflow.usage_next = self.workflow.usage_next.saturating_add(1);
                let request_id = self.workflow.usage_next;
                let Some(Dialog::Usage(usage)) = self.dialogs.current() else {
                    return vec![];
                };
                if usage.loading() {
                    return vec![];
                }
                usage.begin_refresh(request_id);
                vec![Effect::RefreshUsage { request_id, envs }]
            }
            Code::Up => {
                let max_scroll = self.usage_scroll_limit(fleet);
                if let Some(Dialog::Usage(usage)) = self.dialogs.current() {
                    usage.scroll_up(1);
                    usage.clamp_scroll(max_scroll);
                }
                vec![]
            }
            Code::Down => {
                let max_scroll = self.usage_scroll_limit(fleet);
                if let Some(Dialog::Usage(usage)) = self.dialogs.current() {
                    usage.scroll_down(1);
                    usage.clamp_scroll(max_scroll);
                }
                vec![]
            }
            Code::PageUp => {
                let max_scroll = self.usage_scroll_limit(fleet);
                if let Some(Dialog::Usage(usage)) = self.dialogs.current() {
                    usage.scroll_up(8);
                    usage.clamp_scroll(max_scroll);
                }
                vec![]
            }
            Code::PageDown => {
                let max_scroll = self.usage_scroll_limit(fleet);
                if let Some(Dialog::Usage(usage)) = self.dialogs.current() {
                    usage.scroll_down(8);
                    usage.clamp_scroll(max_scroll);
                }
                vec![]
            }
            _ => vec![],
        }
    }

    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "unrelated keys leave the confirmation modal unchanged; one match enforces delete safety"
    )]
    pub(crate) fn confirm_key(&mut self, key: KeyEvent, fleet: &FleetState) -> Vec<Effect> {
        if key.kind != KeyEventKind::Press {
            return vec![];
        }
        let unsafe_geometry = self.geometry.form_safe == Some(false);
        let modified = key.modifiers.intersects(Mods::CONTROL | Mods::ALT);
        match key.code {
            Code::Esc => {
                self.dialogs.pop();
                vec![]
            }
            Code::Char('n' | 'N') if !modified => {
                self.dialogs.pop();
                vec![]
            }
            Code::Char('y' | 'Y') if key.modifiers == Mods::NONE => {
                if unsafe_geometry {
                    self.notice = "Terminal too small".into();
                    return vec![];
                }
                self.confirm_delete(fleet)
            }
            Code::Enter if key.modifiers == Mods::NONE => {
                let confirmed = matches!(
                    self.dialogs.current(),
                    Some(Dialog::Confirm(confirm)) if confirm.confirmed()
                );
                if confirmed {
                    if unsafe_geometry {
                        self.notice = "Terminal too small".into();
                        return vec![];
                    }
                    self.confirm_delete(fleet)
                } else {
                    self.dialogs.pop();
                    vec![]
                }
            }
            Code::Left
            | Code::Right
            | Code::Tab
            | Code::BackTab
            | Code::Char('h' | 'H' | 'l' | 'L')
                if !modified =>
            {
                if let Some(Dialog::Confirm(confirm)) = self.dialogs.current() {
                    confirm.toggle();
                }
                vec![]
            }
            _ => vec![],
        }
    }

    pub(crate) fn confirm_delete(&mut self, fleet: &FleetState) -> Vec<Effect> {
        if self.geometry.form_safe == Some(false) {
            self.notice = "Terminal too small".into();
            return vec![];
        }
        let Some(Dialog::Confirm(confirm)) = self.dialogs.current() else {
            return vec![];
        };
        let key = confirm.key.clone();
        self.dialogs.pop();
        if !connected(fleet, &key.env) {
            self.notice = format!("@{} is offline", key.env);
            return vec![];
        }
        vec![Effect::DeleteThread { key }]
    }
}

const fn status_glyph(status: ThreadStatus) -> &'static str {
    match status {
        ThreadStatus::Working => "●",
        ThreadStatus::Steering => "◆",
        ThreadStatus::WaitingQuestion => "?",
        ThreadStatus::Idle => "✓",
        ThreadStatus::Error => "!",
    }
}
