//! Nested work-group summary headers and indented work-log rows (`Ran ...`,
//! `Thought for 11s`, `Read [Material icon] FILE.md #L1-51`, `Edited ...`)
//! driven by [`viz_transcript::present`].

use rune::{El, Icon, Tx, col, el, icon, row, text};
use rune_kit::ProgressCircle;
use viz_transcript::present::{ToolAction, describe_tool, format_clock_hm, format_thought_label};

use super::{file_preview, inspector, lane, subagents};
use crate::{
    app::Desktop,
    motion,
    state::{TimelineItem, ToolBadge, ToolRow, WorkGroup, subagent_call},
    theme::{self, HAIRLINE, ICON_MD, ICON_SMALL, RADIUS_SM, S2, S4, S6, S16, S24, S32, Theme},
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

/// Returns the optional detail row variant for a work-log entry when its
/// inspector is expanded or when a streaming thought shows its live preview.
pub fn entry_detail(
    desktop: &Desktop,
    item: &TimelineItem,
    streaming: bool,
) -> Option<EntryDetail> {
    match item {
        TimelineItem::Thinking {
            key, text: body, ..
        } => {
            let expandable = !body.trim().is_empty();
            if expandable && desktop.model.is_fold_open(key, false) {
                Some(EntryDetail::ThoughtInspector)
            } else if streaming && expandable {
                Some(EntryDetail::ThoughtPreview)
            } else {
                None
            }
        }
        TimelineItem::Tool(tool) => match subagent_call(tool) {
            Some(_) if tool.status != ToolBadge::Failed => None,
            _ => (inspector::has_inspector(tool) && desktop.model.is_fold_open(&tool.key, false))
                .then_some(EntryDetail::ToolInspector),
        },
        _ => None,
    }
}

/// Renders one collapsible work-group header (`"Explored files, ran commands
/// ∨"`), nested under the turn header.
pub fn work_group_header_row(
    desktop: &Desktop,
    group: &WorkGroup,
    default_open: bool,
    in_fold: bool,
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

    let row_el = lane(col().key(group.key.clone()).w_full().pb(S2).child(trigger));
    if in_fold {
        motion::fold_row(row_el)
    } else {
        row_el
    }
}

/// Renders one indented `WorkLogRow` header as a direct row of the timeline's
/// flat growth stack.
pub fn entry_header_row(
    desktop: &Desktop,
    item: &TimelineItem,
    streaming: bool,
    in_fold: bool,
    theme: &Theme,
) -> El {
    let row_el = match item {
        TimelineItem::Thinking {
            key,
            text: body,
            started_at,
            ended_at,
            ..
        } => {
            let trimmed = body.trim();
            let expandable = !trimmed.is_empty();
            let open = expandable && desktop.model.is_fold_open(key, false);
            let duration_ms = match (*started_at, *ended_at) {
                (Some(start), Some(end)) if end >= start => Some(end - start),
                (Some(start), None) if streaming => Some(
                    desktop
                        .model
                        .disclosure
                        .tool_clock
                        .saturating_sub(start)
                        .max(0),
                ),
                _ => None,
            };
            lane(
                col()
                    .key(key.to_owned())
                    .w_full()
                    .pb(S2)
                    .child(thinking_header(
                        key,
                        duration_ms,
                        *ended_at,
                        streaming,
                        expandable,
                        open,
                        theme,
                    )),
            )
        }
        TimelineItem::Tool(tool) => match subagent_call(tool) {
            Some(call) if tool.status != ToolBadge::Failed => {
                lane(col().key(tool.key.clone()).w_full().pl(S32).pb(S2).child(
                    subagents::subagent_interaction_row(desktop, tool, call, theme),
                ))
            }
            _ => {
                let expandable = inspector::has_inspector(tool);
                let open = expandable && desktop.model.is_fold_open(&tool.key, false);
                lane(
                    col()
                        .key(tool.key.clone())
                        .w_full()
                        .pb(S2)
                        .child(tool_header(desktop, tool, expandable, open, theme)),
                )
            }
        },
        _ => unreachable!("only thinking and tool items have work-log rows"),
    };
    if in_fold {
        motion::fold_row(row_el)
    } else {
        row_el.arrives_whole()
    }
}

/// Renders an expanded tool or reasoning inspector as a direct fold-gliding
/// row of the timeline's flat growth stack.
pub fn entry_inspector_row(
    desktop: &Desktop,
    item: &TimelineItem,
    streaming: bool,
    theme: &Theme,
) -> El {
    match item {
        TimelineItem::Thinking {
            key, text: body, ..
        } => motion::fold_row(lane(inspector::thought_inspector(
            desktop,
            key,
            body.trim(),
            streaming,
            theme,
        ))),
        TimelineItem::Tool(tool) => {
            motion::fold_row(lane(inspector::tool_inspector(desktop, tool, theme)))
        }
        _ => unreachable!("only thinking and tool items have inspectors"),
    }
}

/// Renders the compact streaming preview row beneath a collapsed live thought.
pub fn thought_live_preview_row(item: &TimelineItem, theme: &Theme) -> El {
    let TimelineItem::Thinking {
        key, text: body, ..
    } = item
    else {
        unreachable!("only thinking items have live previews");
    };
    lane(
        col()
            .key(format!("{key}-live-preview"))
            .w_full()
            .pl(S32 + S12_INDENT)
            .pb(S4)
            .child(inspector::thought_preview(body.trim(), theme)),
    )
}

const S12_INDENT: f32 = 12.0;

fn thinking_header(
    key: &str,
    duration_ms: Option<i64>,
    ended_at: Option<i64>,
    streaming: bool,
    expandable: bool,
    open: bool,
    theme: &Theme,
) -> El {
    let label_text = format_thought_label(duration_ms, streaming);
    let header_key = format!("{key}-row");
    let mut lead = row()
        .gap(S6)
        .center_y()
        .shrink()
        .min_w(0.0)
        .child(
            icon(&ui::BRAIN, ICON_MD)
                .color(if streaming { theme.muted } else { theme.faint })
                .group_color(theme.text)
                .a11y_hidden(),
        )
        .child(
            text(label_text.clone())
                .font(theme.ui)
                .color(if expandable || streaming {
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

    if let Some(clock) = ended_at.and_then(format_clock_hm) {
        head = head.child(
            text(clock)
                .font(theme.micro)
                .color(theme.faint)
                .group_opacity(0.0, 1.0),
        );
    }
    if expandable {
        head = ui::disclosure(head, open, theme)
            .hover(rune::Color::TRANSPARENT)
            .label(label_text)
            .on_press_tx(super::toggle_fold(key.to_owned(), false, Some(header_key)));
    }
    head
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

fn tool_lead(
    tool: &ToolRow,
    pres: &viz_transcript::present::ToolPresentation,
    full_label: &str,
    diff_totals: Option<(u32, u32)>,
    disclosure: Option<bool>,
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
    // each piece from taking over a neighbour's identity as they appear.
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
    if let Some((add, del)) = diff_totals {
        lead = lead.child(ui::diff_stat(add, del, theme));
    }
    if let Some(open) = disclosure {
        lead = lead.child(ui::disclosure_chevron(open, ICON_SMALL, theme));
    }
    lead
}

fn tool_header(
    desktop: &Desktop,
    tool: &ToolRow,
    expandable: bool,
    open: bool,
    theme: &Theme,
) -> El {
    let cwd = desktop.model.thread_state().map(|st| st.cwd.as_str());
    let pres = describe_tool(&tool.record, cwd);
    let full_label = pres.label();
    let diff_totals = (tool.record.diffs().next().is_some()).then(|| {
        tool.record
            .diffs()
            .fold((0_u32, 0_u32), |(added, removed), diff| {
                (
                    added.saturating_add(diff.added),
                    removed.saturating_add(diff.removed),
                )
            })
    });
    let header_key = format!("{}-row", tool.key);
    let lead = tool_lead(
        tool,
        &pres,
        &full_label,
        diff_totals,
        expandable.then_some(open),
        theme,
    );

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
    if expandable {
        head = ui::disclosure(head, open, theme)
            .hover(rune::Color::TRANSPARENT)
            .label(full_label)
            .on_press_tx(super::toggle_fold(
                tool.key.clone(),
                false,
                Some(header_key),
            ));
    } else if let Some(target) = &tool.target {
        let preview_path = target.path.clone();
        let preview_lines = file_preview::line_range(target.location);
        head = head
            .role("button")
            .label(format!("Preview {full_label}"))
            .hover(theme.hover_wash)
            .hover_group()
            .focusable(true)
            .focus_ring(HAIRLINE, -HAIRLINE, theme.accent)
            .on_press_tx(move |desktop: &mut Desktop, tx: &mut Tx| {
                desktop.timeline_open_file_preview(preview_path.clone(), preview_lines, tx);
            })
            .child(file_preview::row_preview_cue(theme));
    }
    head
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
