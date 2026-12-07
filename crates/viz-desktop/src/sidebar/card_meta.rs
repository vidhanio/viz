//! Thread row metadata.

use rune::{El, icon, row, text};
use viz_client::protocol::{Project, ThreadStatus, ThreadSummary};

use crate::{
    theme::{ICON_MD, ICON_SMALL, S4, S6, Theme},
    ui,
};

/// Branch and harness metadata.
pub(super) fn metadata_row(
    thread: &ThreadSummary,
    project: Option<&Project>,
    selected: bool,
    theme: &Theme,
) -> El {
    let worktree_branch = thread
        .worktree
        .as_ref()
        .map(|wt| wt.branch.as_deref().unwrap_or("detached"));
    let branch = worktree_branch.or_else(|| project.and_then(|project| project.branch.as_deref()));

    let mut left = row()
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .gap(S6)
        .center_y()
        .a11y_hidden();
    if let Some(branch) = branch {
        if thread.worktree.is_some() {
            left = left.child(
                icon(&ui::GIT_BRANCH, 11.0)
                    .key("branch-icon")
                    .color(theme.faint),
            );
        }
        left = left.child(
            text(branch)
                .key("branch")
                .font(theme.small)
                .color(theme.faint)
                .truncate()
                .shrink()
                .min_w(0.0),
        );
    }
    let mut right = row().gap(S4).center_y();
    if thread.status == ThreadStatus::Failed {
        right = right.child(
            icon(&ui::CIRCLE_ALERT, ICON_SMALL)
                .key("failed")
                .color(theme.danger)
                .help("Last run failed"),
        );
    }
    right = right.child(
        icon(ui::harness_icon(&thread.harness), ICON_MD)
            .key("harness")
            .color(if selected {
                theme.text
            } else {
                theme.icon_muted
            })
            .group_color(theme.text)
            .help(&thread.harness_name),
    );

    row()
        .key("row3")
        .w_full()
        .h(16.0)
        .gap(S6)
        .center_y()
        .child(left)
        .child(right)
}
