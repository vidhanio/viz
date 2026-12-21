#![expect(
    clippy::assert_is_empty,
    clippy::too_many_lines,
    reason = "markdown coverage scenarios keep source and assertions together"
)]

use ratatui::{
    style::{Color, Modifier},
    text::{Line, Span},
};
use unicode_width::UnicodeWidthStr;
use viz_app::theme::Appearance;

use super::render;
use crate::view::text::test_ink;

fn line_text(line: &Line<'_>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

fn texts(lines: &[Line<'_>]) -> Vec<String> {
    lines.iter().map(line_text).collect()
}

fn width_of_line(line: &Line<'_>) -> usize {
    line.spans
        .iter()
        .map(|span| UnicodeWidthStr::width(span.content.as_ref()))
        .sum()
}

fn assert_bounded(lines: &[Line<'_>], width: usize) {
    for line in lines {
        let line_width = width_of_line(line);
        assert!(
            line_width <= width,
            "line width {line_width} exceeds {width}: {:?}",
            line_text(line)
        );
    }
}

#[test]
fn headings_inline_styles_quotes_rules_and_nested_lists() {
    let ink = test_ink(Appearance::Dark);
    let source = "# Heading One\n\n\
## Heading Two\n\n\
### Heading Three\n\n\
#### Heading Four\n\n\
##### Heading Five\n\n\
###### Heading Six\n\n\
A **bold** *italic* ~~strike~~ `inline` [docs](https://example.com) paragraph.\n\n\
> quoted wisdom\n\n\
---\n\n\
- bullet\n  - nested bullet\n    1. ordered one\n    2. ordered two\n\n\
- [x] done task\n- [ ] pending task\n";
    let lines = render(source, 60, &ink);
    assert_bounded(&lines, 60);
    let rendered = texts(&lines);
    for heading in [
        "Heading One",
        "Heading Two",
        "Heading Three",
        "Heading Four",
        "Heading Five",
        "Heading Six",
    ] {
        assert!(
            rendered.iter().any(|line| line.trim() == heading),
            "missing {heading}: {rendered:?}"
        );
    }
    let find_line = |needle: &str| {
        lines
            .iter()
            .find(|line| line_text(line).contains(needle))
            .unwrap_or_else(|| panic!("missing line containing {needle}: {rendered:?}"))
    };
    let h1 = find_line("Heading One");
    assert_eq!(h1.spans[0].style.fg, Some(ink.accent_text));
    assert!(h1.spans[0].style.add_modifier.contains(Modifier::BOLD));
    let h2 = find_line("Heading Two");
    assert_eq!(h2.spans[0].style.fg, Some(ink.text_strong));
    assert!(h2.spans[0].style.add_modifier.contains(Modifier::BOLD));
    let h6 = find_line("Heading Six");
    assert_eq!(h6.spans[0].style.fg, Some(ink.faint));

    let all_spans: Vec<&Span<'_>> = lines.iter().flat_map(|line| &line.spans).collect();
    let has_style =
        |predicate: &dyn Fn(&Span<'_>) -> bool| all_spans.iter().any(|span| predicate(span));
    assert!(has_style(&|span| {
        span.content.contains("bold") && span.style.add_modifier.contains(Modifier::BOLD)
    }));
    assert!(has_style(&|span| {
        span.content.contains("italic") && span.style.add_modifier.contains(Modifier::ITALIC)
    }));
    assert!(has_style(&|span| {
        span.content.contains("strike") && span.style.add_modifier.contains(Modifier::CROSSED_OUT)
    }));
    assert!(has_style(&|span| {
        span.content.contains("inline")
            && span.style.bg == Some(ink.surface)
            && span.style.fg == Some(ink.info)
    }));
    assert!(has_style(&|span| {
        span.content.contains("docs")
            && span.style.fg == Some(ink.accent_text)
            && span.style.add_modifier.contains(Modifier::UNDERLINED)
    }));
    assert!(
        rendered
            .iter()
            .any(|line| line.contains("https://example.com"))
    );

    let quoted = find_line("quoted wisdom");
    assert!(line_text(quoted).starts_with("│ "));
    let rule = lines
        .iter()
        .find(|line| {
            let text = line_text(line);
            !text.is_empty() && text.chars().all(|character| character == '─')
        })
        .expect("horizontal rule");
    assert_eq!(line_text(rule).chars().count(), 60);

    assert!(rendered.iter().any(|line| line.contains("• bullet")));
    assert!(rendered.iter().any(|line| line.contains("◦ nested bullet")));
    assert!(rendered.iter().any(|line| line.contains("1. ordered one")));
    assert!(rendered.iter().any(|line| line.contains("2. ordered two")));
    assert!(rendered.iter().any(|line| line.contains("☑ done task")));
    assert!(rendered.iter().any(|line| line.contains("☐ pending task")));
}

#[test]
fn gfm_tables_honor_alignment_shrinking_and_wrapping() {
    let ink = test_ink(Appearance::Dark);
    let aligned = "| L | C | R |\n\
|:--|:-:|--:|\n\
| x | y | z |\n\
| longer | wider | widest |\n";
    let lines = render(aligned, 30, &ink);
    assert_bounded(&lines, 30);
    let rendered = texts(&lines);
    assert!(rendered[0].starts_with('┌'));
    assert!(rendered[0].ends_with('┐'));
    assert!(rendered.iter().any(|line| line.starts_with('├')));
    assert!(rendered.last().is_some_and(|line| line.starts_with('└')));
    let header = rendered
        .iter()
        .find(|line| line.contains('L') && line.contains('C') && line.contains('R'))
        .expect("header row");
    let cells: Vec<&str> = header.split('│').collect();
    assert_eq!(cells.len(), 5, "borders: {header:?}");
    let inner = |index: usize| -> &str {
        let raw = cells[index];
        &raw[1..raw.len() - 1]
    };
    assert!(inner(1).starts_with('L'), "left aligned: {:?}", inner(1));
    assert!(
        inner(2).starts_with(' ') && inner(2).ends_with(' '),
        "centered: {:?}",
        inner(2)
    );
    assert!(inner(3).ends_with('R'), "right aligned: {:?}", inner(3));

    let narrow = "| 名称 | 数量 |\n\
|:-----|-----:|\n\
| 你好世界😀 | 123456789 |\n\
| emoji 🎉🎉 | 42 |\n";
    for width in [20, 12, 6, 2, 1] {
        let lines = render(narrow, width, &ink);
        assert_bounded(&lines, width);
    }
    let wrapped = render(narrow, 20, &ink);
    let wrapped_text = texts(&wrapped).join("\n");
    assert!(wrapped_text.contains('┌') && wrapped_text.contains('└'));
    assert!(
        wrapped_text.contains("你好世") && wrapped_text.contains("界😀"),
        "{wrapped_text}"
    );
    let digits: String = wrapped_text.chars().filter(char::is_ascii_digit).collect();
    assert!(
        digits.contains("123456") && digits.contains("78942"),
        "{wrapped_text}"
    );
    assert!(wrapped_text.contains("emoji"), "{wrapped_text}");
    let body_rows = wrapped
        .iter()
        .filter(|line| line_text(line).starts_with('│'))
        .count();
    assert!(
        body_rows > 4,
        "cells must wrap across lines: {wrapped_text}"
    );

    let three_columns =
        "| a | b | c |\n|---|---|---|\n| longer cell | another wide cell | 你好世界😀🎉 |\n";
    for width in [20, 10, 4] {
        let lines = render(three_columns, width, &ink);
        assert_bounded(&lines, width);
    }
    assert!(render("", 20, &ink).is_empty());
}

#[test]
fn fenced_code_blocks_highlight_and_fall_back_cleanly() {
    let ink = test_ink(Appearance::Dark);
    let source = "```rust\nfn main() {\n    let greeting = \"hello\";\n    // comment\n}\n```\n";
    let lines = render(source, 52, &ink);
    assert_bounded(&lines, 52);
    let rendered = texts(&lines);
    assert!(rendered[0].contains("rust"), "{rendered:?}");
    assert!(rendered.iter().any(|line| line.contains("fn main")));
    assert!(rendered.iter().any(|line| line.contains("// comment")));
    let has_color = |expected: Color| {
        lines
            .iter()
            .flat_map(|line| &line.spans)
            .any(|span| span.style.fg == Some(expected) && span.style.bg == Some(ink.surface))
    };
    assert!(has_color(ink.syntax.keyword), "keyword color missing");
    assert!(has_color(ink.syntax.string), "string color missing");
    assert!(has_color(ink.syntax.comment), "comment color missing");
    assert!(rendered.iter().any(|line| line.starts_with("│ ")));
    assert!(rendered.last().is_some_and(|line| line.starts_with('╰')));

    let unknown = "```not-a-real-language\nplain text line\n```\n";
    let plain_lines = render(unknown, 30, &ink);
    assert_bounded(&plain_lines, 30);
    let plain_spans: Vec<&Span<'_>> = plain_lines
        .iter()
        .flat_map(|line| &line.spans)
        .filter(|span| span.content.contains("plain text"))
        .collect();
    assert_eq!(plain_spans.len(), 1);
    assert_eq!(plain_spans[0].style.fg, Some(ink.syntax.plain));

    for width in [1, 2, 3, 4, 5, 8, 20] {
        let lines = render(source, width, &ink);
        assert_bounded(&lines, width);
    }
    assert!(render(source, 0, &ink).is_empty());
}

#[test]
fn paragraphs_wrap_cjk_emoji_and_long_tokens_without_overflow() {
    let ink = test_ink(Appearance::Dark);
    let source = "你好世界😀🎉 **强调** 与 `code` 以及超长单词 supercalifragilisticexpialidocious";
    for width in [8, 12, 20, 33] {
        let lines = render(source, width, &ink);
        assert_bounded(&lines, width);
        let joined = texts(&lines).join("");
        assert!(joined.contains("你好世界😀🎉"));
        assert!(joined.contains("强调"));
        assert!(joined.contains("supercalifragilisticexpialidocious"));
    }
    let narrow = render("| 好 | 嗯 |\n|---|---|\n| 好 | 嗯 |\n", 1, &ink);
    assert_bounded(&narrow, 1);
}

#[test]
fn all_builtin_schemes_keep_markdown_code_legible() {
    use viz_app::theme::LEGIBLE;
    for appearance in [Appearance::Dark, Appearance::Light] {
        let ink = test_ink(appearance);
        let source = "# Title\n\n```rust\nfn main() { let x = \"s\"; // c\n}\n```\n\n| A | B |\n|---|---|\n| cjk 😀 | x |\n";
        let lines = render(source, 32, &ink);
        assert_bounded(&lines, 32);
        for line in &lines {
            for span in &line.spans {
                if span.style.fg == Some(ink.hairline) {
                    continue;
                }
                let (Some(Color::Rgb(red, green, blue)), Some(Color::Rgb(br, bg, bb))) =
                    (span.style.fg, span.style.bg.or(Some(ink.canvas)))
                else {
                    continue;
                };
                let fg = viz_app::theme::Rgba::from_srgb8([red, green, blue]);
                let bg = viz_app::theme::Rgba::from_srgb8([br, bg, bb]);
                assert!(
                    fg.contrast(bg) >= LEGIBLE,
                    "{appearance:?} low contrast for {:?}",
                    span.content
                );
            }
        }
    }
}

#[test]
fn tight_lists_keep_one_inline_run_and_task_markers_are_direct_only() {
    let ink = test_ink(Appearance::Dark);
    let lines = render(
        "- **bold** and `code` and *italic*\n- parent\n  - [x] child\n- [ ] own task\n",
        80,
        &ink,
    );
    assert_bounded(&lines, 80);
    let rendered = texts(&lines);
    let styled = lines
        .iter()
        .find(|line| line_text(line).contains("bold"))
        .expect("bold list line");
    let line_text_value = line_text(styled);
    assert!(line_text_value.contains("bold"), "{line_text_value}");
    assert!(line_text_value.contains("code"), "{line_text_value}");
    assert!(line_text_value.contains("italic"), "{line_text_value}");
    assert!(
        styled.spans.iter().any(|span| {
            span.content.contains("bold") && span.style.add_modifier.contains(Modifier::BOLD)
        }),
        "bold style preserved in inline run: {styled:?}"
    );
    assert!(
        styled
            .spans
            .iter()
            .any(|span| span.content.contains("code") && span.style.bg == Some(ink.surface)),
        "inline code style preserved: {styled:?}"
    );
    assert!(rendered.iter().any(|line| line.contains("☑ child")));
    assert!(rendered.iter().any(|line| line.contains("☐ own task")));
    assert!(
        rendered.iter().any(|line| line.contains("• parent")),
        "nested task marker must not mark its parent: {rendered:?}"
    );
    assert!(
        !rendered
            .iter()
            .any(|line| line.contains("☐ parent") || line.contains("☑ parent")),
        "sub-lists must not leak task markers upward: {rendered:?}"
    );
}

#[test]
fn deeply_nested_markdown_is_bounded_and_does_not_overflow() {
    let ink = test_ink(Appearance::Dark);
    let source = format!("{}deep thought", "> ".repeat(200));
    let lines = render(&source, 220, &ink);
    assert_bounded(&lines, 220);
    assert!(texts(&lines).join("\n").contains("deep thought"));
    let list = format!("- {}", "**nested** ".repeat(100));
    let lines = render(&list, 30, &ink);
    assert_bounded(&lines, 30);
}

#[test]
fn compact_cjk_table_shrinks_padding_before_crushing_wide_characters() {
    let ink = test_ink(Appearance::Dark);
    let source = "| 名称 | 状态 |\n|---|---|\n| 你好世界 | 完成 |\n";
    let lines = render(source, 9, &ink);
    assert_bounded(&lines, 9);
    let text = texts(&lines).join("\n");
    assert!(
        !text.contains('…'),
        "wide chars must not be crushed: {text}"
    );
    assert!(text.contains("你好世界") || (text.contains("你好") && text.contains("世界")));
    assert!(text.contains('┌') && text.contains('└'));
}
