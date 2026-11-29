//! Imperative execution of [`Effect`] values against [`Desktop`] and Rune's
//! [`Tx`].

use rune::{TextEdit, Tx};

use super::{EditSync, EditTarget, Effect, ServerEffect};
use crate::app::Desktop;

impl Desktop {
    /// Executes every effect returned by [`crate::update::update`].
    pub(crate) fn apply_effects(&mut self, effects: Vec<Effect>, mut tx: Option<&mut Tx>) {
        let mut draft_changed = false;
        for effect in effects {
            match effect {
                Effect::Server(command) => self.send_server(command, tx.as_deref_mut()),
                Effect::Attach {
                    scope,
                    target,
                    source,
                } => self.send_server(
                    ServerEffect::Attach {
                        scope,
                        target,
                        source,
                    },
                    tx.as_deref_mut(),
                ),
                Effect::Notify {
                    thread,
                    title,
                    body,
                } => {
                    self.send_server(
                        ServerEffect::Notify {
                            thread,
                            title,
                            body,
                        },
                        tx.as_deref_mut(),
                    );
                }
                Effect::SavePrefs(data) => self.save_prefs(data),
                effect @ (Effect::CopyText(_)
                | Effect::OpenUrl(_)
                | Effect::Toast { .. }
                | Effect::UndoToast { .. }
                | Effect::Focus { .. }
                | Effect::ScrollToBottom(_)
                | Effect::ScrollToInstant { .. }
                | Effect::ScrollIntoView { .. }
                | Effect::ScrollCenterInstant { .. }
                | Effect::RevealMessage { .. }
                | Effect::KeepOnScreen(_)
                | Effect::WakeAfter(_)
                | Effect::Animate) => {
                    if let Some(tx) = tx.as_deref_mut() {
                        self.apply_tx_effect(effect, tx);
                    } else if self.widgets.pending_tx_effects.len() < 64 {
                        self.widgets.pending_tx_effects.push(effect);
                    }
                }
                Effect::DecodePreviewImage { media_type, bytes } => {
                    self.decode_preview_image(&media_type, bytes);
                }
                Effect::ClearPreviewImage => {
                    self.widgets.preview_image = None;
                }
                Effect::DecodeThreadAttachmentImage {
                    environment,
                    thread,
                    id,
                    media_type,
                    bytes,
                } => {
                    self.decode_thread_attachment_image(
                        &environment,
                        thread,
                        id,
                        &media_type,
                        bytes,
                    );
                }
                Effect::SyncEdit(sync) => {
                    draft_changed |= matches!(
                        sync,
                        EditSync::InsertDraftRefs(_)
                            | EditSync::InsertDraftPill { .. }
                            | EditSync::ReplaceDraftRange { .. }
                    );
                    self.apply_edit_sync(sync);
                }
                Effect::SyncSidebarPane { open, width } => {
                    if let Some(width) = width {
                        self.widgets.sidebar_pane.set_width(width);
                    }
                    if let Some(open) = open {
                        self.widgets.sidebar_pane.set_open(open);
                    }
                }
            }
        }
        if draft_changed {
            let msg = crate::update::Msg::Composer(crate::update::ComposerMsg::DraftChanged);
            self.dispatch_inner(msg, tx);
        }
    }

    /// Executes any `Tx`-dependent effects queued by `Tx`-less callbacks,
    /// returning `true` if any were flushed.
    pub(crate) fn flush_pending_tx_effects(&mut self, tx: &mut Tx) -> bool {
        if self.widgets.pending_tx_effects.is_empty() {
            return false;
        }
        let queued = std::mem::take(&mut self.widgets.pending_tx_effects);
        for effect in queued {
            self.apply_tx_effect(effect, tx);
        }
        true
    }

    fn apply_tx_effect(&mut self, effect: Effect, tx: &mut Tx) {
        match effect {
            Effect::CopyText(text) => tx.copy(text),
            Effect::OpenUrl(url) => {
                let _ = tx.open_url(&url);
            }
            Effect::Toast {
                title,
                detail,
                tone,
            } => self.show_toast(tx, title, detail, tone),
            Effect::UndoToast {
                title,
                detail,
                undo,
                secs,
            } => self.show_undo_toast(tx, title, detail, undo, secs),
            Effect::Focus {
                key,
                select_all,
                when_shown,
            } => {
                if when_shown {
                    tx.focus_when_shown(key, select_all);
                } else {
                    tx.focus(key, select_all);
                }
            }
            Effect::ScrollToBottom(key) => tx.scroll_to_bottom(key),
            Effect::ScrollToInstant { key, x, y } => tx.scroll_to_instant(key, x, y),
            Effect::ScrollIntoView { list, item } => tx.scroll_into_view_in(list, item),
            Effect::ScrollCenterInstant { list, item } => {
                tx.scroll_center_in_instant(list, item);
            }
            Effect::RevealMessage { thread, item } => {
                if self.model.selection.selected() == Some(thread) {
                    tx.scroll_center_in_instant(self.model.timeline_page_key(), item);
                }
            }
            Effect::KeepOnScreen(key) => tx.keep_on_screen(key),
            Effect::WakeAfter(duration) => tx.wake_after(duration),
            Effect::Animate => tx.animated(),
            _ => {}
        }
    }

