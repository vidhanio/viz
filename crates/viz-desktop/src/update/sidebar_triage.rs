//! Sidebar triage helpers: optimistic lifecycle mutations with 5-second undo
//! toasts, inline rename, project filter keyboard nav,
//! and confirmation/rename dialog submission.

use viz_client::protocol::{ThreadId, TriageAction};

use super::{
    NavKey,
    selection::{apply_thread_change, prepare_draft},
    sidebar::{INLINE_RENAME_INPUT, PROJECT_FILTER_LIST, close_project_filter},
};
use crate::{
    effects::{EditSync, EditTarget, Effect, ServerEffect, ThreadChange},
    model::{
        InlineRename, Model, NewThread, ProjectFilter, SidebarEdit, UndoTriage,
        project_filter_options, step_index, thread_title,
    },
};

/// Auto-dismiss timeout for triage undo toasts (seconds).
const UNDO_TOAST_SECS: f64 = 5.0;

pub(super) fn start_filtered_draft(model: &mut Model, effects: &mut Vec<Effect>) {
    let seeded = match &model.sidebar.project_filter {
        ProjectFilter::Project(path) => model.cache().project(path).cloned(),
        ProjectFilter::NoProject => None,
        ProjectFilter::All => model.project().cloned(),
    };
    let draft = NewThread::new(seeded.as_ref());
    prepare_draft(model, draft, effects);
}

pub(super) fn handle_filter_key(
    model: &mut Model,
    key: NavKey,
    now: i64,
    effects: &mut Vec<Effect>,
) {
    let options = project_filter_options(model, now);
    match key {
        NavKey::Escape => close_project_filter(model, effects),
        NavKey::Down | NavKey::Up => {
            let current = Some(model.sidebar.filter_active);
            if let Some(next) = step_index(current, options.len(), key == NavKey::Down) {
                let item = options[next].key();
                model.sidebar.filter_active = next;
                effects.push(Effect::ScrollIntoView {
                    list: PROJECT_FILTER_LIST,
                    item,
                });
            }
        }
        NavKey::Enter => {
            let idx = model
                .sidebar
                .filter_active
                .min(options.len().saturating_sub(1));
            if let Some(chosen) = options.get(idx) {
                model.sidebar.project_filter = chosen.to_filter();
                close_project_filter(model, effects);
            }
        }
        NavKey::Left | NavKey::Right | NavKey::Tab => {}
    }
}

pub(super) fn apply_triage(
    model: &mut Model,
    thread: ThreadId,
    action: TriageAction,
    undo_title: Option<&'static str>,
    now: i64,
    effects: &mut Vec<Effect>,
) {
    model.sidebar.menu = None;
    model.sidebar.snooze_popover = None;
    model.sidebar.hovered_thread = None;
    model.sidebar.hover_card = None;
    if !model.connected() {
        return;
    }
    let undo_info = undo_title.and_then(|title| {
        let summary = model.summary(thread)?;
        Some((
            title,
            thread_title(summary).to_owned(),
            UndoTriage {
                thread,
                prior: summary.lifecycle.clone(),
            },
        ))
    });
    let settling_selected =
        matches!(action, TriageAction::Settle) && model.selection.selected() == Some(thread);
    let next_after_settle = settling_selected
        .then(|| next_active_after_settle(model, thread, now))
        .flatten();
    apply_thread_change(model, thread, ThreadChange::Triage(action), now, effects);
    if settling_selected {
        if let Some(next) = next_after_settle {
            super::selection::select_thread(model, next, effects);
        } else {
            super::selection::clear_selection(model, effects);
        }
    }
    if let Some((title, detail, undo)) = undo_info {
        effects.push(Effect::UndoToast {
            title: title.to_owned(),
            detail: Some(detail),
            undo,
            secs: UNDO_TOAST_SECS,
        });
    }
}

/// Returns the next working/active thread in sidebar display order after
/// `settling`, or the previous one if `settling` was last.
fn next_active_after_settle(model: &Model, settling: ThreadId, now: i64) -> Option<ThreadId> {
    let outline = crate::model::SidebarOutline::derive(model, now);
    let visible: Vec<ThreadId> = outline.working.into_iter().chain(outline.active).collect();
    let idx = visible.iter().position(|&id| id == settling)?;
    visible.get(idx + 1).copied().or_else(|| {
        idx.checked_sub(1)
            .and_then(|prev| visible.get(prev).copied())
    })
}

