//! ACP edit diff rendering: unified hunk headers, `+`/`-`/` ` gutters, line
//! washes, and subtle word-level `added_word`/`removed_word` highlights.

use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};
use viz_app::presentation::{DiffKind, DiffLine, DiffPreview};

use crate::view::text::{Ink, clip_spans, push_text, width_of, wrap_preformatted_spans};

#[derive(Debug, Default)]
pub(super) struct Rendered {
    pub lines: Vec<Line<'static>>,
    /// Diff lines hidden by the caller's line budget.
    pub hidden: usize,
}

#[derive(Debug, Clone, Copy)]
struct LinePaint {
    prefix: &'static str,
    base_bg: Option<Color>,
    word_bg: Option<Color>,
    fg: Color,
    gutter_fg: Color,
    changed_kind: DiffKind,
}

const fn paint_for(kind: DiffKind, ink: &Ink) -> LinePaint {
    match kind {
        DiffKind::Insert => LinePaint {
            prefix: "+ ",
            base_bg: Some(ink.added),
            word_bg: Some(ink.added_word),
            fg: ink.text_strong,
            gutter_fg: ink.text_strong,
            changed_kind: DiffKind::Insert,
        },
        DiffKind::Delete => LinePaint {
            prefix: "- ",
            base_bg: Some(ink.removed),
            word_bg: Some(ink.removed_word),
            fg: ink.text_strong,
            gutter_fg: ink.text_strong,
            changed_kind: DiffKind::Delete,
        },
        DiffKind::Equal => LinePaint {
            prefix: "  ",
            base_bg: None,
            word_bg: None,
            fg: ink.text_secondary,
            gutter_fg: ink.faint,
            changed_kind: DiffKind::Equal,
        },
    }
}

fn content_spans(line: &DiffLine, paint: LinePaint) -> Vec<Span<'static>> {
    let base_style = paint_style(paint.fg, paint.base_bg, false);
    let word_style = paint_style(paint.fg, paint.word_bg, true);
    let mut out = Vec::new();
    let mut cursor = 0_usize;
    for segment in &line.segments {
        let start = segment.range.start.min(line.text.len());
        let end = segment.range.end.min(line.text.len());
        if start < cursor
            || start >= end
            || !line.text.is_char_boundary(start)
            || !line.text.is_char_boundary(end)
        {
            continue;
        }
        if start > cursor
            && let Some(piece) = line.text.get(cursor..start)
        {
            push_text(&mut out, piece, base_style);
        }
        let style = if segment.kind == paint.changed_kind && paint.word_bg.is_some() {
            word_style
        } else {
            base_style
        };
        if let Some(piece) = line.text.get(start..end) {
            push_text(&mut out, piece, style);
        }
        cursor = end;
    }
    if cursor < line.text.len()
        && let Some(piece) = line.text.get(cursor..)
    {
        push_text(&mut out, piece, base_style);
    }
    out
}

fn paint_style(fg: Color, bg: Option<Color>, bold: bool) -> Style {
    let style = Style::new().fg(fg);
    let style = bg.map_or(style, |background| style.bg(background));
    if bold {
        style.add_modifier(Modifier::BOLD)
    } else {
        style
    }
}

fn render_line(line: &DiffLine, width: usize, ink: &Ink) -> Vec<Line<'static>> {
    if width == 0 {
        return Vec::new();
    }
    let paint = paint_for(line.kind, ink);
    let spans = content_spans(line, paint);
    let content_width = width.saturating_sub(2);
    let wrapped = wrap_preformatted_spans(&spans, content_width);
    let gutter_style = Style::new().fg(paint.gutter_fg);
    let gutter_style = paint.base_bg.map_or(gutter_style, |background| {
        gutter_style.bg(background).add_modifier(Modifier::BOLD)
    });
    let mut lines = Vec::with_capacity(wrapped.len());
    for (index, wrapped_spans) in wrapped.into_iter().enumerate() {
        let mut row = Vec::new();
        if index == 0 {
            push_text(&mut row, paint.prefix, gutter_style);
        } else {
            push_text(&mut row, "  ", gutter_style);
        }
        let used = width_of(&wrapped_spans);
        row.extend(wrapped_spans);
        if let Some(background) = paint.base_bg {
            let fill = content_width.saturating_sub(used);
            if fill > 0 {
                push_text(
                    &mut row,
                    &" ".repeat(fill),
                    Style::new().fg(paint.fg).bg(background),
                );
            }
        }
        lines.push(Line::from(clip_spans(&row, width)));
    }
    lines
}

