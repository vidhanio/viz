//! Syntax highlighting tests for common languages, unknown-language fallback,
//! and span partition invariants.
#![expect(
    clippy::too_many_lines,
    reason = "one language matrix test covers all required lexers together"
)]

use proptest::prelude::*;
use viz_app::highlight::{HighlightSpan, Highlighter, SyntaxRole, highlight_lines};

fn non_plain_roles(spans: &[HighlightSpan]) -> Vec<SyntaxRole> {
    spans
        .iter()
        .map(|span| span.role)
        .filter(|role| *role != SyntaxRole::Plain)
        .collect()
}

fn assert_partition(source: &str, spans: &[Vec<HighlightSpan>]) {
    let lines: Vec<&str> = source
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect();
    assert_eq!(spans.len(), lines.len());
    for (line, line_spans) in lines.iter().zip(spans) {
        assert_line_spans(line, line_spans);
    }
}

fn assert_line_spans(line: &str, spans: &[HighlightSpan]) {
    let mut cursor = 0_usize;
    for span in spans {
        assert!(!span.range.is_empty(), "empty span in {line:?}");
        assert_eq!(span.range.start, cursor, "gap/overlap in {line:?}");
        assert!(line.is_char_boundary(span.range.start));
        assert!(line.is_char_boundary(span.range.end));
        assert!(span.range.end <= line.len());
        let _slice = &line[span.range.clone()];
        cursor = span.range.end;
    }
    assert_eq!(cursor, line.len(), "spans must cover {line:?}");
}

#[test]
fn highlights_rust_typescript_json_bash_and_python() {
    let rust = "fn main() {\n    // greet\n    let message = \"hello\";\n    let count = 42;\n}\n";
    let spans = highlight_lines("rust", rust);
    assert_partition(rust, &spans);
    let roles = non_plain_roles(&spans.concat());
    assert!(
        roles.contains(&SyntaxRole::Keyword),
        "rust roles: {roles:?}"
    );
    assert!(roles.contains(&SyntaxRole::String), "rust roles: {roles:?}");
    assert!(
        roles.contains(&SyntaxRole::Comment),
        "rust roles: {roles:?}"
    );
    assert!(
        roles.contains(&SyntaxRole::Constant),
        "rust roles: {roles:?}"
    );
    assert!(
        roles.contains(&SyntaxRole::Function),
        "rust roles: {roles:?}"
    );

    let ts = "interface User { name: string }\nconst user: User = { name: \"Ada\" };\nfunction greet(user: User) { return user.name; }\n";
    let spans = highlight_lines("typescript", ts);
    assert_partition(ts, &spans);
    let roles = non_plain_roles(&spans.concat());
    assert!(roles.contains(&SyntaxRole::Keyword), "ts roles: {roles:?}");
    assert!(roles.contains(&SyntaxRole::String), "ts roles: {roles:?}");
    assert!(roles.contains(&SyntaxRole::Property), "ts roles: {roles:?}");

    let json = "{\n  \"name\": \"viz\",\n  \"count\": 3,\n  \"ok\": true\n}\n";
    let spans = highlight_lines("json", json);
    assert_partition(json, &spans);
    let roles = non_plain_roles(&spans.concat());
    assert!(
        roles.contains(&SyntaxRole::Property),
        "json roles: {roles:?}"
    );
    assert!(roles.contains(&SyntaxRole::String), "json roles: {roles:?}");
    assert!(
        roles.contains(&SyntaxRole::Constant),
        "json roles: {roles:?}"
    );

    let bash = "#!/bin/bash\nif [ -f file ]; then\n  echo \"hello\" # comment\nfi\n";
    let spans = highlight_lines("bash", bash);
    assert_partition(bash, &spans);
    let roles = non_plain_roles(&spans.concat());
    assert!(
        roles.contains(&SyntaxRole::Keyword),
        "bash roles: {roles:?}"
    );
    assert!(roles.contains(&SyntaxRole::String), "bash roles: {roles:?}");
    assert!(
        roles.contains(&SyntaxRole::Comment),
        "bash roles: {roles:?}"
    );

    let python =
        "def greet(name: str) -> str:\n    # comment\n    return \"hi \" + name\nvalue = 42\n";
    let spans = highlight_lines("python", python);
    assert_partition(python, &spans);
    let roles = non_plain_roles(&spans.concat());
    assert!(roles.contains(&SyntaxRole::Keyword), "py roles: {roles:?}");
    assert!(roles.contains(&SyntaxRole::String), "py roles: {roles:?}");
    assert!(roles.contains(&SyntaxRole::Comment), "py roles: {roles:?}");
    assert!(roles.contains(&SyntaxRole::Constant), "py roles: {roles:?}");
}

