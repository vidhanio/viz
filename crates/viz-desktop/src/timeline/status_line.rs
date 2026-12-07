//! Compact bottom-of-chat status lines mirroring T3 Code's `ThreadNow` and
//! `ThreadStatusLine` family: subagent attention, running delegated tasks,
//! connection status, and settled / archived lifecycle controls.

use rune::{El, Tx, col, el, icon, row, text};
use rune_kit::ButtonVariant;
use viz_client::protocol::{
    Attention, ReleaseQueue, RetrySetup, RunStatus, Shelf, Standing, ThreadId, ThreadSummary,
    TriageAction,
};
use viz_transcript::present::{relative_ago, setup_failure_heading};

use crate::{
    app::Desktop,
    state::Status,
    theme::{ICON_MD, ICON_SMALL, S4, S6, S16, S20, Size, Theme},
    ui,
};

/// Fast pure check matching [`timeline_status`] without building any elements.
#[must_use]
pub fn has_timeline_status(m: &crate::state::Model) -> bool {
    let Some(selected) = m.selection.selected() else {
        return false;
    };
    if !matches!(m.connection.status, Status::Connected { .. }) {
        return true;
    }
    if m.summary(selected)
        .is_some_and(|summary| matches!(summary.shelf, Shelf::Settled | Shelf::Archived))
    {
        return true;
    }
    if m.thread_state()
        .is_some_and(|state| state.setup_failure.is_some() || state.held)
    {
        return true;
    }
    if has_delegated_work(m, selected) {
        return true;
    }
    crate::state::requests::pending(m).next().is_none()
        && m.cache()
            .workspace
            .children(selected, m.connection.environment.as_deref())
            .any(|thread| matches!(thread.attention, Some(Attention::Question)))
}