#[expect(
    clippy::too_many_arguments,
    reason = "hunk header formats old/new starts, lengths, width, and palette directly"
)]
fn hunk_header(
    old_start: usize,
    old_len: usize,
    new_start: usize,
    new_len: usize,
    width: usize,
    ink: &Ink,
) -> Line<'static> {
    let text = format!(
        "@@ -{},{} +{},{} @@",
        if old_len == 0 {
            old_start
        } else {
            old_start.saturating_add(1)
        },
        old_len,
        if new_len == 0 {
            new_start
        } else {
            new_start.saturating_add(1)
        },
        new_len
    );
    let style = Style::new().fg(ink.muted).bg(ink.surface);
    let mut spans = Vec::new();
    push_text(&mut spans, &text, style);
    let used = width_of(&spans);
    let fill = width.saturating_sub(used);
    if fill > 0 {
        push_text(&mut spans, &" ".repeat(fill), style);
    }
    Line::from(clip_spans(&spans, width))
}

/// Renders a structured diff preview, optionally stopping after `max_lines`
/// content lines (excluding hunk headers).
pub(super) fn render(
    preview: &DiffPreview,
    width: usize,
    max_lines: Option<usize>,
    ink: &Ink,
) -> Rendered {
    if width == 0 {
        return Rendered::default();
    }
    let budget = max_lines.unwrap_or(usize::MAX);
    let mut rendered = Rendered::default();
    let mut shown = 0_usize;
    if preview.hunks.is_empty() {
        for line in &preview.lines {
            if shown >= budget {
                rendered.hidden += 1;
                continue;
            }
            rendered.lines.extend(render_line(line, width, ink));
            shown += 1;
        }
        return rendered;
    }
    for hunk in &preview.hunks {
        let mut hunk_lines = Vec::new();
        let mut hunk_shown = 0_usize;
        for line in &hunk.lines {
            if shown >= budget {
                rendered.hidden += 1;
                continue;
            }
            hunk_lines.extend(render_line(line, width, ink));
            shown += 1;
            hunk_shown += 1;
        }
        if hunk_shown > 0 {
            rendered.lines.push(hunk_header(
                hunk.old_start,
                hunk.old_len,
                hunk.new_start,
                hunk.new_len,
                width,
                ink,
            ));
            rendered.lines.extend(hunk_lines);
        }
    }
    rendered
}

#[cfg(test)]
mod tests {
    use ratatui::style::Color as TestColor;
    use viz_app::{
        presentation::diff_preview,
        protocol::ToolDiff,
        theme::{Appearance, LEGIBLE, Rgba},
    };

    use super::render;
    use crate::view::text::test_ink;

    fn preview() -> viz_app::presentation::DiffPreview {
        diff_preview(
            &ToolDiff {
                path: "crates/viz-server/src/threads/executor.rs".into(),
                old_text: "let execution = Execution::Cold;\nlet generation = 0;\n".into(),
                new_text:
                    "let mut execution = Execution::Opening;\nlet generation = self.generation;\n"
                        .into(),
            },
            Some("crates/viz-server/src/threads/executor.rs"),
            60,
        )
    }