    fn send_server(&mut self, command: ServerEffect, tx: Option<&mut Tx>) {
        if let Some(failed) = self.send_command(command) {
            let env = self.model.active_env_key().to_owned();
            match super::offline::derive(failed, &env) {
                super::offline::Offline::Dispatch(msg) => {
                    self.dispatch_inner(msg, tx);
                }
                super::offline::Offline::Toast => {
                    if let Some(tx) = tx {
                        self.show_toast(tx, "Offline", None, crate::ui::Tone::Warning);
                    }
                }
                super::offline::Offline::Attach { .. }
                | super::offline::Offline::Notify { .. }
                | super::offline::Offline::Select(_)
                | super::offline::Offline::ClearSelection
                | super::offline::Offline::SwitchEnv { .. }
                | super::offline::Offline::Reconnect
                | super::offline::Offline::Ignore => {}
            }
        }
    }

    fn apply_edit_sync(&mut self, sync: EditSync) {
        match sync {
            EditSync::Replace {
                target,
                text,
                select_all,
            } => {
                let edit = self.edit_mut(target);
                edit.replace_text(&text);
                if select_all {
                    edit.set_selection(0, text.len());
                }
                if matches!(target, EditTarget::Draft) {
                    self.update_draft_outline();
                }
            }
            EditSync::ReplaceDraftWithPills { text, pills } => {
                self.replace_draft_with_pills(&text, &pills);
            }
            EditSync::Clear(target) => {
                self.edit_mut(target).clear();
                if matches!(target, EditTarget::Draft) {
                    self.update_draft_outline();
                }
            }
            EditSync::ReplaceDraftRange {
                start,
                end,
                insertion,
            } => {
                replace_draft_range(&mut self.widgets.draft, start, end, &insertion);
                self.update_draft_outline();
            }
            EditSync::InsertDraftRefs(refs) => {
                insert_draft_refs(&mut self.widgets.draft, refs);
                self.update_draft_outline();
            }
            EditSync::InsertDraftPill {
                start,
                end,
                id,
                label,
                trailing_space,
            } => {
                insert_draft_pill(
                    &mut self.widgets.draft,
                    start,
                    end,
                    id,
                    &label,
                    trailing_space,
                );
                self.update_draft_outline();
            }
        }
    }

    const fn edit_mut(&mut self, target: EditTarget) -> &mut TextEdit {
        match target {
            EditTarget::Draft => &mut self.widgets.draft,
            EditTarget::ProjectFilter => &mut self.widgets.project_filter_query,
            EditTarget::InlineRename => &mut self.widgets.inline_rename,
            EditTarget::PaletteQuery => &mut self.widgets.palette_query,
            EditTarget::ModelQuery => &mut self.widgets.model_query,
            EditTarget::HomeProjectQuery => &mut self.widgets.home_project_query,
            EditTarget::DraftBranchQuery => &mut self.widgets.draft_branch_query,
            EditTarget::GitQuery => &mut self.widgets.git_query,
        }
    }
}

fn clamp_bounds(text: &str, start: usize, end: usize) -> (usize, usize) {
    let start = text.floor_char_boundary(start.min(text.len()));
    let end = text.floor_char_boundary(end.clamp(start, text.len()));
    (start, end)
}

fn replace_draft_range(draft: &mut TextEdit, start: usize, end: usize, insertion: &str) {
    let (start, end) = clamp_bounds(&draft.text, start, end);
    draft.set_selection(start, end);
    draft.insert(insertion);
    let focus = draft
        .text
        .floor_char_boundary(draft.focus.min(draft.text.len()));
    if !insertion.ends_with(' ')
        && let Some(separator) = draft.text.get(focus..).and_then(|s| s.chars().next())
    {
        draft.set_caret(focus + separator.len_utf8());
    }
}

fn insert_draft_refs(draft: &mut TextEdit, refs: Vec<(viz_client::core::PillRef, String)>) {
    let start = draft
        .text
        .floor_char_boundary(draft.anchor.min(draft.focus).min(draft.text.len()));
    let leading_space = draft
        .text
        .get(..start)
        .and_then(|s| s.chars().next_back())
        .is_some_and(|ch| !ch.is_whitespace());
    draft.undo_group(|edit| {
        if leading_space {
            edit.insert(" ");
        }
        for (reference, label) in refs {
            edit.insert_pill(reference.mark(), &label);
            let focus = edit
                .text
                .floor_char_boundary(edit.focus.min(edit.text.len()));
            if let Some(separator) = edit
                .text
                .get(focus..)
                .and_then(|s| s.chars().next())
                .filter(|ch| ch.is_whitespace())
            {
                edit.set_caret(focus + separator.len_utf8());
            } else {
                edit.insert(" ");
            }
        }
    });
}

fn insert_draft_pill(
    draft: &mut TextEdit,
    start: usize,
    end: usize,
    id: String,
    label: &str,
    trailing_space: bool,
) {
    let (start, end) = clamp_bounds(&draft.text, start, end);
    draft.undo_group(|edit| {
        edit.replace_with_pill(start..end, id, label);
        let focus = edit
            .text
            .floor_char_boundary(edit.focus.min(edit.text.len()));
        if trailing_space {
            edit.insert(" ");
        } else if let Some(separator) = edit.text.get(focus..).and_then(|s| s.chars().next()) {
            edit.set_caret(focus + separator.len_utf8());
        }
    });
}
