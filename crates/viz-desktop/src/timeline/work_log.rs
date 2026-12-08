//! Nested work-group summary headers and indented work-log rows (`Ran ...`,
//! `Thought for 11s`, `Read [Material icon] FILE.md #L1-51`, `Edited ...`)
//! driven by [`viz_transcript::present`].

use rune::{El, Icon, Tx, col, el, icon, row, text};
use rune_kit::{ButtonVariant, ProgressCircle};
use viz_transcript::present::{
    ToolAction, describe_tool, format_clock_hm, format_session_reference, format_thought_label,
};

use super::{file_preview, inspector, lane, subagents};
use crate::{
    app::Desktop,
    motion,
    state::{TimeSpan, TimelineItem, ToolBadge, ToolRow, WorkGroup, subagent_call},
    theme::{
        self, HAIRLINE, ICON_MD, ICON_SMALL, RADIUS_SM, S2, S4, S6, S12, S16, S24, S32, Size, Theme,
    },
    ui,
};

/// Expanded detail row paired beneath a work-log entry header in the flat
/// timeline growth stack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryDetail {
    /// Fold-gliding tool inspector row.
    ToolInspector,
    /// Fold-gliding reasoning trace inspector row.
    ThoughtInspector,
    /// Compact streaming reasoning preview shown while the thought row is
    /// collapsed.
    ThoughtPreview,
}

/// Whether a work-log row expands into an inspector, and whether it is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Expansion {
    Fixed,
    Collapsed,
    Expanded,
}

impl Expansion {
    fn of(expandable: bool, desktop: &Desktop, key: &str) -> Self {
        if !expandable {
            Self::Fixed
        } else if desktop.model.is_fold_open(key, false) {
            Self::Expanded
        } else {
            Self::Collapsed
        }
    }
}

/// A work-log entry: one reasoning trace or tool call inside a work burst.
#[derive(Debug, Clone, Copy)]
pub enum WorkEntry<'a> {
    Thought {
        key: &'a str,
        /// The trimmed reasoning text (empty when redacted).
        body: &'a str,
        span: TimeSpan,
    },
    Tool(&'a ToolRow),
}

impl<'a> WorkEntry<'a> {
    /// The work-log view of `item`, if it is a thought or tool call.
    pub fn of(item: &'a TimelineItem) -> Option<Self> {
        if let TimelineItem::Thinking {
            key,
            text,
            started_at,
            ended_at,
            ..
        } = item
        {
            Some(Self::Thought {
                key,
                body: text.trim(),
                span: TimeSpan {
                    started_at: *started_at,
                    ended_at: *ended_at,
                },
            })
        } else if let TimelineItem::Tool(tool) = item {
            Some(Self::Tool(tool))
        } else {
            None
        }
    }

    /// Whether the entry is still actively streaming or running.
    pub const fn is_live(self, streaming: bool) -> bool {
        streaming
            || matches!(self, Self::Tool(tool) if matches!(tool.status, ToolBadge::Pending | ToolBadge::Running))
    }

    /// The detail row shown beneath the entry: its inspector when expanded, or
    /// a live preview while a collapsed thought streams.
    pub fn detail(self, desktop: &Desktop, streaming: bool) -> Option<EntryDetail> {
        match self {
            Self::Thought { key, body, .. } => {
                match Expansion::of(!body.is_empty(), desktop, key) {
                    Expansion::Expanded => Some(EntryDetail::ThoughtInspector),
                    Expansion::Collapsed if streaming => Some(EntryDetail::ThoughtPreview),
                    Expansion::Collapsed | Expansion::Fixed => None,
                }
            }
            Self::Tool(tool) => {
                let subagent = subagent_call(tool).is_some() && tool.status != ToolBadge::Failed;
                let expansion = Expansion::of(inspector::has_inspector(tool), desktop, &tool.key);
                (!subagent && expansion == Expansion::Expanded)
                    .then_some(EntryDetail::ToolInspector)
            }
        }
    }