    fn line_text(line: &ratatui::text::Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn diff_renders_gutters_hunks_and_word_washes() {
        for appearance in [Appearance::Dark, Appearance::Light] {
            let ink = test_ink(appearance);
            let rendered = render(&preview(), 80, None, &ink);
            let texts: Vec<String> = rendered.lines.iter().map(line_text).collect();
            assert!(texts[0].starts_with("@@ -1,2 +1,2 @@"), "{texts:?}");
            assert!(texts.iter().any(|line| line.starts_with("- let execution")));
            assert!(
                texts
                    .iter()
                    .any(|line| line.starts_with("+ let mut execution"))
            );
            assert!(
                texts
                    .iter()
                    .any(|line| line.starts_with("- let generation"))
            );
            assert!(
                texts
                    .iter()
                    .any(|line| line.starts_with("+ let generation"))
            );
            let backgrounds: Vec<Option<TestColor>> = rendered
                .lines
                .iter()
                .flat_map(|line| line.spans.iter().map(|span| span.style.bg))
                .collect();
            assert!(
                backgrounds.contains(&Some(ink.added_word)),
                "added word wash missing for {appearance:?}"
            );
            assert!(
                backgrounds.contains(&Some(ink.removed_word)),
                "removed word wash missing for {appearance:?}"
            );
            assert!(
                backgrounds.contains(&Some(ink.added)),
                "added line wash missing for {appearance:?}"
            );
            assert!(
                backgrounds.contains(&Some(ink.removed)),
                "removed line wash missing for {appearance:?}"
            );
            for line in &rendered.lines {
                for span in &line.spans {
                    let fg = rgb(span.style.fg.expect("diff span foreground"));
                    let bg = span.style.bg.map_or_else(|| rgb(ink.canvas), rgb);
                    let contrast = fg.contrast(bg);
                    assert!(
                        contrast >= LEGIBLE,
                        "{appearance:?} diff text contrast {contrast:.3} failed for {:?} on {:?}",
                        span.content,
                        bg
                    );
                }
            }
        }
    }

    #[test]
    fn diff_respects_line_budget_and_reports_hidden_lines() {
        let ink = test_ink(Appearance::Dark);
        let preview = preview();
        let all = render(&preview, 80, None, &ink);
        let limited = render(&preview, 80, Some(2), &ink);
        assert!(limited.lines.len() < all.lines.len());
        assert!(limited.hidden > 0);
        assert!(
            limited
                .lines
                .iter()
                .any(|line| line_text(line).starts_with("@@"))
        );
        let tiny = render(&preview, 4, None, &ink);
        assert_ne!(tiny.lines, [] as [ratatui::prelude::Line<'_>; 0]);
        for line in tiny.lines {
            assert!(super::width_of(&line.spans) <= 4);
        }
    }

    #[test]
    fn diff_handles_empty_text_and_narrow_widths() {
        let ink = test_ink(Appearance::Light);
        let from = |old_text: &str, new_text: &str| {
            diff_preview(
                &ToolDiff {
                    path: "x".into(),
                    old_text: old_text.into(),
                    new_text: new_text.into(),
                },
                Some("x"),
                60,
            )
        };
        let empty = render(&from("", "new line"), 20, None, &ink);
        assert!(
            empty
                .lines
                .iter()
                .any(|line| line_text(line).starts_with("+ new line"))
        );
        assert!(
            empty
                .lines
                .iter()
                .any(|line| line_text(line).starts_with("@@ -0,0 +1,1 @@")),
            "empty old file hunk header: {:?}",
            empty.lines.iter().map(line_text).collect::<Vec<_>>()
        );
        let narrow = render(&from("删除这一行内容", "新增这一行内容"), 5, None, &ink);
        for line in &narrow.lines {
            assert!(super::width_of(&line.spans) <= 5);
        }
    }

    #[test]
    fn indentation_only_edits_preserve_whitespace() {
        let ink = test_ink(Appearance::Dark);
        let preview = diff_preview(
            &ToolDiff {
                path: "x.rs".into(),
                old_text: "fn main() {\n  let x = 1;\n}\n".into(),
                new_text: "fn main() {\n    let x = 1;\n}\n".into(),
            },
            Some("x.rs"),
            60,
        );
        let rendered = render(&preview, 60, None, &ink);
        let texts: Vec<String> = rendered.lines.iter().map(line_text).collect();
        assert!(
            texts.iter().any(|line| line.trim_end() == "-   let x = 1;"),
            "two-space deletion must stay two spaces: {texts:?}"
        );
        assert!(
            texts
                .iter()
                .any(|line| line.trim_end() == "+     let x = 1;"),
            "four-space insertion must stay four spaces: {texts:?}"
        );
    }

    #[test]
    fn tab_indented_diff_lines_expand_to_spaces() {
        let ink = test_ink(Appearance::Dark);
        let preview = diff_preview(
            &ToolDiff {
                path: "x.rs".into(),
                old_text: "fn main() {\n\tlet x = 1;\n}\n".into(),
                new_text: "fn main() {\n\t\tlet x = 1;\n}\n".into(),
            },
            Some("x.rs"),
            60,
        );
        let rendered = render(&preview, 60, None, &ink);
        let texts: Vec<String> = rendered
            .lines
            .iter()
            .map(|line| line_text(line).trim_end().to_owned())
            .collect();
        assert!(
            texts.iter().any(|line| line == "-     let x = 1;"),
            "single tab expands to four spaces: {texts:?}"
        );
        assert!(
            texts.iter().any(|line| line == "+         let x = 1;"),
            "double tab expands to eight spaces: {texts:?}"
        );
        assert!(texts.iter().all(|line| !line.contains('\t')));
    }

    fn rgb(color: TestColor) -> Rgba {
        let TestColor::Rgb(red, green, blue) = color else {
            panic!("expected RGB role, got {color:?}");
        };
        Rgba::from_srgb8([red, green, blue])
    }
}
