//! Inline unified diff preview cards for file-modifying tool inspectors, with
//! word-level change highlights and `"Open diff"` actions.

use rune::{El, ScrollSpec, Span, Tx, col, icon, rich, row, text};
use rune_kit_core::{
    IconButtonVariant, ScrollBar, ScrollBarStyle,
    diff::{FileDiff, LineKind},
};
use viz_client::protocol::ToolDiff;
use viz_transcript::present::file_change_label;

use crate::{
    app::Desktop,
    state::{TimelineItem, ToolRow, relative_path, split_path},
    theme::{CARD_INSET, HAIRLINE, ICON_MD, RADIUS_CONTROL, S2, S4, S6, S8, S10, Size, Theme},
    ui,
};

/// Maximum inline diff lines drawn inside a tool inspector card.
const MAX_DIFF_LINES: usize = 300;
/// Maximum scroll height for an inline diff preview card (`260pt`).
const DIFF_SCROLL_MAX_H: f32 = 260.0;

/// Renders the file changes reported by a mounted tool inspector using the
/// [`FileDiff`]s precomputed when the tool row was built or updated.
pub fn file_diffs_inspector(desktop: &Desktop, tool: &ToolRow, theme: &Theme) -> El {
    col()
        .role("group")
        .label("File changes")
        .w_full()
        .gap(S8)
        .children(tool.record.diffs().enumerate().map(|(index, diff)| {
            let header = diff_header(desktop, diff, &tool.key, index, theme);
            if let Some(file) = desktop
                .widgets
                .timeline_rows
                .tool_diff(&tool.key, index, diff)
            {
                diff_card(file, header, diff.skip != 0, theme).key(format!("diff-{index}"))
            } else {
                let file = projected_diff(diff);
                diff_card(&file, header, diff.skip != 0, theme).key(format!("diff-{index}"))
            }
        }))
}

/// Computes the line- and word-level [`FileDiff`] for one wire [`ToolDiff`].
pub(super) fn projected_diff(diff: &ToolDiff) -> FileDiff {
    let mut file = FileDiff::between(
        diff.old_text.as_ref().map(|_| diff.path.clone()),
        Some(diff.path.clone()),
        diff.old_text.as_deref().unwrap_or_default(),
        &diff.new_text,
    );
    for hunk in &mut file.hunks {
        hunk.old_start = hunk.old_start.saturating_add(diff.skip);
        hunk.new_start = hunk.new_start.saturating_add(diff.skip);
    }
    file
}

fn diff_card(file: &FileDiff, header: El, offset: bool, theme: &Theme) -> El {
    let mut body = col().w_full().py(S4);
    let total: usize = file.hunks.iter().map(|hunk| hunk.lines.len()).sum();
    let mut shown = 0;
    for (idx, hunk) in file.hunks.iter().enumerate() {
        if shown >= MAX_DIFF_LINES {
            break;
        }
        if offset || idx > 0 {
            body = body.child(
                text(hunk.header())
                    .font(theme.mono_small)
                    .color(theme.faint)
                    .px(CARD_INSET)
                    .py(S2),
            );
        }
        for line in hunk.lines.iter().take(MAX_DIFF_LINES - shown) {
            body = body.child(diff_line(line, theme));
            shown += 1;
        }
    }
    if total > shown {
        body = body.child(
            text(format!("{} more lines", total - shown))
                .font(theme.micro)
                .color(theme.faint)
                .px(CARD_INSET)
                .pt(S4),
        );
    }

    col()
        .w_full()
        .radius(RADIUS_CONTROL)
        .fill(theme.surface)
        .border(HAIRLINE, theme.hairline)
        .clip_rounded(RADIUS_CONTROL)
        .child(header)
        .child(ui::rule(theme))
        .child(
            col()
                .key("diff-scroll")
                .w_full()
                .max_h(DIFF_SCROLL_MAX_H)
                .min_h(0.0)
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .child(body)
                .scroll_bar_styled(ScrollBarStyle::scroll_view(&theme.kit)),
        )
}