    /// The indented `WorkLogRow` header as a direct row of the timeline's flat
    /// growth stack.
    pub fn header_row(self, desktop: &Desktop, streaming: bool, theme: &Theme) -> El {
        match self {
            Self::Thought { key, body, span } => {
                let duration_ms = span.duration_ms().or_else(|| {
                    streaming
                        .then(|| span.elapsed_ms(desktop.model.disclosure.tool_clock))
                        .flatten()
                });
                let header = ThoughtHeader {
                    key,
                    label: format_thought_label(duration_ms, streaming),
                    ended_at: span.ended_at,
                    streaming,
                    expansion: Expansion::of(!body.is_empty(), desktop, key),
                };
                lane(
                    col()
                        .key(key.to_owned())
                        .w_full()
                        .pb(S2)
                        .child(header.build(theme)),
                )
            }
            Self::Tool(tool) => match subagent_call(tool) {
                Some(call) if tool.status != ToolBadge::Failed => {
                    lane(col().key(tool.key.clone()).w_full().pl(S32).pb(S2).child(
                        subagents::subagent_interaction_row(desktop, tool, call, theme),
                    ))
                }
                Some(_) | None => {
                    let expansion =
                        Expansion::of(inspector::has_inspector(tool), desktop, &tool.key);
                    lane(
                        col()
                            .key(tool.key.clone())
                            .w_full()
                            .pb(S2)
                            .child(tool_header(desktop, tool, expansion, theme)),
                    )
                }
            },
        }
    }

    /// The expanded tool or reasoning inspector as a fold-gliding row.
    pub fn inspector_row(self, desktop: &Desktop, streaming: bool, theme: &Theme) -> El {
        let inspector = match self {
            Self::Thought { key, body, .. } => {
                inspector::thought_inspector(desktop, key, body, streaming, theme)
            }
            Self::Tool(tool) => inspector::tool_inspector(desktop, tool, theme),
        };
        motion::fold_row(lane(inspector))
    }

    /// The compact streaming preview beneath a collapsed live thought; empty
    /// for tool calls.
    pub fn preview_row(self, theme: &Theme) -> El {
        let Self::Thought { key, body, .. } = self else {
            return el();
        };
        lane(
            col()
                .key(format!("{key}-live-preview"))
                .w_full()
                .pl(S32 + S12)
                .pb(S4)
                .child(inspector::thought_preview(body, theme)),
        )
    }
}

/// Renders one collapsible work-group header (`"Explored files, ran commands
/// ∨"`), nested under the turn header.
pub fn work_group_header_row(
    desktop: &Desktop,
    group: &WorkGroup,
    default_open: bool,
    theme: &Theme,
) -> El {
    let open = desktop.model.is_fold_open(&group.key, default_open);
    let header_key = format!("{}-head", group.key);
    let toggle_key = group.key.clone();
    let anchor = header_key.clone();
    let clock = group.ended_at.and_then(format_clock_hm);

    let base = row()
        .key(header_key)
        .w_full()
        .min_h(S24)
        .pl(S16)
        .pr(S4)
        .py(S2)
        .gap(S6)
        .center_y()
        .radius(RADIUS_SM);
    let mut trigger = ui::disclosure(base, open, theme)
        .hover(rune::Color::TRANSPARENT)
        .label(group.summary.clone())
        .on_press_tx(super::toggle_fold(toggle_key, default_open, Some(anchor)))
        .child(
            row()
                .gap(S4)
                .center_y()
                .shrink()
                .min_w(0.0)
                .child(
                    text(group.summary.clone())
                        .font(theme.ui)
                        .color(theme.muted)
                        .group_color(theme.text)
                        .shrink()
                        .min_w(0.0)
                        .truncate(),
                )
                .child(ui::disclosure_chevron(open, ICON_SMALL, theme)),
        )
        .child(rune::spacer());

    if group.failures > 0 {
        trigger = trigger.child(
            text(format!("{} failed", group.failures))
                .key("failures")
                .font(theme.micro)
                .color(theme.danger),
        );
    }
    if let Some(clock) = clock {
        trigger = trigger.child(
            text(clock)
                .key("clock")
                .font(theme.micro)
                .color(theme.faint)
                .group_opacity(0.0, 1.0),
        );
    }

    lane(col().key(group.key.clone()).w_full().pb(S2).child(trigger))
}

