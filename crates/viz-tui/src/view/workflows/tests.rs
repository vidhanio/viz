#![expect(
    clippy::assert_is_empty,
    reason = "empty highlight output is asserted explicitly"
)]

use ratatui::style::Style;

use super::{format_percent, format_reset, highlight_snippet};

#[test]
fn formats_usage_percentages_and_reset_times() {
    assert_eq!(format_percent(0.0), "0%");
    assert_eq!(format_percent(42.0), "42%");
    assert_eq!(format_percent(18.5), "18.5%");
    assert_eq!(format_percent(128.0), "100%");
    assert_eq!(format_percent(f32::NAN), "0%");
    let reset = format_reset(1_700_000_000_000);
    assert!(reset.contains("2023-11-14"), "{reset}");
    assert!(reset.ends_with("UTC"), "{reset}");
    assert_eq!(format_reset(i64::MAX), "unknown");
}

#[test]
fn snippet_highlighting_cleans_whitespace_and_marks_query_terms() {
    let base = Style::default();
    let matched = Style::default().bold();
    let spans = highlight_snippet("hello\n  WORLD  from viz", "world hello", base, matched);
    let text = spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect::<String>();
    assert_eq!(text, "hello WORLD from viz");
    assert_eq!(spans[0].content, "hello");
    assert_eq!(spans[1].content, " ");
    assert_eq!(spans[2].content, "WORLD");
    assert_eq!(spans[3].content, " from viz");
    assert_eq!(spans[0].style, matched);
    assert_eq!(spans[2].style, matched);
    assert_eq!(spans[3].style, base);
    assert!(highlight_snippet("", "x", base, matched).is_empty());
}

#[test]
fn text_prompt_validation_error_and_footer_both_render() {
    use ratatui::{Terminal, backend::TestBackend};
    use viz_app::{
        EnvId,
        theme::{Appearance, Scheme},
    };

    use super::prompt;
    use crate::{
        App,
        dialog::{PromptPurpose, TextInput, TextPrompt},
    };

    let app = App::new(EnvId::local(), &Scheme::default_for(Appearance::Dark));
    let mut text_prompt = TextPrompt::new(
        "New branch name",
        "Managed worktree branch, created from HEAD if absent",
        TextInput::new("bad branch"),
        PromptPurpose::NewThreadBranch {
            env: EnvId::local(),
            cwd: "/tmp".into(),
        },
    );
    text_prompt.fail("branch name cannot contain whitespace");
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).expect("terminal");
    terminal
        .draw(|frame| prompt(frame, &text_prompt, &app.roles))
        .expect("render");
    let buffer = terminal.backend().buffer();
    let row_text = |row: u16| -> String {
        (0..80)
            .map(|column| buffer[(column, row)].symbol())
            .collect::<String>()
            .trim_end()
            .to_owned()
    };
    let lines: Vec<String> = (0..24).map(row_text).collect();
    let error_row = lines
        .iter()
        .position(|line| line.contains("! branch name cannot contain whitespace"))
        .expect("validation error must be visible");
    let footer_row = lines
        .iter()
        .position(|line| line.contains("Enter accept"))
        .expect("footer must be visible");
    assert_ne!(
        error_row, footer_row,
        "error and footer occupy distinct rows"
    );
    assert!(lines.iter().any(|line| line.contains("bad branch")));
}
