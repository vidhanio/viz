//! Expanded tool detail inspectors (command ANSI terminal output, file diffs,
//! search matches, MCP structured I/O, and reasoning traces).

use rune::{Color, El, ScrollSpec, Tx, col, icon, rich, row, text};
use rune_kit::{ButtonVariant, IconButtonVariant, Markdown, ScrollBar, ScrollBarStyle};
use viz_transcript::present::subagent_state_label;

use super::{ansi::parse_ansi, diff_card::file_diffs_inspector, search_card::search_inspector};
use crate::{
    app::Desktop,
    state::{ToolAction, ToolBadge, ToolRow, relative_path},
    theme::{HAIRLINE, RADIUS_CONTROL, S2, S4, S6, S10, S12, S32, Size, Theme},
    ui,
};

/// Maximum command output viewport height (`max-h-80` = `320pt`).
const CMD_OUTPUT_MAX_H: f32 = 320.0;
/// Maximum reasoning trace height (`max-h-96` = `384pt`).
const REASONING_MAX_H: f32 = 384.0;

/// Returns whether `tool` has inspectable detail content.
#[must_use]
pub fn has_inspector(tool: &ToolRow) -> bool {
    let action = tool.action;
    !tool.output.trim().is_empty()
        || tool.record.diffs().next().is_some()
        || tool.record.sessions().next().is_some()
        || !tool.search_matches().is_empty()
        || (action == ToolAction::Other && tool.record.arguments.is_some())
        || tool.provenance.partial_entry().is_some()
        || tool.exit_code.is_some_and(|code| code != 0)
        || tool.exit_signal.is_some()
}

/// Renders the indented inspector panel for an expanded `tool` row.
pub fn tool_inspector(desktop: &Desktop, tool: &ToolRow, theme: &Theme) -> El {
    let action = tool.action;
    let content = if tool.record.diffs().next().is_some() {
        file_diffs_inspector(desktop, tool, theme)
    } else if tool.record.sessions().next().is_some() {
        session_references_inspector(desktop, tool, theme)
    } else if action == ToolAction::Command {
        command_inspector(desktop, tool, theme)
    } else if !tool.search_matches().is_empty() {
        search_inspector(desktop, tool, theme)
    } else if action == ToolAction::Other && tool.record.arguments.is_some() {
        dynamic_tool_inspector(desktop, tool, theme)
    } else {
        plain_output_inspector(desktop, tool, action == ToolAction::Read, theme)
    };
    col()
        .key(format!("{}-inspector", tool.key))
        .w_full()
        .pl(S32 + S12)
        .pt(S2)
        .pb(S6)
        .child(content)
        .children(full_output_status(desktop, tool, theme))
}

/// Renders an expanded reasoning trace indented under its `Thought for Xs ∨`
/// header.
pub fn thought_inspector(
    desktop: &Desktop,
    key: &str,
    body: &str,
    streaming: bool,
    theme: &Theme,
) -> El {
    let scrolled = col()
        .key(format!("{key}-thought-scroll"))
        .w_full()
        .max_h(REASONING_MAX_H)
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: streaming,
        })
        .child(activity_markdown(
            desktop,
            body,
            theme.text_secondary,
            streaming,
            theme,
        ))
        .scroll_bar_styled(ScrollBarStyle::scroll_view(&theme.kit));
    row()
        .key(format!("{key}-thought-detail"))
        .w_full()
        .pl(S32 + S12)
        .pt(S2)
        .pb(S6)
        .items_stretch()
        .child(scrolled.grow(1.0).shrink().min_w(0.0))
}

/// Shows a compact 4-line preview of a streaming thought that breaks cleanly
/// on line boundaries without slicing glyphs mid-line.
pub(super) fn thought_preview(body: &str, theme: &Theme) -> El {
    let preview = compact_thought_preview(body);
    text(preview)
        .font(theme.small)
        .color(theme.muted)
        .w_full()
        .wrap()
        .max_lines(4)
}

/// Strips inline Markdown emphasis, backticks, and leading heading/quote/list
/// markers from one reasoning line for compact header and preview text.
pub(super) fn strip_thought_markup(line: &str) -> String {
    line.replace("**", "")
        .replace("__", "")
        .replace('`', "")
        .trim_start_matches(['#', '>', '-', '*', ' '])
        .trim()
        .to_owned()
}

