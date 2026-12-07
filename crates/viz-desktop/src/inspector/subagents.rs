//! Inspector subagents section: delegated tasks and local child threads with
//! live status, attention indicators, inline stop actions, and hover previews.

use std::time::Duration;

use rune::{El, Tx, col, row, text};
use rune_kit::{IconButtonVariant, Placement};
use viz_client::{
    protocol::{ThreadId, ThreadSummary},
    triage::{Attention, ThreadTriage as _},
};
use viz_transcript::present::delegation_preview;

use super::collapsible_section;
use crate::{
    app::Desktop,
    state::AgentStanding,
    theme::{S4, S8, S12, Size, Theme},
    ui,
};

/// Fixed width of the fallback hover preview card for remote or non-local
/// subagents (matches sidebar hover cards).
const PREVIEW_WIDTH: f32 = 248.0;

pub(super) fn section(
    desktop: &Desktop,
    id: ThreadId,
    theme: &Theme,
    layer: &mut Vec<El>,
) -> Option<El> {
    let model = &desktop.model;
    let mut rows = Vec::new();
    let mut active_count = 0usize;

    for child in model
        .cache
        .workspace
        .subagents(id, model.connection.environment.as_deref())
    {
        let standing = AgentStanding::for_subagent(child.delivery, child.summary);
        active_count += usize::from(standing.active());
        rows.push(
            SubagentRow {
                key: format!("details-{id}-thread-{}", child.id),
                title: child.title,
                standing,
                subtitle: child.delivery.and_then(delegation_preview),
                target: child
                    .can_open
                    .then(|| (child.id, child.environment.map(str::to_owned))),
                child: child.summary,
                environment: child.delivery.map(|delivery| delivery.environment.as_str()),
                cancel_subagent: (standing.active() && child.delivery.is_some())
                    .then_some(child.id),
            }
            .build(desktop, theme, layer),
        );
    }

    if rows.is_empty() {
        return None;
    }

    let badge = if active_count > 0 {
        format!("{active_count} active · {}", rows.len())
    } else {
        rows.len().to_string()
    };
    let trailing = text(badge)
        .font(theme.mono_micro)
        .color(if active_count > 0 {
            theme.accent_text
        } else {
            theme.faint
        })
        .pr(S4);

    Some(collapsible_section(
        desktop,
        "inspector-subagents",
        "Subagents",
        true,
        Some(trailing),
        rows,
        theme,
    ))
}

struct SubagentRow<'a> {
    key: String,
    title: &'a str,
    standing: AgentStanding,
    subtitle: Option<&'a str>,
    target: Option<(ThreadId, Option<String>)>,
    child: Option<&'a ThreadSummary>,
    environment: Option<&'a str>,
    cancel_subagent: Option<ThreadId>,
}

