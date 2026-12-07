//! Canvas assistant prose, clean horizontal-border Markdown tables,
//! syntax-highlighted code blocks with wrap/copy header, and turn metadata
//! footer.

use std::collections::HashSet;

use rune::{Color, El, TextStyle, Tx, col, icon, row, text};
use rune_kit::{IconButtonVariant, Markdown, MarkdownStyle};
use viz_transcript::present::{format_clock_hm, format_cost, format_duration};

use super::user_row::copy_morph_button;
use crate::{
    app::Desktop,
    state::{ProjectedTurn, TurnProgress},
    theme::{
        CHAT_CONTENT_MAX_WIDTH, CHAT_LANE_PADDING_X, HAIRLINE, ICON_MD, RADIUS_CONTROL, S2, S4, S6,
        S12, Size, Theme,
    },
    ui,
};

/// Height of the code block header bar (`30pt`).
const CODE_HEADER_HEIGHT: f32 = 30.0;

/// Renders an assistant Markdown prose block directly on the canvas (no
/// bubble), with T3's borderless horizontal-rule tables and framed code-block
/// headers.
pub fn prose(
    desktop: &Desktop,
    key: &str,
    source: &str,
    streaming: bool,
    theme: &'static Theme,
) -> El {
    let wrapped_set: HashSet<String> = desktop.model.timeline.wrapped_code.clone();
    let copied_key = desktop.model.timeline.copied_key.clone();
    let msg_key = key.to_owned();
    let msg_key_wrap = msg_key.clone();

    let style = assistant_markdown_style(theme);
    let cwd = desktop.model.thread_state().map(|st| st.cwd.as_str());
    let prepared = super::markdown::prepare_entity_markdown(source, &desktop.model);
    let mut md = super::markdown::with_entity_pills(
        Markdown::new(prepared.text.into_owned())
            .style(style)
            .streaming(streaming)
            .selectable(true)
            .copy_source(true)
            .scroll_wide(true),
        prepared.tooltips,
        cwd,
        theme,
    )
    .code_wrap(move |index, _| wrapped_set.contains(&format!("{msg_key_wrap}-code-{index}")))
    .code_frame(move |card, frame| {
        code_frame_card(card, frame, &msg_key, copied_key.as_deref(), theme)
    })
    .build(&theme.kit)
    .key(key.to_owned())
    .w_full()
    .px(S4)
    .py(S2);
    if streaming {
        md = md.streaming(true);
    }

    md
}

/// Renders the subtle metadata & action footer beneath a completed assistant
/// turn: always visible on the trailing turn, hover-revealed on earlier turns.
#[expect(
    clippy::too_many_lines,
    reason = "the turn footer composes its usage, timing, and actions as one row"
)]
pub fn turn_footer(
    desktop: &Desktop,
    turn: &ProjectedTurn,
    is_latest: bool,
    theme: &Theme,
) -> Option<El> {
    let end = turn.end_row(desktop.model.transcript()?)?;
    let interrupted = turn.progress == TurnProgress::Interrupted;
    let answer = &end.answer;
    let cost = end
        .end
        .usage
        .as_ref()
        .and_then(|usage| usage.cost.as_ref())
        .and_then(format_cost);
    if answer.is_empty() && cost.is_none() && !interrupted {
        return None;
    }

    let copy_id = format!("copy-{}", end.key);
    let copied = desktop.model.timeline.copied_key.as_deref() == Some(copy_id.as_str());

    let mut bar = row()
        .key(format!("{}-actions", end.key))
        .gap(S4)
        .center_y()
        .shrink()
        .min_w(0.0);
    if !is_latest {
        bar = bar.group_opacity(0.0, 1.0);
    }

    if !answer.is_empty() {
        let answer_copy = answer.clone();
        let copy_key = copy_id;
        bar = bar.child(copy_morph_button(
            "copy-answer",
            "Copy response",
            copied,
            move |desktop: &mut Desktop, tx: &mut Tx| {
                desktop.timeline_copy_with_feedback(copy_key.clone(), answer_copy.clone(), tx);
            },
            theme,
        ));
    }

    if !answer.is_empty() {
        let reply_source = answer.clone();
        bar = bar.child(
            rune_kit::IconButton::new(&ui::REPLY)
                .help("Reply to this response")
                .variant(IconButtonVariant::GhostMuted)
                .control_size(Size::Small.kit())
                .on_press_tx(move |desktop: &mut Desktop, tx: &mut Tx| {
                    desktop.timeline_reply_to(&reply_source, tx);
                })
                .build(&theme.kit)
                .key("reply"),
        );
    }

    let parts = build_meta_parts(desktop, turn, cost);
    if !parts.is_empty() {
        bar = bar.child(
            text(parts.join(" · "))
                .font(theme.micro)
                .color(theme.faint)
                .ml(S4)
                .truncate()
                .shrink()
                .min_w(0.0),
        );
    }

    Some(
        row()
            .key(format!("{}-meta", end.key))
            .w_full()
            .pt(S6)
            .px(S4)
            .gap(S6)
            .center_y()
            .children(interrupted.then(|| interrupted_mark(theme)))
            .child(bar),
    )
}