#[expect(
    clippy::too_many_lines,
    reason = "the diff header composes its path, stats, and expansion state"
)]
fn diff_header(
    desktop: &Desktop,
    diff: &ToolDiff,
    tool_key: &str,
    index: usize,
    theme: &Theme,
) -> El {
    let path = &diff.path;
    let rel = relative_path(&desktop.model, path).to_owned();
    let (dir, name) = split_path(&rel);
    let open_path = rel.clone();
    let tool_key = tool_key.to_owned();
    let diff_path = path.clone();
    let cwd = desktop.model.thread_state().map(|state| state.cwd.as_str());
    let change = file_change_label(&diff.change, cwd);

    row()
        .key("diff-head")
        .w_full()
        .px(S10)
        .py(S6)
        .gap(S6)
        .center_y()
        .fill(theme.surface_recessed)
        .child(
            icon(ui::file_icon(name), ICON_MD)
                .color(theme.muted)
                .a11y_hidden(),
        )
        .child(
            row()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(S6)
                .center_y()
                .help(path)
                .child(
                    text(name)
                        .font(theme.mono_small)
                        .color(theme.text)
                        .truncate()
                        .min_w(0.0),
                )
                .children((!dir.is_empty()).then(|| {
                    text(dir.trim_end_matches('/'))
                        .font(theme.mono_small)
                        .color(theme.faint)
                        .truncate()
                        .shrink()
                        .min_w(0.0)
                }))
                .children(change.map(|label| {
                    text(label)
                        .key("change")
                        .font(theme.micro)
                        .color(theme.accent_text)
                        .truncate()
                        .shrink()
                        .min_w(0.0)
                })),
        )
        .child(ui::diff_stat(diff.added, diff.removed, theme))
        .child(
            rune_kit_core::Button::new("Open file")
                .variant(rune_kit_core::ButtonVariant::GhostMuted)
                .control_size(Size::Micro.kit())
                .icon(&ui::FILE)
                .on_press(move |desktop: &mut Desktop, tx: &mut Tx| {
                    desktop.timeline_open_file_preview(open_path.clone(), None, tx);
                })
                .build(&theme.kit)
                .key("open-file"),
        )
        .child(
            rune_kit_core::IconButton::new(&ui::COPY)
                .help("Copy patch")
                .variant(IconButtonVariant::GhostMuted)
                .control_size(Size::Micro.kit())
                .on_press(move |desktop: &mut Desktop, tx: &mut Tx| {
                    let Some(transcript) = desktop.model.transcript() else {
                        return;
                    };
                    let diff = transcript
                        .acp_partial
                        .iter()
                        .chain(&transcript.items)
                        .find_map(|item| match item {
                            TimelineItem::Tool(tool) if tool.key == tool_key => {
                                tool.record.diffs().nth(index)
                            }
                            TimelineItem::Tool(_)
                            | TimelineItem::User(_)
                            | TimelineItem::Text { .. }
                            | TimelineItem::Thinking { .. }
                            | TimelineItem::Plan(_)
                            | TimelineItem::Compaction(_)
                            | TimelineItem::Media(_)
                            | TimelineItem::SessionMessage(_)
                            | TimelineItem::Continued { .. }
                            | TimelineItem::TurnStatus { .. }
                            | TimelineItem::TaskResult(_)
                            | TimelineItem::Notice { .. }
                            | TimelineItem::TurnEnd(_) => None,
                        })
                        .filter(|diff| diff.path == diff_path);
                    if let Some(diff) = diff {
                        let text = desktop
                            .widgets
                            .timeline_rows
                            .tool_diff(&tool_key, index, diff)
                            .map_or_else(|| projected_diff(diff).patch(), FileDiff::patch);
                        tx.copy(text);
                    }
                })
                .build(&theme.kit)
                .key("copy-patch"),
        )
}

fn diff_line(line: &rune_kit_core::diff::Line, theme: &Theme) -> El {
    let (sign, sign_ink, wash, word_wash, ink) = match line.kind {
        LineKind::Added => (
            "+",
            theme.success,
            Some(theme.added),
            Some(theme.added_word),
            theme.text,
        ),
        LineKind::Removed => (
            "−",
            theme.danger,
            Some(theme.removed),
            Some(theme.removed_word),
            theme.text,
        ),
        LineKind::Context => (" ", theme.faint, None, None, theme.muted),
    };
    let spans = word_wash.map_or_else(Vec::new, |word| {
        line.changes
            .iter()
            .filter(|range| range.start < range.end && range.end <= line.text.len())
            .map(|range| Span {
                bg: Some(word),
                ..Span::new(range.start, range.end)
            })
            .collect()
    });
    let mut line_row = row()
        .w_full()
        .px(CARD_INSET)
        .gap(S4)
        .items_start()
        .child(
            text(sign)
                .font(theme.mono_small)
                .color(sign_ink)
                .w(S10)
                .a11y_hidden(),
        )
        .child(
            rich(line.text.clone(), spans)
                .font(theme.mono_small)
                .color(ink)
                .wrap_anywhere()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .selectable(true)
                .selection_color(theme.kit.selection()),
        );
    if let Some(wash) = wash {
        line_row = line_row.fill(wash);
    }
    line_row
}
