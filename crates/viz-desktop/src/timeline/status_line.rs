//! Compact bottom-of-chat status lines: subagent attention, running delegated
//! tasks, connection status, and settled / archived lifecycle controls.

use rune::{El, Tx, col, el, icon, row, text};
use rune_kit_core::ButtonVariant;
use viz_client::{
    protocol::{RetrySetup, RunStatus, Standing, ThreadId, ThreadSummary, TriageAction},
    triage::{Attention, Shelf, ThreadTriage as _},
};
use viz_transcript::present::{relative_ago, setup_failure_heading};

use crate::{
    app::Desktop,
    state::Link,
    theme::{ICON_MD, ICON_SMALL, S4, S6, S16, S20, Size, Theme},
    ui,
};

/// Fast pure check matching [`timeline_status`] without building any elements.
#[must_use]
pub fn has_timeline_status(model: &crate::state::Model) -> bool {
    let Some(selected) = model.selection.selected() else {
        return false;
    };
    if !matches!(model.core.link(), Link::Online(_)) {
        return true;
    }
    if model
        .summary(selected)
        .is_some_and(|summary| matches!(summary.shelf(), Shelf::Settled | Shelf::Archived))
    {
        return true;
    }
    if model
        .thread_state()
        .is_some_and(|state| state.setup_failure.is_some())
    {
        return true;
    }
    if has_delegated_work(model, selected) {
        return true;
    }
    crate::state::requests::pending(model).next().is_none()
        && model
            .core
            .children(selected)
            .any(|(_, thread)| matches!(thread.attention(), Some(Attention::Question)))
}

/// Renders the stack of active bottom-of-chat status lines for the currently
/// selected thread, or `None` when nothing needs attention or lifecycle chrome.
pub fn timeline_status(desktop: &Desktop, theme: &Theme) -> Option<El> {
    let model = &desktop.model;
    let selected = model.selection.selected()?;
    let mut lines = Vec::new();

    if let Some(line) = attention_line(desktop, selected, theme) {
        lines.push(line);
    }
    if let Some(line) = setup_line(desktop, selected, theme) {
        lines.push(line);
    }
    if let Some(line) = work_line(desktop, selected, theme) {
        lines.push(line);
    }
    if let Some(line) = sync_line(desktop, theme) {
        lines.push(line);
    }
    if let Some(summary) = model.summary(selected)
        && let Some(line) = lifecycle_line(desktop, summary, theme)
    {
        lines.push(line);
    }

    if lines.is_empty() {
        return None;
    }

    Some(
        col()
            .key("thread-status-lines")
            .w_full()
            .pt(S4)
            .gap(S4)
            .children(lines),
    )
}