/// Marks a turn the user stopped; unlike the footer's actions it stays
/// visible on earlier turns.
fn interrupted_mark(theme: &Theme) -> El {
    row()
        .key("interrupted")
        .gap(S4)
        .center_y()
        .child(
            icon(&ui::CIRCLE_STOP, 11.0)
                .color(theme.faint)
                .a11y_hidden(),
        )
        .child(
            text("Interrupted")
                .font(theme.micro_medium)
                .color(theme.muted),
        )
}

fn build_meta_parts(desktop: &Desktop, turn: &ProjectedTurn, cost: Option<String>) -> Vec<String> {
    let mut parts = Vec::new();
    if let Some(summary) = desktop
        .model
        .selection
        .selected()
        .and_then(|id| desktop.model.summary(id))
    {
        let label = summary
            .model
            .as_deref()
            .filter(|message| !message.is_empty())
            .unwrap_or(summary.harness_name.as_str());
        if !label.is_empty() {
            parts.push(label.to_owned());
        }
    }
    if let Some(ms) = turn.span.duration_ms().filter(|&ms| ms > 0) {
        parts.push(format_duration(ms));
    }
    if let Some(cost) = cost {
        parts.push(cost);
    }
    if let Some(clock) = turn.span.ended_at.and_then(format_clock_hm) {
        parts.push(clock);
    }
    parts
}

/// T3-calibrated Markdown styling: borderless horizontal-rule tables, crisp
/// inline code chips, and clean code bodies ready for `code_frame`.
fn assistant_markdown_style(theme: &Theme) -> MarkdownStyle {
    let table_font = TextStyle {
        size: 13.0,
        line_height: 20.0,
        ..theme.body
    };
    let style = theme
        .markdown()
        .inline_code_bg(theme.chip_fill)
        .inline_code_pad(4.0)
        .code_block(Color::TRANSPARENT, Color::TRANSPARENT)
        .code_block_padding(S12, 10.0)
        .code_margin(10.0, 12.0)
        .text_width(2.0_f32.mul_add(-CHAT_LANE_PADDING_X, CHAT_CONTENT_MAX_WIDTH));
    super::markdown::with_table_style(style, table_font, (12.0, 8.0), (10.0, 12.0), true, theme)
}

#[expect(
    clippy::too_many_lines,
    reason = "the code frame composes its label, scroll area, and copy control"
)]
fn code_frame_card(
    card: El,
    frame: &rune_kit::CodeFrame<'_>,
    msg_key: &str,
    copied_key: Option<&str>,
    theme: &Theme,
) -> El {
    let block_key = format!("{msg_key}-code-{}", frame.index);
    let copy_id = format!("copy-{block_key}");
    let is_copied = copied_key == Some(copy_id.as_str());
    let lang = frame.language.unwrap_or("text");
    let code_source = frame.source.to_owned();
    let wrap_key = block_key.clone();
    let border = if theme.kit.dark {
        theme.hairline
    } else {
        theme.border_control
    };
    let header = row()
        .key("code-header")
        .w_full()
        .h(CODE_HEADER_HEIGHT)
        .pl(S12)
        .pr(S6)
        .gap(S6)
        .center_y()
        .child(
            icon(language_icon(frame.language), ICON_MD)
                .color(theme.muted)
                .a11y_hidden(),
        )
        .child(
            text(lang.to_owned())
                .font(theme.mono_small)
                .color(theme.muted)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .truncate(),
        )
        .child(
            rune_kit::IconButton::new(&ui::TEXT_WRAP)
                .help(if frame.wrapped {
                    "Disable word wrap"
                } else {
                    "Enable word wrap"
                })
                .variant(IconButtonVariant::GhostMuted)
                .control_size(Size::Micro.kit())
                .expanded(frame.wrapped)
                .on_press(move |desktop: &mut Desktop| {
                    desktop.timeline_toggle_code_wrap(wrap_key.clone());
                })
                .build(&theme.kit)
                .key("wrap"),
        )
        .child(
            rune_kit::IconButton::new(if is_copied { &ui::CHECK } else { &ui::COPY })
                .help("Copy code")
                .variant(IconButtonVariant::GhostMuted)
                .control_size(Size::Micro.kit())
                .on_press_tx(move |desktop: &mut Desktop, tx: &mut Tx| {
                    desktop.timeline_copy_with_feedback(copy_id.clone(), code_source.clone(), tx);
                })
                .build(&theme.kit)
                .key("copy"),
        );
    col()
        .key(block_key)
        .w_full()
        .radius(RADIUS_CONTROL)
        .fill(theme.surface)
        .border(HAIRLINE, border)
        .clip_rounded(RADIUS_CONTROL)
        .child(header)
        .child(ui::rule(theme))
        .child(card)
}

fn language_icon(language: Option<&str>) -> &'static rune::Icon {
    ui::language_icon(language)
}