fn compact_thought_preview(body: &str) -> String {
    let mut lines = Vec::new();
    for raw in body.lines() {
        let cleaned = strip_thought_markup(raw);
        if !cleaned.is_empty() {
            lines.push(cleaned);
            if lines.len() >= 8 {
                break;
            }
        }
    }
    lines.join("\n")
}

fn activity_markdown(
    desktop: &Desktop,
    body: &str,
    color: Color,
    streaming: bool,
    theme: &Theme,
) -> El {
    let prepared = super::markdown::prepare_entity_markdown(body, &desktop.model);
    let cwd = desktop.model.thread_state().map(|st| st.cwd.as_str());
    let markdown = Markdown::new(prepared.text.into_owned())
        .style(theme.markdown().body_font(theme.ui).text(color))
        .streaming(streaming)
        .selectable(true)
        .scroll_wide(true)
        .copy_source(true);
    super::markdown::with_entity_pills(markdown, prepared.tooltips, cwd, theme)
        .build(&theme.kit)
        .w_full()
}

fn command_inspector(desktop: &Desktop, tool: &ToolRow, theme: &Theme) -> El {
    let mut card = inspector_frame("cmd-card", theme)
        .child(cmd_header(desktop, tool, theme))
        .child(ui::rule(theme));

    if tool.terminal_truncated {
        card = card.child(
            text("Earlier output not shown")
                .font(theme.micro)
                .color(theme.faint)
                .px(S10)
                .pt(S6),
        );
    }

    let trimmed = tool.output.trim_end();
    if !trimmed.is_empty() {
        let (plain, spans) = parse_ansi(trimmed, theme);
        let output_el = if spans.is_empty() {
            ui::code(&plain, theme).font(theme.mono_small)
        } else {
            rich(plain, spans)
                .font(theme.mono_small)
                .color(theme.text)
                .wrap_anywhere()
                .w_full()
                .selectable(true)
                .selection_color(theme.kit.selection())
        };
        card = card.child(
            col()
                .key("cmd-scroll")
                .w_full()
                .max_h(CMD_OUTPUT_MAX_H)
                .min_h(0.0)
                .scroll(ScrollSpec {
                    stick_bottom: tool.status == ToolBadge::Running,
                })
                .child(col().w_full().padding(S10).child(output_el))
                .scroll_bar_styled(ScrollBarStyle::scroll_view(&theme.kit)),
        );
    }

    if let Some(exit_text) = exit_footer_text(tool) {
        card = card.child(ui::rule(theme)).child(
            row()
                .key("cmd-exit")
                .w_full()
                .px(S10)
                .py(S4)
                .child(text(exit_text).font(theme.mono_small).color(theme.danger)),
        );
    }

    card
}

fn cmd_header(desktop: &Desktop, tool: &ToolRow, theme: &Theme) -> El {
    let cmd = tool
        .input
        .as_deref()
        .unwrap_or(&tool.summary)
        .trim_start_matches("$ ");
    let cmd_copy = cmd.to_owned();
    let copy_id = format!("copy-cmd-{}", tool.key);
    let copied = desktop.model.timeline.copied_key.as_deref() == Some(copy_id.as_str());

    let header = row()
        .key("cmd-header")
        .w_full()
        .px(S10)
        .py(S6)
        .gap(S6)
        .center_y()
        .fill(theme.surface_recessed)
        .child(
            text(format!("$ {cmd}"))
                .font(theme.mono_small)
                .color(theme.text_secondary)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .truncate()
                .help_when_truncated(cmd),
        );

    header.child(
        rune_kit::IconButton::new(if copied { &ui::CHECK } else { &ui::COPY })
            .help("Copy command")
            .variant(IconButtonVariant::GhostMuted)
            .control_size(Size::Micro.kit())
            .on_press_tx(move |desktop: &mut Desktop, tx: &mut Tx| {
                desktop.timeline_copy_with_feedback(copy_id.clone(), cmd_copy.clone(), tx);
            })
            .build(&theme.kit)
            .key("copy-cmd"),
    )
}