/// Opens the inline title editor on `thread`'s sidebar card.
///
/// The context menu closes first, even when renaming is refused (offline or
/// archived): choosing Rename on such a thread otherwise left the menu
/// stuck open over the card.
pub(super) fn start_inline_rename(model: &mut Model, thread: ThreadId, effects: &mut Vec<Effect>) {
    model.sidebar.menu = None;
    model.sidebar.hovered_thread = None;
    model.sidebar.hover_card = None;
    model.sidebar.snooze_popover = None;
    if !model.connected() {
        return;
    }
    let Some(summary) = model.summary(thread).cloned() else {
        return;
    };
    let shelf = crate::model::sidebar::effective_shelf(&summary, model.clock_ms());
    if shelf == viz_client::protocol::Shelf::Archived {
        return;
    }
    if !model.panels.sidebar.open {
        model.panels.sidebar.open = true;
        effects.push(Effect::SyncSidebarPane {
            open: Some(true),
            width: None,
        });
    }
    let known: std::collections::HashSet<&str> = model
        .cache()
        .projects()
        .map(|project| project.path.as_str())
        .collect();
    if !model
        .sidebar
        .project_filter
        .accepts(summary.project.as_deref(), &known)
    {
        model.sidebar.project_filter = ProjectFilter::All;
    }
    match shelf {
        viz_client::protocol::Shelf::Working => {
            model.sidebar.collapsed_shelves.remove("working");
        }
        viz_client::protocol::Shelf::Snoozed => {
            model.sidebar.collapsed_shelves.remove("snoozed");
        }
        viz_client::protocol::Shelf::Settled => {
            model.sidebar.collapsed_shelves.remove("settled");
            let total = model.cache().threads().count();
            model.sidebar.settled_limit = model.sidebar.settled_limit.max(total);
        }
        viz_client::protocol::Shelf::Active | viz_client::protocol::Shelf::Archived => {}
    }
    let title = summary.title;
    model.sidebar.inline_rename = Some(InlineRename {
        thread,
        value: title.clone(),
    });
    effects.push(Effect::SyncEdit(EditSync::Replace {
        target: EditTarget::InlineRename,
        text: title,
        select_all: true,
    }));
    effects.push(Effect::Focus {
        key: INLINE_RENAME_INPUT,
        select_all: false,
        when_shown: true,
    });
}

pub(super) fn commit_inline_rename(model: &mut Model, effects: &mut Vec<Effect>) {
    let Some(rename) = model.sidebar.inline_rename.take() else {
        return;
    };
    let trimmed = rename.value.trim().to_owned();
    if !trimmed.is_empty()
        && model.connected()
        && model
            .summary(rename.thread)
            .is_some_and(|summary| summary.title != trimmed)
    {
        apply_thread_change(
            model,
            rename.thread,
            ThreadChange::Title(trimmed),
            model.disclosure.tool_clock,
            effects,
        );
    }
}

pub(super) const fn open_edit(model: &mut Model, edit: SidebarEdit) {
    if !model.connected() {
        return;
    }
    model.sidebar.menu = None;
    model.sidebar.hovered_thread = None;
    model.sidebar.hover_card = None;
    model.sidebar.snooze_popover = None;
    model.sidebar.edit = Some(edit);
}

pub(super) fn submit_edit(model: &mut Model, effects: &mut Vec<Effect>) {
    if !model.connected() {
        return;
    }
    let Some(edit) = model.sidebar.edit.clone() else {
        return;
    };
    model.sidebar.edit = None;
    match edit {
        SidebarEdit::DeleteThread(thread) => {
            effects.push(Effect::Server(ServerEffect::Delete {
                thread,
                remove_worktree: false,
            }));
        }
        SidebarEdit::DeleteWithWorktree(thread) => {
            effects.push(Effect::Server(ServerEffect::Delete {
                thread,
                remove_worktree: true,
            }));
        }
    }
}