/// A reasoning trace's work-log header (`Thought for 11s`).
struct ThoughtHeader<'a> {
    key: &'a str,
    label: String,
    ended_at: Option<i64>,
    streaming: bool,
    expansion: Expansion,
}

impl ThoughtHeader<'_> {
    #[expect(
        clippy::too_many_lines,
        reason = "the work-log builder composes its steps, grouping, and status marks as one list"
    )]
    fn build(self, theme: &Theme) -> El {
        let expandable = self.expansion != Expansion::Fixed;
        let header_key = format!("{}-row", self.key);
        let mut lead = row()
            .gap(S6)
            .center_y()
            .shrink()
            .min_w(0.0)
            .child(
                icon(&ui::BRAIN, ICON_MD)
                    .color(if self.streaming {
                        theme.muted
                    } else {
                        theme.faint
                    })
                    .group_color(theme.text)
                    .a11y_hidden(),
            )
            .child(
                text(self.label.clone())
                    .font(theme.ui)
                    .color(if expandable || self.streaming {
                        theme.muted
                    } else {
                        theme.faint
                    })
                    .group_color(theme.text)
                    .shrink()
                    .min_w(0.0)
                    .truncate(),
            );
        if expandable {
            let open = self.expansion == Expansion::Expanded;
            lead = lead.child(ui::disclosure_chevron(open, ICON_SMALL, theme));
        }

        let mut head = row()
            .key(header_key.clone())
            .w_full()
            .min_h(S24)
            .pl(S32)
            .pr(S4)
            .py(S2)
            .gap(S6)
            .center_y()
            .radius(RADIUS_SM)
            .child(lead)
            .child(rune::spacer());

        if let Some(clock) = self.ended_at.and_then(format_clock_hm) {
            head = head.child(
                text(clock)
                    .font(theme.micro)
                    .color(theme.faint)
                    .group_opacity(0.0, 1.0),
            );
        }
        if expandable {
            head = ui::disclosure(head, self.expansion == Expansion::Expanded, theme)
                .hover(rune::Color::TRANSPARENT)
                .label(self.label)
                .on_press_tx(super::toggle_fold(
                    self.key.to_owned(),
                    false,
                    Some(header_key),
                ));
        }
        head
    }
}