fn dynamic_tool_inspector(desktop: &Desktop, tool: &ToolRow, theme: &Theme) -> El {
    let mut card = inspector_frame("mcp-card", theme);

    if let Some(args) = &tool.record.arguments {
        card = card
            .child(section_head("Arguments", theme))
            .child(ui::rule(theme))
            .child(output_scroll(
                "mcp-args",
                literal_output(args, theme),
                180.0,
                false,
                theme,
            ));
    }

    let trimmed = tool.output.trim_end();
    if !trimmed.is_empty() {
        if tool.record.arguments.is_some() {
            card = card.child(ui::rule(theme));
        }
        let streaming = tool.status == ToolBadge::Running;
        card = card
            .child(section_head("Output", theme))
            .child(ui::rule(theme))
            .child(output_scroll(
                "mcp-out",
                tool_output(desktop, trimmed, tool.output_is_json, streaming, theme),
                240.0,
                streaming,
                theme,
            ));
    }

    card
}

fn session_references_inspector(desktop: &Desktop, tool: &ToolRow, theme: &Theme) -> El {
    let subagents = desktop
        .model
        .thread_state()
        .map_or(&[][..], |state| state.subagents.as_slice());
    let mut card = inspector_frame("session-card", theme);
    for (index, session_id) in tool.record.sessions().enumerate() {
        if index > 0 {
            card = card.child(ui::rule(theme));
        }
        let info = subagents
            .iter()
            .find(|subagent| subagent.session_id == session_id);
        card = card.child(session_reference_head(desktop, session_id, info, theme));
        card = append_session_reference_meta(card, info, theme);
    }
    let trimmed = tool.output.trim_end();
    if !trimmed.is_empty() {
        let streaming = tool.status == ToolBadge::Running;
        card = card
            .child(ui::rule(theme))
            .child(section_head("Output", theme))
            .child(ui::rule(theme))
            .child(output_scroll(
                "session-out",
                tool_output(desktop, trimmed, tool.output_is_json, streaming, theme),
                240.0,
                streaming,
                theme,
            ));
    }
    card
}

fn session_reference_head(
    desktop: &Desktop,
    session_id: &str,
    info: Option<&viz_client::protocol::SubagentInfo>,
    theme: &Theme,
) -> El {
    let title = info
        .and_then(|subagent| subagent.title.as_deref())
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .unwrap_or(session_id);
    let mut head = row()
        .w_full()
        .px(S10)
        .py(S6)
        .gap(S6)
        .center_y()
        .fill(theme.surface_recessed)
        .child(
            icon(&ui::BOT, crate::theme::ICON_MD)
                .color(theme.delegated)
                .a11y_hidden(),
        )
        .child(
            text(title)
                .font(theme.small_medium)
                .color(theme.text)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .truncate(),
        );
    if let Some(state) = info.and_then(|subagent| subagent.state.as_ref()) {
        head = head.child(
            rune_kit::Badge::new(subagent_state_label(state))
                .build(&theme.kit)
                .key("state"),
        );
    }
    if info.is_some_and(|subagent| subagent.can_cancel) && desktop.model.connected() {
        let cancel_id = session_id.to_owned();
        head = head.child(
            rune_kit::Button::new("Cancel")
                .variant(ButtonVariant::GhostMuted)
                .control_size(Size::Micro.kit())
                .icon(&ui::CIRCLE_STOP)
                .on_press_tx(move |desktop: &mut Desktop, tx: &mut Tx| {
                    desktop.timeline_cancel_subagent(cancel_id.clone(), tx);
                })
                .build(&theme.kit)
                .key("cancel"),
        );
    }
    head
}

fn append_session_reference_meta(
    mut card: El,
    info: Option<&viz_client::protocol::SubagentInfo>,
    theme: &Theme,
) -> El {
    if let Some(desc) = info
        .and_then(|subagent| subagent.description.as_deref())
        .map(str::trim)
        .filter(|desc| !desc.is_empty())
    {
        card = card.child(
            text(desc)
                .font(theme.small)
                .color(theme.muted)
                .px(S10)
                .py(S6)
                .wrap(),
        );
    }
    if let Some(cwd) = info
        .and_then(|subagent| subagent.cwd.as_deref())
        .filter(|cwd| !cwd.is_empty())
    {
        card = card.child(
            text(cwd)
                .font(theme.mono_small)
                .color(theme.faint)
                .px(S10)
                .pb(S6)
                .truncate(),
        );
    }
    card
}

fn inspector_frame(key: &str, theme: &Theme) -> El {
    col()
        .key(key)
        .w_full()
        .radius(RADIUS_CONTROL)
        .fill(theme.surface)
        .border(HAIRLINE, theme.hairline)
        .clip_rounded(RADIUS_CONTROL)
}

