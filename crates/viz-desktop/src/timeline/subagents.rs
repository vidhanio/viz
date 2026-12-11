//! Compact work-log rows for subagent interactions.

use rune::{El, Tx, el, icon, row, text};

use super::work_log;
use crate::{
    app::Desktop,
    state::{SubagentCall, ToolRow, child_link, delegated_child, local_child, subagent_title},
    theme::{HAIRLINE, ICON_MD, ICON_SMALL, RADIUS_SM, S2, S4, S6, S24, Theme},
    ui,
};

/// Compact `24pt` work-log row for a viz agent tool call.
#[expect(
    clippy::too_many_lines,
    reason = "one subagent row composes its link, status, and nested interaction detail"
)]
pub fn subagent_interaction_row(
    desktop: &Desktop,
    tool: &ToolRow,
    call: SubagentCall,
    theme: &Theme,
) -> El {
    let model = &desktop.model;
    let verb = match call {
        SubagentCall::Spawn => "Started",
        SubagentCall::Message => "Messaged",
        SubagentCall::Read => "Read",
        SubagentCall::List => "Listed tasks",
        SubagentCall::Cancel => "Stopped",
    };
    let task = delegated_child(model, tool);
    let thread = task.and_then(|task| local_child(model, task));
    let glyph = thread.map_or(&ui::BOT, |thread| ui::harness_icon(&thread.harness));
    let name = task
        .map(|task| subagent_title(tool, Some(task), thread))
        .filter(|title| !title.is_empty());
    let verb = match (call, name) {
        (SubagentCall::Spawn, None) => "Started a subagent",
        (SubagentCall::Read, None) => "Checked a subagent",
        (SubagentCall::Message, None) => "Messaged a subagent",
        (SubagentCall::Cancel, None) => "Stopped a subagent",
        _ => verb,
    };
    let label = name.map_or_else(|| verb.to_owned(), |name| format!("{verb} {name}"));
    let mut line = row()
        .key(tool.key.clone())
        .label(label)
        .w_full()
        .min_h(S24)
        .px(S4)
        .py(S2)
        .gap(S6)
        .center_y()
        .radius(RADIUS_SM)
        .child(work_log::icon_slot(
            icon(glyph, ICON_MD)
                .color(theme.faint)
                .group_color(theme.text),
        ))
        .child(
            text(verb)
                .font(theme.ui)
                .color(theme.text_secondary)
                .group_color(theme.text),
        )
        .children(name.map(|name| {
            text(name)
                .font(theme.ui)
                .color(theme.text)
                .truncate()
                .shrink()
                .min_w(0.0)
        }));

    if let Some((child, environment)) = task
        .filter(|task| task.reachable)
        .and_then(child_link)
        .map(|(child, environment)| (child, Some(environment.to_owned())))
    {
        line = line
            .role("link")
            .help("Open thread")
            .hover(theme.hover_wash)
            .hover_group()
            .focusable(true)
            .focus_ring(HAIRLINE, -HAIRLINE, theme.accent)
            .on_press_tx(move |desktop: &mut Desktop, tx: &mut Tx| {
                desktop.timeline_open_thread_link(child, environment.clone(), tx);
            })
            .child(
                icon(&ui::CHEVRON, ICON_SMALL)
                    .color(theme.faint)
                    .group_color(theme.text)
                    .a11y_hidden(),
            );
    }

    line.child(el().grow(1.0).min_w(0.0).a11y_hidden())
        .children(work_log::tool_status_meta(
            tool,
            model.disclosure.tool_clock,
            theme,
        ))
}