#[test]
fn unknown_and_plain_languages_fall_back_to_plain_without_panicking() {
    for language in [
        "unknown-language",
        "not-a-real-language",
        "",
        "plain",
        "text",
    ] {
        let source = "some source\nsecond line\n";
        let spans = highlight_lines(language, source);
        assert_partition(source, &spans);
        for line in spans {
            assert!(
                line.iter().all(|span| span.role == SyntaxRole::Plain),
                "{language:?} should fall back to plain spans"
            );
        }
    }
    let mut highlighter = Highlighter::new("no-such-lexer", "abc");
    assert_eq!(highlighter.line_count(), 1);
    assert_eq!(
        highlighter.line(0),
        vec![HighlightSpan {
            range: 0..3,
            role: SyntaxRole::Plain,
        }]
    );
    assert_eq!(highlighter.line(99).len(), 0);

    let empty = highlight_lines("rust", "");
    assert!(empty.is_empty() || empty.iter().all(Vec::is_empty));
    assert_eq!(
        Highlighter::new("rust", &"x".repeat(50_000)).line_count(),
        1
    );
}

#[test]
fn multibyte_emoji_combining_and_crlf_spans_are_valid_utf8_slices() {
    let sources = [
        (
            "rust",
            "fn café_λ() {\r\n    let emoji = \"🔥🚀\";\r\n    let combining = \"e\u{301}\";\r\n}\r\n",
        ),
        (
            "python",
            "# 注释\r\ndef f(π):\r\n    return \"héllo🔥\"\r\n",
        ),
        (
            "typescript",
            "const café: string = \"e\u{301}λ中\";\r\n// 🔥\r\n",
        ),
        ("unknown", "🔥e\u{301}λ中\r\nline two\r\n"),
    ];
    for (language, source) in sources {
        let mut highlighter = Highlighter::new(language, source);
        let expected: Vec<&str> = source
            .split('\n')
            .map(|line| line.strip_suffix('\r').unwrap_or(line))
            .collect();
        assert_eq!(highlighter.line_count(), expected.len(), "{language}");
        for (index, line) in expected.iter().enumerate() {
            assert_eq!(highlighter.line_text(index), Some(*line), "{language}");
            let spans = highlighter.line(index);
            assert_line_spans(line, &spans);
        }
    }
}

#[test]
fn syntax_role_maps_one_to_one_onto_theme_syntax_fields() {
    let roles = [
        SyntaxRole::Keyword,
        SyntaxRole::String,
        SyntaxRole::Constant,
        SyntaxRole::Comment,
        SyntaxRole::TypeName,
        SyntaxRole::Function,
        SyntaxRole::Property,
        SyntaxRole::Punctuation,
        SyntaxRole::Inserted,
        SyntaxRole::Deleted,
        SyntaxRole::Plain,
        SyntaxRole::Regex,
    ];
    let syntax = viz_app::theme::Syntax {
        keyword: 1_u8,
        string: 2,
        constant: 3,
        comment: 4,
        type_name: 5,
        function: 6,
        property: 7,
        punctuation: 8,
        inserted: 9,
        deleted: 10,
        plain: 11,
        regex: 12,
    };
    let inks: Vec<u8> = roles.into_iter().map(|role| *role.ink(&syntax)).collect();
    assert_eq!(inks, (1_u8..=12).collect::<Vec<_>>());
}

fn test_char() -> impl Strategy<Value = char> {
    prop::sample::select(vec![
        'a', 'Z', '0', ' ', '_', '(', ')', '{', '}', ';', '"', '\'', '.', '/', ':', '=', '+', '-',
        '#', 'é', 'λ', '中', '🔥', '🚀', 'e', '\u{0301}', '\u{0308}', 'π', 'ß',
    ])
}

proptest! {
    #[test]
    fn highlighted_spans_are_ordered_disjoint_and_cover_every_line(
        lines in prop::collection::vec(prop::collection::vec(test_char(), 0..=30), 1..=6),
        crlf in any::<bool>(),
        trailing_separator in any::<bool>(),
        language in prop::sample::select(vec![
            "rust", "typescript", "json", "bash", "python", "unknown", "", "plain",
        ]),
    ) {
        let separator = if crlf { "\r\n" } else { "\n" };
        let lines: Vec<String> = lines
            .into_iter()
            .map(|chars| chars.into_iter().collect())
            .collect();
        let joined = lines.join(separator);
        let source = if trailing_separator {
            format!("{joined}{separator}")
        } else {
            joined
        };
        let expected: Vec<&str> = source
            .split('\n')
            .map(|line| line.strip_suffix('\r').unwrap_or(line))
            .collect();
        let mut highlighter = Highlighter::new(language, &source);
        prop_assert_eq!(highlighter.line_count(), expected.len());
        for (index, line) in expected.iter().enumerate() {
            let line_spans = highlighter.line(index);
            let mut cursor = 0;
            for span in &line_spans {
                prop_assert!(span.range.start < span.range.end);
                prop_assert_eq!(span.range.start, cursor);
                prop_assert!(span.range.end <= line.len());
                prop_assert!(line.is_char_boundary(span.range.start));
                prop_assert!(line.is_char_boundary(span.range.end));
                let _slice = &line[span.range.clone()];
                cursor = span.range.end;
            }
            prop_assert_eq!(cursor, line.len());
        }
    }
}