fn action_icon(action: ToolAction) -> &'static Icon {
    match action {
        ToolAction::Read => &ui::EYE,
        ToolAction::Edit | ToolAction::Write | ToolAction::Move => &ui::COMPOSE,
        ToolAction::Delete => &ui::TRASH,
        ToolAction::Command => &ui::TERMINAL,
        ToolAction::Search => &ui::SEARCH,
        ToolAction::Fetch => &ui::GLOBE,
        ToolAction::Other => &ui::WRENCH,
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "one tool lead row composes its icon, name, and status summary"
)]
fn tool_lead(
    tool: &ToolRow,
    pres: &viz_transcript::present::ToolPresentation,
    full_label: &str,
    expansion: Expansion,
    theme: &Theme,
) -> El {
    let failed = tool.status == ToolBadge::Failed;
    let running = tool.status == ToolBadge::Running;
    let icon_color = if failed {
        theme.danger
    } else if running {
        theme.muted
    } else {
        theme.faint
    };
    let mut lead = row()
        .gap(S6)
        .center_y()
        .shrink()
        .min_w(0.0)
        .child(
            icon(action_icon(pres.action), ICON_MD)
                .color(icon_color)
                .group_color(if failed { theme.danger } else { theme.text })
                .a11y_hidden(),
        )
        .child(
            text(pres.verb.clone())
                .font(theme.ui)
                .color(if failed { theme.danger } else { theme.muted })
                .group_color(if failed { theme.danger } else { theme.text }),
        );

    if let Some(file_path) = &pres.file_path {
        lead = lead.child(
            icon(ui::file_icon(file_path), ICON_MD)
                .key("file-icon")
                .color(theme.muted)
                .a11y_hidden(),
        );
    }

    // A live tool's target, range, and stats arrive as it runs; keys keep
    // each piece from taking over a neighbor's identity as they appear.
    if let Some(target_text) = &pres.target {
        let mut target_el = text(target_text.clone())
            .key("target")
            .font(if pres.mono_target {
                theme.mono_small
            } else {
                theme.ui
            })
            .color(if pres.file_path.is_some() {
                theme.text_secondary
            } else {
                theme.muted
            })
            .group_color(theme.text)
            .shrink()
            .min_w(0.0)
            .truncate();
        target_el = match &pres.tooltip {
            Some(tip) => target_el.help(tip.clone()),
            None => target_el.help_when_truncated(full_label.to_owned()),
        };
        lead = lead.child(target_el);
    }

    if let Some(range) = &pres.line_range {
        lead = lead.child(
            text(range.clone())
                .key("range")
                .font(theme.small)
                .color(theme.faint),
        );
    }
    if tool.record.diffs().next().is_some() {
        let mut added = 0_u32;
        let mut removed = 0_u32;
        for diff in tool.record.diffs() {
            added = added.saturating_add(diff.added);
            removed = removed.saturating_add(diff.removed);
        }
        lead = lead.child(ui::diff_stat(added, removed, theme));
    }
    if expansion != Expansion::Fixed {
        let open = expansion == Expansion::Expanded;
        lead = lead.child(ui::disclosure_chevron(open, ICON_SMALL, theme));
    }
    lead
}

fn tool_header(desktop: &Desktop, tool: &ToolRow, expansion: Expansion, theme: &Theme) -> El {
    let thread_state = desktop.model.thread_state();
    let cwd = thread_state.map(|state| state.cwd.as_str());
    let subagents = thread_state.map_or(&[][..], |state| state.subagents.as_slice());
    let pres = describe_tool(&tool.record, cwd);
    let full_label = pres.label();
    let header_key = format!("{}-row", tool.key);
    let mut lead = tool_lead(tool, &pres, &full_label, expansion, theme);
    for session_id in tool.record.sessions() {
        lead = lead.child(
            rune_kit::Badge::new(format_session_reference(session_id, subagents))
                .build(&theme.kit)
                .key(format!("session-{session_id}")),
        );
    }

    let mut head = row()
        .key(header_key)
        .w_full()
        .min_h(S24)
        .pl(S32)
        .pr(S4)
        .py(S2)
        .gap(S6)
        .center_y()
        .radius(RADIUS_SM)
        .child(lead)
        .child(rune::spacer());

    if let Some(status_el) = tool_status_meta(tool, desktop.model.disclosure.tool_clock, theme) {
        head = head.child(status_el);
    }
    if let Some(clock) = tool
        .record
        .ended_at
        .or(tool.record.started_at)
        .and_then(format_clock_hm)
    {
        head = head.child(
            text(clock)
                .key("clock")
                .font(theme.micro)
                .color(theme.faint)
                .group_opacity(0.0, 1.0),
        );
    }
    head = attach_tool_header_action(head, tool, &full_label, expansion, theme);
    wrap_subagent_cancel_actions(head, desktop, tool, subagents, theme)
}

