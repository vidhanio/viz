//! Inspector subagents section: delegated tasks and local child threads with
//! live status, attention indicators, inline stop actions, and hover previews.

use std::time::Duration;

use rune::{El, Tx, col, row, text};
use rune_kit_core::{IconButtonVariant, Placement};
use viz_client::{
    protocol::ThreadId,
    triage::{Attention, ThreadTriage as _},
    workspace::Subagent,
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

    for child in model.core.subagents(id) {
        let standing = child.standing();
        active_count += usize::from(standing.active());
        rows.push(
            SubagentRow {
                key: format!("details-{id}-thread-{}", child.target.1),
                standing,
                subtitle: child.delivery.and_then(delegation_preview),
                agent: child,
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
    agent: Subagent<'a>,
    standing: AgentStanding,
    subtitle: Option<&'a str>,
}

impl SubagentRow<'_> {
    fn status_display(&self, theme: &Theme) -> (&'static str, rune::Color, bool) {
        let waiting = self
            .agent
            .summary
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
        let remote_env = self.agent.target.0.remote_from(desktop.model.core.owner());
        let branch = self.agent.summary.and_then(|child| {
            child
                .worktree
                .as_ref()
                .and_then(|worktree| worktree.head.branch())
                .or_else(|| {
                    desktop
                        .model
                        .core
                        .replica(&self.agent.target.0)
                        .project(child.project.as_deref()?)?
                        .head
                        .branch()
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
        self.agent.summary.map_or_else(
            || {
                col()
                    .w(PREVIEW_WIDTH)
                    .padding(S12)
                    .gap(S8)
                    .child(
                        text(self.agent.title)
                            .font(theme.panel_row)
                            .color(theme.text_strong)
                            .wrap()
                            .max_lines(3),
                    )
                    .child(text(status_word).font(theme.small).color(ink))
                    .children(
                        self.agent
                            .target
                            .0
                            .name()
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
            |child| crate::sidebar::thread_preview(desktop, child, theme),
        )
    }

    fn stop_button(&self, desktop: &Desktop, theme: &Theme) -> Option<El> {
        let task_id = self.agent.target.1;
        (self.standing.active() && self.agent.delivery.is_some() && desktop.model.connected()).then(
            || {
                rune_kit_core::IconButton::new(&ui::STOP)
                    .help("Stop subagent")
                    .variant(IconButtonVariant::GhostMuted)
                    .control_size(Size::Micro.kit())
                    .on_press(move |desktop: &mut Desktop, tx: &mut Tx| {
                        desktop.timeline_cancel_child(task_id, tx);
                    })
                    .build(&theme.kit)
                    .key(format!("{}-stop", self.key))
                    .group_opacity(0.50, 1.0)
            },
        )
    }

    fn build(self, desktop: &Desktop, theme: &Theme, layer: &mut Vec<El>) -> El {
        let (status_word, ink, waiting_question) = self.status_display(theme);
        let mark = self
            .agent
            .summary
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

        let task_id = self.agent.target.1;
        let mut row_builder = ui::list_row(&self.key, self.agent.title)
            .leading_icon(mark)
            .trailing(status.children(self.stop_button(desktop, theme)));
        if let Some(subtitle) = self.subtitle_text(desktop) {
            row_builder = row_builder.subtitle(subtitle);
        }
        if self.agent.can_open {
            let environment = self
                .agent
                .target
                .0
                .remote_from(desktop.model.core.owner())
                .map(str::to_owned);
            row_builder = row_builder.on_press(move |desktop: &mut Desktop, tx: &mut Tx| {
                desktop.widgets.subagent_hover = None;
                desktop.timeline_open_thread_link(task_id, environment.clone(), tx);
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