impl SubagentRow<'_> {
    fn status_display(&self, theme: &Theme) -> (&'static str, rune::Color, bool) {
        let waiting = self
            .child
            .is_some_and(|child| matches!(child.attention(), Some(Attention::Question)));
        if waiting {
            return ("Waiting", theme.info, true);
        }
        let ink = match self.standing {
            AgentStanding::Working | AgentStanding::Question => theme.accent,
            AgentStanding::Failed => theme.danger,
            AgentStanding::Done => theme.success,
            AgentStanding::Queued | AgentStanding::Stopped => theme.muted,
        };
        (self.standing.label(true), ink, false)
    }

    fn subtitle_text(&self, desktop: &Desktop) -> Option<String> {
        let remote_env = self
            .environment
            .filter(|env| Some(*env) != desktop.model.connection.environment.as_deref());
        let branch = self.child.and_then(|child| {
            child
                .worktree
                .as_ref()
                .and_then(|worktree| worktree.branch.as_deref())
                .or_else(|| {
                    desktop
                        .model
                        .cache
                        .project(child.project.as_deref()?)?
                        .branch
                        .as_deref()
                })
        });
        match (remote_env, branch.or(self.subtitle)) {
            (Some(env), Some(detail)) => Some(format!("{env} · {detail}")),
            (Some(env), None) => Some(env.to_owned()),
            (None, Some(detail)) => Some(detail.to_owned()),
            (None, None) => None,
        }
    }

    fn preview_card(
        &self,
        desktop: &Desktop,
        status_word: &'static str,
        ink: rune::Color,
        theme: &Theme,
    ) -> El {
        self.child.map_or_else(
            || {
                col()
                    .w(PREVIEW_WIDTH)
                    .padding(S12)
                    .gap(S8)
                    .child(
                        text(self.title)
                            .font(theme.panel_row)
                            .color(theme.text_strong)
                            .wrap()
                            .max_lines(3),
                    )
                    .child(text(status_word).font(theme.small).color(ink))
                    .children(
                        self.environment
                            .map(|env| text(env).font(theme.small).color(theme.muted)),
                    )
                    .children(self.subtitle.map(|summary| {
                        text(summary)
                            .font(theme.small)
                            .color(theme.muted)
                            .wrap()
                            .max_lines(3)
                    }))
            },
            |child| crate::sidebar::thread_preview(desktop, child, desktop.model.clock_ms(), theme),
        )
    }

    fn build(self, desktop: &Desktop, theme: &Theme, layer: &mut Vec<El>) -> El {
        let (status_word, ink, waiting_question) = self.status_display(theme);
        let mark = self
            .child
            .map_or(&ui::BOT, |child| ui::harness_icon(&child.harness));

        // Keyed so the status word keeps its identity as the dot or spinner
        // in front of it comes and goes.
        let mut status = row().gap(S4).center_y();
        if waiting_question {
            status = status.child(ui::dot(theme.info).key("question"));
        } else if self.standing == AgentStanding::Working {
            status = status.child(ui::spinner(theme).key("working"));
        }
        status = status.child(text(status_word).key("word").font(theme.micro).color(ink));

        if let Some(task_id) = self.cancel_subagent
            && desktop.model.connected()
        {
            status = status.child(
                rune_kit::IconButton::new(&ui::STOP)
                    .help("Stop subagent")
                    .variant(IconButtonVariant::GhostMuted)
                    .control_size(Size::Micro.kit())
                    .on_press_tx(move |desktop: &mut Desktop, tx: &mut Tx| {
                        desktop.timeline_cancel_child(task_id, tx);
                    })
                    .build(&theme.kit)
                    .key(format!("{}-stop", self.key))
                    .group_opacity(0.50, 1.0),
            );
        }

        let mut row_builder = ui::list_row(&self.key, self.title)
            .leading_icon(mark)
            .trailing(status);
        if let Some(subtitle) = self.subtitle_text(desktop) {
            row_builder = row_builder.subtitle(subtitle);
        }
        if let Some((thread, environment)) = self.target.clone() {
            row_builder = row_builder.on_press_tx(move |desktop: &mut Desktop, tx| {
                desktop.widgets.subagent_hover = None;
                desktop.timeline_open_thread_link(thread, environment.clone(), tx);
            });
        }
        let hovered = desktop.widgets.subagent_hover.as_deref() == Some(self.key.as_str());
        let key = self.key.clone();
        let trigger = row_builder
            .build(theme)
            .hover_delays(Duration::from_millis(450), Duration::ZERO)
            .on_hover_change(move |desktop: &mut Desktop, inside, _| {
                if inside {
                    desktop.widgets.subagent_hover = Some(key.clone());
                } else if desktop.widgets.subagent_hover.as_deref() == Some(key.as_str()) {
                    desktop.widgets.subagent_hover = None;
                }
            });
        crate::sidebar::wrap_hover_card(
            format!("{}-preview", self.key),
            trigger,
            Placement::Left,
            hovered,
            || self.preview_card(desktop, status_word, ink, theme),
            theme,
            layer,
        )
    }
}