/// Renders the stack of active bottom-of-chat status lines for the currently
/// selected thread, or `None` when nothing needs attention or lifecycle chrome.
pub fn timeline_status(s: &Desktop, t: &Theme) -> Option<El> {
    let m = &s.model;
    let selected = m.selection.selected()?;
    let mut lines = Vec::new();

    if let Some(line) = attention_line(s, selected, t) {
        lines.push(line);
    }
    if let Some(line) = setup_line(s, selected, t) {
        lines.push(line);
    }
    if let Some(line) = queue_hold_line(s, selected, t) {
        lines.push(line);
    }
    if let Some(line) = work_line(s, selected, t) {
        lines.push(line);
    }
    if let Some(line) = sync_line(s, t) {
        lines.push(line);
    }
    if let Some(summary) = m.summary(selected)
        && let Some(line) = lifecycle_line(s, summary, t)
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

fn attention_line(s: &Desktop, selected: ThreadId, t: &Theme) -> Option<El> {
    let m = &s.model;
    if crate::state::requests::pending(m).next().is_some() {
        return None;
    }
    let waiting: Vec<&ThreadSummary> = m
        .cache()
        .workspace
        .children(selected, m.connection.environment.as_deref())
        .filter(|thread| matches!(thread.attention, Some(Attention::Question)))
        .collect();
    let first = *waiting.first()?;
    let title = if waiting.len() == 1 {
        "Subagent waiting".to_owned()
    } else {
        format!("{} subagents waiting", waiting.len())
    };
    let description = waiting
        .iter()
        .map(|child| child.title.as_str())
        .filter(|name| !name.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
    let target = first.id;
    Some(status_line(
        "status-subagent-attention",
        Some("alert"),
        icon_box(icon(&ui::THREAD, ICON_MD).color(t.info)),
        title,
        (!description.is_empty()).then_some(description),
        vec![inline_action(
            "open-subagent-attention",
            "Open question",
            false,
            move |s: &mut Desktop, tx: &mut Tx| {
                s.timeline_open_thread_link(target, None, tx);
            },
            t,
        )],
        t,
    ))
}

fn setup_line(s: &Desktop, selected: ThreadId, t: &Theme) -> Option<El> {
    let failure = s.model.thread_state()?.setup_failure.as_ref()?;
    let title = setup_failure_heading(failure.reason);
    let detail = failure.detail.trim();
    Some(status_line(
        "status-setup-failure",
        Some("alert"),
        icon_box(icon(&ui::CIRCLE_ALERT, ICON_MD).color(t.danger)),
        title.to_owned(),
        (!detail.is_empty()).then(|| detail.to_owned()),
        vec![inline_action(
            "retry-setup",
            "Retry setup",
            !s.model.connected(),
            move |s: &mut Desktop, tx: &mut Tx| {
                s.spawn_rpc_toast("Could not retry setup", Some(tx), move |live| async move {
                    live.client
                        .request(&RetrySetup { thread: selected })
                        .await
                        .map(drop)
                });
            },
            t,
        )],
        t,
    ))
}

fn queue_hold_line(s: &Desktop, selected: ThreadId, t: &Theme) -> Option<El> {
    let state = s.model.thread_state()?;
    if !state.held {
        return None;
    }
    let count = state.queue.len();
    let queued = if count == 1 { "input" } else { "inputs" };
    Some(status_line(
        "status-queue-held",
        Some("status"),
        icon_box(icon(&ui::CIRCLE_STOP, ICON_MD).color(t.warning)),
        "Queue held after an interrupt".to_owned(),
        Some(format!("{count} {queued} waiting for release")),
        vec![inline_action(
            "release-queue",
            "Release queue",
            !s.model.connected(),
            move |s: &mut Desktop, tx: &mut Tx| {
                s.spawn_rpc_toast(
                    "Could not release queue",
                    Some(tx),
                    move |live| async move {
                        live.client
                            .request(&ReleaseQueue { thread: selected })
                            .await
                            .map(drop)
                    },
                );
            },
            t,
        )],
        t,
    ))
}

fn has_delegated_work(m: &crate::state::Model, selected: ThreadId) -> bool {
    m.delegated()
        .iter()
        .any(|child| child.parent == selected && !child.status.is_settled())
}

fn work_line(s: &Desktop, selected: ThreadId, t: &Theme) -> Option<El> {
    let m = &s.model;
    if !has_delegated_work(m, selected) {
        return None;
    }
    let active: Vec<_> = m
        .cache()
        .workspace
        .subagents(selected, m.connection.environment.as_deref())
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
    let (first, status) = *active.first()?;
    let title = if active.len() == 1 {
        if status == RunStatus::Running {
            "Subagent running".to_owned()
        } else {
            "Subagent queued".to_owned()
        }
    } else {
        format!("{} subagents running", active.len())
    };
    let description = active
        .iter()
        .map(|(child, _)| child.title)
        .filter(|name| !name.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
    let mut actions = Vec::new();
    if active.len() == 1 {
        if first.can_open {
            let child = first.id;
            let env = first.environment.map(str::to_owned);
            actions.push(inline_action(
                "open-delegated-task",
                "Open",
                false,
                move |s: &mut Desktop, tx: &mut Tx| {
                    s.timeline_open_thread_link(child, env.clone(), tx);
                },
                t,
            ));
        }
        if !m.busy() {
            let task_id = first.id;
            actions.push(inline_action(
                "stop-delegated-task",
                "Stop",
                !m.connected(),
                move |s: &mut Desktop, tx: &mut Tx| {
                    s.timeline_cancel_child(task_id, tx);
                },
                t,
            ));
        }
    }
    Some(status_line(
        "status-background-work",
        Some("status"),
        icon_box(ui::radar(ICON_SMALL, t.muted, t)),
        title,
        (!description.is_empty()).then_some(description),
        actions,
        t,
    ))
}

fn sync_line(s: &Desktop, t: &Theme) -> Option<El> {
    match &s.model.connection.status {
        Status::Connected { .. } => None,
        Status::Connecting => Some(status_line(
            "status-sync",
            Some("status"),
            icon_box(icon(&ui::REFRESH_CW, ICON_MD).color(t.muted)),
            "Connecting…".to_owned(),
            None,
            Vec::new(),
            t,
        )),
        Status::Error(reason) | Status::Incompatible(reason) => {
            let detail = reason.trim();
            Some(status_line(
                "status-sync",
                Some("alert"),
                icon_box(icon(&ui::CIRCLE_ALERT, ICON_MD).color(t.warning)),
                if matches!(s.model.connection.status, Status::Incompatible(_)) {
                    "Incompatible protocol"
                } else {
                    "Offline"
                }
                .to_owned(),
                (!detail.is_empty()).then(|| detail.to_owned()),
                Vec::new(),
                t,
            ))
        }
    }
}

fn lifecycle_line(s: &Desktop, summary: &ThreadSummary, t: &Theme) -> Option<El> {
    let m = &s.model;
    let now = m.clock_ms();
    let thread = summary.id;
    let disabled = !m.connected();

    match summary.shelf {
        Shelf::Settled => {
            let label = match summary.lifecycle.standing {
                Standing::Settled { at, .. } if at > 0 && now > 0 => {
                    format!("Settled {}", relative_ago(at, now))
                }
                _ => "Settled".to_owned(),
            };
            Some(status_line(
                "status-lifecycle-settled",
                None,
                icon_box(icon(&ui::CIRCLE_CHECK, ICON_MD).color(t.muted)),
                label,
                None,
                vec![triage_action(
                    "unsettle-thread",
                    "Un-settle",
                    thread,
                    TriageAction::Reopen,
                    disabled,
                    t,
                )],
                t,
            ))
        }
        Shelf::Archived => Some(status_line(
            "status-lifecycle-archived",
            None,
            icon_box(icon(&ui::ARCHIVE, ICON_MD).color(t.muted)),
            "Archived".to_owned(),
            None,
            vec![triage_action(
                "unarchive-thread",
                "Unarchive",
                thread,
                TriageAction::Unarchive,
                disabled,
                t,
            )],
            t,
        )),
        Shelf::Working | Shelf::Active => None,
    }
}

fn triage_action(
    key: &'static str,
    label: &'static str,
    thread: ThreadId,
    action: TriageAction,
    disabled: bool,
    t: &Theme,
) -> El {
    inline_action(
        key,
        label,
        disabled,
        move |s: &mut Desktop, tx: &mut Tx| {
            s.sidebar_triage(thread, action.clone(), None, tx);
        },
        t,
    )
}

fn icon_box(glyph: El) -> El {
    el().size(S16, S16).center().a11y_hidden().child(glyph)
}

fn status_line(
    key: &'static str,
    role: Option<&'static str>,
    lead: El,
    title: String,
    description: Option<String>,
    actions: Vec<El>,
    t: &Theme,
) -> El {
    let mut summary = row()
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .gap(S6)
        .center_y()
        .child(lead)
        .child(text(title).font(t.small_medium).color(t.text).truncate());
    if let Some(desc) = description {
        summary = summary.child(
            text(desc)
                .font(t.small)
                .color(t.muted)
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
        .py(crate::theme::S4)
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
    t: &Theme,
) -> El {
    rune_kit::Button::new(label)
        .variant(ButtonVariant::Outline)
        .control_size(Size::Micro.kit())
        .disabled(disabled)
        .on_press_tx(on_press)
        .build(&t.kit)
        .key(key)
}