fn attention_line(desktop: &Desktop, selected: ThreadId, theme: &Theme) -> Option<El> {
    let model = &desktop.model;
    if crate::state::requests::pending(model).next().is_some() {
        return None;
    }
    let waiting: Vec<_> = model
        .core
        .children(selected)
        .filter(|(_, thread)| matches!(thread.attention(), Some(Attention::Question)))
        .collect();
    let (owner, first) = *waiting.first()?;
    let env = owner.remote_from(model.core.owner()).map(str::to_owned);
    let title = viz_transcript::present::subagent_waiting_heading(waiting.len());
    let description = waiting
        .iter()
        .map(|(_, child)| child.title.as_str())
        .filter(|name| !name.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
    let target = first.id;
    Some(status_line(
        "status-subagent-attention",
        Some("alert"),
        icon_box(icon(&ui::THREAD, ICON_MD).color(theme.info)),
        title,
        (!description.is_empty()).then_some(description),
        vec![inline_action(
            "open-subagent-attention",
            "Open question",
            false,
            move |desktop: &mut Desktop, tx: &mut Tx| {
                desktop.timeline_open_thread_link(target, env.clone(), tx);
            },
            theme,
        )],
        theme,
    ))
}

fn setup_line(desktop: &Desktop, selected: ThreadId, theme: &Theme) -> Option<El> {
    let failure = desktop.model.thread_state()?.setup_failure.as_ref()?;
    let title = setup_failure_heading(failure.reason);
    let detail = failure.detail.trim();
    Some(status_line(
        "status-setup-failure",
        Some("alert"),
        icon_box(icon(&ui::CIRCLE_ALERT, ICON_MD).color(theme.danger)),
        title.to_owned(),
        (!detail.is_empty()).then(|| detail.to_owned()),
        vec![inline_action(
            "retry-setup",
            "Retry setup",
            !desktop.model.connected(),
            move |desktop: &mut Desktop, tx: &mut Tx| {
                desktop.spawn_rpc_toast(
                    "Could not retry setup",
                    Some(tx),
                    move |live| async move {
                        live.client
                            .request(&RetrySetup { thread: selected })
                            .await
                            .map(drop)
                    },
                );
            },
            theme,
        )],
        theme,
    ))
}

fn has_delegated_work(model: &crate::state::Model, selected: ThreadId) -> bool {
    model
        .delegated()
        .iter()
        .any(|child| child.parent == selected && !child.status.is_settled())
}

#[expect(
    clippy::too_many_lines,
    reason = "the working status line composes its activity, elapsed time, and stop control"
)]
fn work_line(desktop: &Desktop, selected: ThreadId, theme: &Theme) -> Option<El> {
    let model = &desktop.model;
    if !has_delegated_work(model, selected) {
        return None;
    }
    let active: Vec<_> = model
        .core
        .subagents(selected)
        .into_iter()
        .filter_map(|child| {
            child
                .delivery
                .filter(|delivery| {
                    matches!(delivery.status, RunStatus::Running | RunStatus::Queued)
                })
                .map(|delivery| (child, delivery.status))
        })
        .collect();
    let (first, status) = active.first()?;
    let standing = if *status == RunStatus::Queued {
        viz_transcript::present::AgentStanding::Queued
    } else {
        viz_transcript::present::AgentStanding::Working
    };
    let title = viz_transcript::present::subagent_active_heading(active.len(), standing);
    let description = active
        .iter()
        .map(|(child, _)| child.title)
        .filter(|name| !name.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
    let mut actions = Vec::new();
    if active.len() == 1 {
        if first.can_open {
            let child = first.target.1;
            let env = first
                .target
                .0
                .remote_from(model.core.owner())
                .map(str::to_owned);
            actions.push(inline_action(
                "open-delegated-task",
                "Open",
                false,
                move |desktop: &mut Desktop, tx: &mut Tx| {
                    desktop.timeline_open_thread_link(child, env.clone(), tx);
                },
                theme,
            ));
        }
        if !model.busy() {
            let task_id = first.target.1;
            actions.push(inline_action(
                "stop-delegated-task",
                "Stop",
                !model.connected(),
                move |desktop: &mut Desktop, tx: &mut Tx| {
                    desktop.timeline_cancel_child(task_id, tx);
                },
                theme,
            ));
        }
    }
    Some(status_line(
        "status-background-work",
        Some("status"),
        icon_box(ui::radar(ICON_SMALL, theme.muted, theme)),
        title,
        (!description.is_empty()).then_some(description),
        actions,
        theme,
    ))
}

fn sync_line(desktop: &Desktop, theme: &Theme) -> Option<El> {
    match desktop.model.core.link() {
        Link::Online(_) => None,
        Link::Connecting => Some(status_line(
            "status-sync",
            Some("status"),
            icon_box(icon(&ui::REFRESH_CW, ICON_MD).color(theme.muted)),
            "Connecting…".to_owned(),
            None,
            Vec::new(),
            theme,
        )),
        Link::Refused(_) | Link::Failed(_) | Link::Incompatible(_) => {
            let detail = desktop.model.core.failure().unwrap_or_default().trim();
            Some(status_line(
                "status-sync",
                Some("alert"),
                icon_box(icon(&ui::CIRCLE_ALERT, ICON_MD).color(theme.warning)),
                connection_title(desktop.model.core.link()).to_owned(),
                (!detail.is_empty()).then(|| detail.to_owned()),
                Vec::new(),
                theme,
            ))
        }
    }
}

pub(super) const fn connection_title(link: &Link) -> &'static str {
    match link {
        Link::Refused(_) => "Connection refused",
        Link::Incompatible(_) => "Incompatible protocol",
        Link::Failed(_) => "Offline",
        Link::Connecting => "Connecting",
        Link::Online(_) => "Online",
    }
}