fn attach_tool_header_action(
    head: El,
    tool: &ToolRow,
    full_label: &str,
    expansion: Expansion,
    theme: &Theme,
) -> El {
    if expansion != Expansion::Fixed {
        return ui::disclosure(head, expansion == Expansion::Expanded, theme)
            .hover(rune::Color::TRANSPARENT)
            .label(full_label)
            .on_press_tx(super::toggle_fold(
                tool.key.clone(),
                false,
                Some(format!("{}-row", tool.key)),
            ));
    }
    let Some(target) = &tool.target else {
        return head;
    };
    let preview_path = target.path.clone();
    let preview_lines = file_preview::line_range(target.location);
    head.role("button")
        .label(format!("Preview {full_label}"))
        .hover(theme.hover_wash)
        .hover_group()
        .focusable(true)
        .focus_ring(HAIRLINE, -HAIRLINE, theme.accent)
        .on_press_tx(move |desktop: &mut Desktop, tx: &mut Tx| {
            desktop.timeline_open_file_preview(preview_path.clone(), preview_lines, tx);
        })
        .child(file_preview::row_preview_cue(theme))
}

fn wrap_subagent_cancel_actions(
    head: El,
    desktop: &Desktop,
    tool: &ToolRow,
    subagents: &[viz_client::protocol::SubagentInfo],
    theme: &Theme,
) -> El {
    let cancellable: Vec<String> = tool
        .record
        .sessions()
        .filter(|session_id| {
            subagents
                .iter()
                .any(|info| info.session_id == *session_id && info.can_cancel)
        })
        .map(str::to_owned)
        .collect();
    if cancellable.is_empty() || !desktop.model.connected() {
        return head;
    }

    let mut line = row()
        .w_full()
        .gap(S4)
        .center_y()
        .child(head.grow(1.0).shrink().min_w(0.0));
    for session_id in cancellable {
        let cancel_id = session_id.clone();
        line = line.child(
            rune_kit::Button::new("Cancel")
                .variant(ButtonVariant::GhostMuted)
                .control_size(Size::Micro.kit())
                .icon(&ui::CIRCLE_STOP)
                .on_press_tx(move |desktop: &mut Desktop, tx: &mut Tx| {
                    desktop.timeline_cancel_subagent(cancel_id.clone(), tx);
                })
                .build(&theme.kit)
                .key(format!("cancel-subagent-{session_id}")),
        );
    }
    line
}

/// Fixed `24×24pt` centered leading icon slot for subagent rows.
pub fn icon_slot(glyph: El) -> El {
    el().size(S24, S24).center().a11y_hidden().child(glyph)
}

/// Trailing live spinner, timeout ring, or failure status tag on a tool row.
///
/// Keyed by state so a spinner swaps for a failure tag instead of morphing
/// into it, and so siblings after it keep their identity when it clears.
pub fn tool_status_meta(tool: &ToolRow, now: i64, theme: &Theme) -> Option<El> {
    let status = match tool.status {
        ToolBadge::Running if tool.timeout_ms.is_some() => tool.timeout_ms.map(|limit| {
            let label = format!("Timeout: {}", theme::duration(limit));
            tool.record.started_at.map_or_else(
                || {
                    icon(&ui::TIMER, ICON_SMALL)
                        .color(theme.muted)
                        .help(label.clone())
                },
                |start| {
                    let elapsed = u64::try_from(now.saturating_sub(start)).unwrap_or_default();
                    ProgressCircle::new(theme::fraction(elapsed, limit))
                        .size(ICON_SMALL)
                        .label("Command time limit")
                        .build(&theme.kit)
                        .help(label.clone())
                },
            )
        }),
        ToolBadge::Running => Some(ui::spinner(theme)),
        ToolBadge::Pending => Some(text("Queued").font(theme.micro).color(theme.faint)),
        ToolBadge::Abandoned => Some(text("Stopped").font(theme.micro).color(theme.faint)),
        ToolBadge::Failed => {
            let msg = tool
                .exit_code
                .filter(|&code| code != 0)
                .map_or_else(|| "Failed".to_owned(), |code| format!("Exit {code}"));
            Some(text(msg).font(theme.micro).color(theme.danger))
        }
        ToolBadge::Done => None,
    };
    status.map(|status| status.key(format!("status-{:?}", tool.status)))
}