fn plain_output_inspector(desktop: &Desktop, tool: &ToolRow, mono: bool, theme: &Theme) -> El {
    let copied = tool.output.clone();
    let header_title = tool.target.as_ref().filter(|_| mono).map_or_else(
        || "Output".to_owned(),
        |target| relative_path(&desktop.model, &target.path).to_owned(),
    );
    let head = row()
        .w_full()
        .px(S10)
        .py(S6)
        .gap(S6)
        .center_y()
        .fill(theme.surface_recessed)
        .child(
            text(header_title)
                .font(theme.mono_small)
                .color(theme.muted)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .truncate(),
        )
        .child(
            rune_kit::IconButton::new(&ui::COPY)
                .help("Copy output")
                .variant(IconButtonVariant::GhostMuted)
                .control_size(Size::Micro.kit())
                .on_press_tx(move |_: &mut Desktop, tx: &mut Tx| {
                    tx.copy(copied.clone());
                })
                .build(&theme.kit)
                .key("copy"),
        );
    let streaming = tool.status == ToolBadge::Running;
    inspector_frame("plain-card", theme)
        .child(head)
        .child(ui::rule(theme))
        .child(output_scroll(
            "plain-scroll",
            tool_output(
                desktop,
                tool.output.trim_end(),
                mono || tool.output_is_json,
                streaming,
                theme,
            ),
            CMD_OUTPUT_MAX_H,
            streaming,
            theme,
        ))
}

fn section_head(label: &str, theme: &Theme) -> El {
    row()
        .w_full()
        .px(S10)
        .py(S6)
        .fill(theme.surface_recessed)
        .child(text(label).font(theme.micro_medium).color(theme.muted))
}

/// Keep source reads and structured JSON literal. Text results from other
/// tools use the same Markdown renderer as reasoning.
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "literal and streaming output are independent rendering states"
)]
fn tool_output(desktop: &Desktop, body: &str, literal: bool, streaming: bool, theme: &Theme) -> El {
    if literal {
        literal_output(body, theme)
    } else {
        activity_markdown(desktop, body, theme.text, streaming, theme)
    }
}

fn literal_output(body: &str, theme: &Theme) -> El {
    text(body)
        .font(theme.mono_small)
        .color(theme.text)
        .wrap_anywhere()
        .selectable(true)
        .selection_color(theme.kit.selection())
}

fn output_scroll(key: &str, output: El, max_h: f32, stick_bottom: bool, theme: &Theme) -> El {
    col()
        .key(key)
        .w_full()
        .max_h(max_h)
        .min_h(0.0)
        .scroll(ScrollSpec { stick_bottom })
        .scroll_fade(rune::ScrollFade::strength(crate::theme::S16).linear())
        .child(col().w_full().padding(S10).child(output))
        .scroll_bar_styled(ScrollBarStyle::scroll_view(&theme.kit))
}

fn full_output_status(desktop: &Desktop, tool: &ToolRow, theme: &Theme) -> Option<El> {
    let (entry, full) = tool.provenance.partial_entry()?;
    if full <= viz_client::protocol::limits::AUTO_HYDRATE_ENTRY_BYTES {
        return desktop
            .model
            .connection
            .live
            .has_entry_fetch(desktop.model.selection.selected()?, entry)
            .then(|| {
                text("Loading full output…")
                    .font(theme.small)
                    .color(theme.muted)
                    .px(S10)
                    .py(S6)
            });
    }
    let key = tool.key.clone();
    let title = format!("{} output", tool.name);
    Some(
        rune_kit::Button::new(format!(
            "View full output ({})",
            viz_transcript::present::format_bytes(full)
        ))
        .variant(ButtonVariant::GhostMuted)
        .control_size(Size::Micro.kit())
        .disabled(!desktop.model.connected())
        .on_press_tx(move |desktop: &mut Desktop, tx: &mut Tx| {
            desktop.timeline_open_entry_preview(key.clone(), entry, title.clone(), tx);
        })
        .build(&theme.kit)
        .key("view-full-output"),
    )
}

fn exit_footer_text(tool: &ToolRow) -> Option<String> {
    tool.exit_code.filter(|&code| code != 0).map_or_else(
        || {
            tool.exit_signal
                .as_deref()
                .map(|signal| format!("killed by {signal}"))
        },
        |code| Some(format!("exit {code}")),
    )
}
