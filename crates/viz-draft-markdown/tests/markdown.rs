//! Markdown outline structure and edit invariants through the public API.

use std::ops::Range;

use viz_draft_markdown::{
    EnterMode, IndentDirection, Outline, SpanKind, TabOutcome, TextReplacement, toggle_wrap,
};

fn assert_boundaries(text: &str, outline: &Outline) {
    for span in outline.spans() {
        assert!(
            text.is_char_boundary(span.range.start) && text.is_char_boundary(span.range.end),
            "span {:?} splits a character in {text:?}",
            span.range
        );
    }
}

#[test]
fn editing_matches_parser_structure() {
    for (text, next) in [("1. first", "\n2. "), ("> first", "\n> ")] {
        let outline = Outline::parse(text, &[]);
        let edit = outline.enter_edit(text, text.len()..text.len(), EnterMode::Newline);
        assert_eq!(edit.expect("continuation").text, next, "{text:?}");
    }
    for text in ["```\n> ```", "  ```\ncode", "> ```\n> code"] {
        let outline = Outline::parse(text, &[]);
        assert!(
            outline.in_fence(0),
            "caret before the opener must stay editable in {text:?}"
        );
        assert!(
            outline.enter_edit(text, 0..0, EnterMode::Plain).is_some(),
            "plain Enter must not submit before {text:?}"
        );
    }
    let fence = "```rs\n  let x = 1;";
    let outline = Outline::parse(fence, &[]);
    let edit = outline
        .enter_edit(fence, fence.len()..fence.len(), EnterMode::Plain)
        .expect("fence line");
    assert_eq!(edit.text, "\n  ");
    assert_eq!(edit.selection, fence.len() + 3..fence.len() + 3);
    let fence = "```rust\nbody\n```";
    let outline = Outline::parse(fence, &[]);
    let parsed = &outline.fences()[0];
    assert_eq!(parsed.editable, 0..13);
    assert_eq!(parsed.opening, 0..7);
    assert_eq!(parsed.body, 8..13);
    assert_eq!(parsed.closing, 13..16);

    let continuation = [
        ("9) item", "\n10) "),
        ("  - item", "\n  - "),
        ("- [ ] task", "\n- [ ] "),
    ];
    for (text, next) in continuation {
        let outline = Outline::parse(text, &[]);
        let edit = outline.enter_edit(text, text.len()..text.len(), EnterMode::Newline);
        assert_eq!(edit.expect("continuation").text, next, "{text:?}");
    }
    for text in ["+1. item", "    - item", "1234567890. item", "  - [x] "] {
        let outline = Outline::parse(text, &[]);
        assert!(
            outline.enter_edit(text, 4..4, EnterMode::Newline).is_none(),
            "unexpected continuation for {text:?}"
        );
    }
    let nested = "  - item";
    let outline = Outline::parse(nested, &[]);
    assert!(matches!(
        outline.tab_edit(nested, nested.len()..nested.len(), IndentDirection::Outdent),
        TabOutcome::Replace(TextReplacement { ref range, .. }) if *range == (0..2)
    ));
}

#[test]
fn span_ranges_stay_in_source_bounds() {
    let text = "-   parent\n    > - child";
    let outline = Outline::parse(text, &[]);
    let markers: Vec<_> = outline
        .spans()
        .iter()
        .filter(|span| span.kind == SpanKind::ListMarker)
        .map(|span| span.range.clone())
        .collect();
    assert_eq!(
        markers,
        [0..1, 17..18],
        "nested list marker must cover the parser's item offset"
    );
    for (text, quote) in [("> a\n界🙂", 2..3), ("> a\r\n界🙂", 2..3)] {
        let outline = Outline::parse(text, &[]);
        assert_boundaries(text, &outline);
        let quote_text: Vec<_> = outline
            .spans()
            .iter()
            .filter(|span| span.kind == SpanKind::QuoteText)
            .map(|span| span.range.clone())
            .collect();
        assert_eq!(quote_text, [quote], "{text:?}");
    }
}

#[test]
fn masked_spans_keep_parser_structure() {
    for (text, mask) in [
        ("@x\n# h", 0..3),
        ("@x\r\n# h", 0..4),
        ("# 界", 2..5),
        ("界", 10..20),
        ("界", 1..2),
    ] {
        let outline = Outline::parse(text, std::slice::from_ref(&mask));
        assert_boundaries(text, &outline);
        if text.contains('#') {
            assert!(
                outline
                    .spans()
                    .iter()
                    .any(|span| matches!(span.kind, SpanKind::Heading(1))),
                "multiline mask must preserve line boundaries in {text:?}"
            );
        }
    }
    let text = "*@foo*";
    let mask = 1..5;
    let outline = Outline::parse(text, std::slice::from_ref(&mask));
    assert!(
        !outline
            .spans()
            .iter()
            .any(|span| matches!(span.kind, SpanKind::Emphasis | SpanKind::Strong))
    );
    let text = "use `@foo`";
    let mask = 5..9;
    let outline = Outline::parse(text, std::slice::from_ref(&mask));
    assert!(outline.in_code(text, text.find("@foo").expect("masked code")));
    let text = "``x``";
    let outline = Outline::parse(text, &[]);
    assert!(!outline.in_code(text, 0));
    assert!(outline.in_code(text, 1));
    assert!(!outline.in_code(text, text.len()));
}

fn assert_replacement_valid(text: &str, edit: &TextReplacement) {
    assert!(edit.range.start <= edit.range.end && edit.range.end <= text.len());
    assert!(text.is_char_boundary(edit.range.start));
    assert!(text.is_char_boundary(edit.range.end));
    let mut applied = text.to_owned();
    applied.replace_range(edit.range.clone(), &edit.text);
    assert!(edit.selection.start <= edit.selection.end && edit.selection.end <= applied.len());
    assert!(applied.is_char_boundary(edit.selection.start));
    assert!(applied.is_char_boundary(edit.selection.end));
}

proptest::proptest! {
    #[test]
    fn outline_and_edits_stay_on_utf8_boundaries(
        text in "[a-zA-Z0-9 `~*_#>\\-\\+\\.\\[\\]\\(\\)\\r\\n\\t界🙂]{0,96}",
        masks in proptest::collection::vec((0usize..120, 0usize..120), 0..5),
        sel_start in 0usize..120,
        sel_end in 0usize..120,
    ) {
        let mask_ranges: Vec<Range<usize>> = masks
            .into_iter()
            .map(|(start, end)| start..end)
            .collect();
        let outline = Outline::parse(&text, &mask_ranges);
        assert_boundaries(&text, &outline);
        for fence in outline.fences() {
            for range in [&fence.opening, &fence.body, &fence.closing] {
                assert!(range.start <= range.end && range.end <= text.len());
                assert!(text.is_char_boundary(range.start));
                assert!(text.is_char_boundary(range.end));
            }
        }
        let selection = sel_start..sel_end;
        for mode in [EnterMode::Plain, EnterMode::Newline] {
            if let Some(edit) = outline.enter_edit(&text, selection.clone(), mode) {
                assert_replacement_valid(&text, &edit);
            }
        }
        for direction in [IndentDirection::Indent, IndentDirection::Outdent] {
            if let TabOutcome::Replace(edit) = outline.tab_edit(&text, selection.clone(), direction) {
                assert_replacement_valid(&text, &edit);
            }
        }
        for delim in ["*", "**", "`", "~~"] {
            if let Some(edit) = toggle_wrap(&text, selection.clone(), delim) {
                assert_replacement_valid(&text, &edit);
            }
        }
    }
}