fn lifecycle_line(desktop: &Desktop, summary: &ThreadSummary, theme: &Theme) -> Option<El> {
    let model = &desktop.model;
    let now = model.clock_ms();
    let thread = summary.id;
    let disabled = !model.connected();

    match summary.shelf() {
        Shelf::Settled => {
            let label = match summary.lifecycle.standing {
                Standing::Settled { at, .. } if at > 0 && now > 0 => {
                    format!("Settled {}", relative_ago(at, now))
                }
                Standing::Open | Standing::Settled { .. } => "Settled".to_owned(),
            };
            Some(status_line(
                "status-lifecycle-settled",
                None,
                icon_box(icon(&ui::CIRCLE_CHECK, ICON_MD).color(theme.muted)),
                label,
                None,
                vec![triage_action(
                    "unsettle-thread",
                    "Reopen",
                    thread,
                    TriageAction::Reopen,
                    disabled,
                    theme,
                )],
                theme,
            ))
        }
        Shelf::Archived => Some(status_line(
            "status-lifecycle-archived",
            None,
            icon_box(icon(&ui::ARCHIVE, ICON_MD).color(theme.muted)),
            "Archived".to_owned(),
            None,
            vec![triage_action(
                "unarchive-thread",
                "Unarchive",
                thread,
                TriageAction::Unarchive,
                disabled,
                theme,
            )],
            theme,
        )),
        Shelf::Working | Shelf::Active => None,
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "the triage action threads its thread, action, and icons through one button"
)]
fn triage_action(
    key: &'static str,
    label: &'static str,
    thread: ThreadId,
    action: TriageAction,
    disabled: bool,
    theme: &Theme,
) -> El {
    inline_action(
        key,
        label,
        disabled,
        move |desktop: &mut Desktop, tx: &mut Tx| {
            desktop.sidebar_triage(thread, action.clone(), None, tx);
        },
        theme,
    )
}

fn icon_box(glyph: El) -> El {
    el().size(S16, S16).center().a11y_hidden().child(glyph)
}

#[expect(
    clippy::too_many_arguments,
    reason = "the status line composes its icon, label, detail, and action as one row"
)]
fn status_line(
    key: &'static str,
    role: Option<&'static str>,
    lead: El,
    title: String,
    description: Option<String>,
    actions: Vec<El>,
    theme: &Theme,
) -> El {
    let mut summary = row()
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .gap(S6)
        .center_y()
        .child(lead)
        .child(
            text(title)
                .font(theme.small_medium)
                .color(theme.text)
                .truncate(),
        );
    if let Some(desc) = description {
        summary = summary.child(
            text(desc)
                .font(theme.small)
                .color(theme.muted)
                .shrink()
                .min_w(0.0)
                .truncate(),
        );
    }
    let mut line = row()
        .key(key)
        .w_full()
        .min_h(S20)
        .px(S6)
        .py(S4)
        .gap(S6)
        .center_y()
        .child(summary);
    if let Some(role) = role {
        line = line.role(role);
    }
    if !actions.is_empty() {
        line = line.child(row().gap(S4).center_y().children(actions));
    }
    line
}

fn inline_action(
    key: &'static str,
    label: &'static str,
    disabled: bool,
    on_press: impl Fn(&mut Desktop, &mut Tx) + 'static,
    theme: &Theme,
) -> El {
    rune_kit_core::Button::new(label)
        .variant(ButtonVariant::Outline)
        .control_size(Size::Micro.kit())
        .disabled(disabled)
        .on_press(on_press)
        .build(&theme.kit)
        .key(key)
}
