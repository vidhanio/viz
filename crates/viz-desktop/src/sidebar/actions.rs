//! Sidebar delete confirmation dialogs.

use rune::El;
use rune_kit::ButtonVariant;

use crate::{app::Desktop, state::SidebarEdit, theme::Theme, ui::DialogForm};

/// Mounts the active delete confirmation dialog independently of
/// whether the sidebar is open.
pub(super) fn dialog(s: &Desktop, t: &Theme, layer: &mut Vec<El>) {
    let m = &s.model;
    let Some(edit) = &m.sidebar.edit else {
        return;
    };
    let form = match edit {
        SidebarEdit::DeleteThread(id) => DialogForm {
            title: "Delete thread?",
            subject: Some(m.title(*id)),
            detail: Some(
                if m.summary(*id)
                    .is_some_and(|thread| thread.worktree.is_some())
                {
                    "This can’t be undone. Its worktree stays."
                } else {
                    "This can’t be undone."
                },
            ),
            action: "Delete",
            variant: ButtonVariant::Danger,
        },
        SidebarEdit::DeleteWithWorktree(id) => DialogForm {
            title: "Delete thread and worktree?",
            subject: m
                .summary(*id)
                .and_then(|thread| thread.worktree.as_ref())
                .map(|worktree| worktree.path.as_str()),
            detail: Some(
                "The worktree must have no uncommitted changes. Its branch is kept. This can’t be undone.",
            ),
            action: "Delete",
            variant: ButtonVariant::Danger,
        },
    };
    form.build(
        |s: &mut Desktop| s.sidebar_close_edit(),
        Desktop::sidebar_submit_edit,
        t,
        layer,
    );
}
