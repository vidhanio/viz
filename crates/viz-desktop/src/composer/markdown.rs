//! Desktop Markdown decorations and Rune keyboard adapter for the live
//! composer draft, backed by [`viz_draft_markdown`].

use std::ops::Range;

use rune::{Color, Key, KeyEvent, Span, TextEdit};
use rune_kit_core::syntax::Highlighter;
use viz_draft_markdown::{
    EnterMode, IndentDirection, Outline, SpanKind, TabOutcome, TextReplacement, toggle_wrap,
    wrap_selection,
};

use crate::theme::Theme;

/// A struck-through byte range and the ink it uses.
#[derive(Debug, Clone, Copy)]
pub struct Strike {
    pub start: usize,
    pub end: usize,
    pub color: Option<Color>,
}

#[derive(Default)]
pub struct Decorations {
    pub spans: Vec<Span>,
    pub strikes: Vec<Strike>,
}

/// Structure derived from the editor text and atomic reference marks.
#[derive(Default)]
pub struct DraftOutline {
    pub(crate) pills: Vec<viz_client::draft::DraftPill>,
    pub(crate) char_count: usize,
    pub(crate) marks: Vec<(Range<usize>, String)>,
    pub(crate) dark: bool,
    pub(crate) decorations: Decorations,
    pub(crate) outline: Outline,
}

impl DraftOutline {
    pub fn parse(edit: &TextEdit, dark: bool) -> Self {
        let marks: Vec<(Range<usize>, String)> = edit
            .pills()
            .map(|(range, mark)| (range, mark.to_owned()))
            .collect();
        let mut pills: Vec<_> = marks
            .iter()
            .filter_map(|(range, mark)| {
                Some(viz_client::draft::DraftPill {
                    range: range.clone(),
                    reference: viz_client::draft::PillRef::from_mark(mark)?,
                })
            })
            .collect();
        pills.sort_by_key(|pill| pill.range.start);

        let pill_ranges: Vec<_> = marks.iter().map(|(range, _)| range.clone()).collect();
        let outline = Outline::parse(&edit.text, &pill_ranges);
        let theme = Theme::get(dark);
        let mut decorations = Decorations::default();
        for span in outline.spans() {
            push_decoration(span.range.clone(), span.kind, theme, &mut decorations);
        }
        for fence in outline.fences() {
            if !fence.body.is_empty()
                && let Some(body) = edit.text.get(fence.body.clone())
            {
                let syntax =
                    Highlighter::builtin().highlight(fence.info.split_whitespace().next(), body);
                decorations.spans.extend(
                    theme
                        .highlight
                        .spans(&syntax, fence.body.start)
                        .into_iter()
                        .map(Span::mono),
                );
            }
        }

        Self {
            pills,
            char_count: edit.text.chars().count(),
            marks,
            dark,
            decorations,
            outline,
        }
    }

    pub fn marks_match(&self, edit: &TextEdit) -> bool {
        edit.pills().eq(self
            .marks
            .iter()
            .map(|(range, mark)| (range.clone(), mark.as_str())))
    }

    /// Whether [`Self::decorations`] was built for the given `dark` mode.
    #[must_use]
    pub const fn matches_theme(&self, dark: bool) -> bool {
        self.dark == dark
    }

    pub const fn decorations(&self) -> &Decorations {
        &self.decorations
    }

    /// Whether `caret` sits inside code: a fenced block, a closed inline code
    /// span, or after an unmatched backtick earlier on its line.
    pub fn in_code(&self, text: &str, caret: usize) -> bool {
        self.outline.in_code(text, caret)
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "one exhaustive decoration rule per span kind keeps highlighting auditable"
)]
fn push_decoration(range: Range<usize>, kind: SpanKind, theme: &Theme, out: &mut Decorations) {
    let (start, end) = (range.start, range.end);
    match kind {
        SpanKind::Syntax => out.spans.push(Span::new(start, end).color(theme.faint)),
        SpanKind::FenceSyntax | SpanKind::ImageSyntax | SpanKind::RefUrl => {
            out.spans
                .push(Span::new(start, end).mono().color(theme.faint));
        }
        SpanKind::Heading(level) => {
            let bump = match level {
                1 => 3.0,
                2 => 1.5,
                3 => 0.5,
                _ => 0.0,
            };
            let mut span = Span::new(start, end).weight(680.0);
            if bump > 0.0 {
                span = span.size(theme.body.size + bump);
            }
            out.spans.push(span);
        }
        SpanKind::QuoteMarker => {
            out.spans.push(
                Span::new(start, end)
                    .bold()
                    .color(theme.accent_text.alpha(0.8)),
            );
        }
        SpanKind::QuoteText => out.spans.push(Span::new(start, end).color(theme.muted)),
        SpanKind::ListMarker => {
            out.spans.push(
                Span::new(start, end)
                    .bold()
                    .color(theme.accent_text.alpha(0.85)),
            );
        }
        SpanKind::TaskMarker { checked } => {
            let color = if checked {
                theme.accent_text
            } else {
                theme.muted
            };
            out.spans.push(Span::new(start, end).mono().color(color));
        }
        SpanKind::TaskDone | SpanKind::Strikethrough => {
            out.spans.push(Span::new(start, end).color(theme.muted));
            out.strikes.push(Strike {
                start,
                end,
                color: Some(theme.muted),
            });
        }
        SpanKind::Emphasis => out.spans.push(Span::new(start, end).italic()),
        SpanKind::Strong => out.spans.push(Span::new(start, end).weight(680.0)),
        SpanKind::InlineCode => {
            out.spans
                .push(Span::new(start, end).mono().bg(theme.chip_fill, 2.0));
        }
        SpanKind::FileLinkPill | SpanKind::ImageChip => {
            out.spans
                .push(Span::new(start, end).bg(flat_pill_bg(theme), 2.0));
        }
        SpanKind::LinkLabel {
            is_file: true,
            bare: false,
        }
        | SpanKind::ImageAlt => {
            out.spans
                .push(Span::new(start, end).weight(500.0).color(theme.text_strong));
        }
        SpanKind::LinkLabel {
            is_file: false,
            bare: false,
        } => {
            out.spans.push(
                Span::new(start, end)
                    .color(theme.accent_text)
                    .underline(theme.accent_text.alpha(0.55)),
            );
        }
        SpanKind::LinkLabel {
            is_file,
            bare: true,
        } => {
            out.spans.push(
                Span::new(start, end)
                    .color(if is_file {
                        theme.text_strong
                    } else {
                        theme.accent_text
                    })
                    .underline(if is_file {
                        theme.text.alpha(0.35)
                    } else {
                        theme.accent_text.alpha(0.55)
                    }),
            );
        }
        SpanKind::RefLabel => {
            out.spans.push(
                Span::new(start, end)
                    .mono()
                    .color(theme.accent_text.alpha(0.75)),
            );
        }
        SpanKind::IndentedCode => {
            out.spans
                .push(Span::new(start, end).mono().color(theme.text_secondary));
        }
        SpanKind::FenceInfo => {
            out.spans.push(
                Span::new(start, end)
                    .mono()
                    .color(theme.accent_text.alpha(0.85)),
            );
        }
        SpanKind::FenceBody => out.spans.push(Span::new(start, end).mono()),
    }
}

/// Resting background of neutral (file and image) markdown pills.
fn flat_pill_bg(theme: &Theme) -> Color {
    crate::ui::EntityInk::neutral(theme).rest
}

/// Handles Markdown keyboard ergonomics on the composer [`TextEdit`]:
/// fence-aware Enter (so Return inside a ```` ```lang ```` block inserts a
/// newline instead of submitting), list/blockquote continuation on Shift+Enter,
/// Tab/Shift+Tab indentation in lists and code fences, selection wrapping with
/// `*`/`~`/`` ` ``, and Markdown delimiter shortcuts (`Cmd/Ctrl+I`,
/// `Shift+Cmd/Ctrl+B`, `Shift+Cmd/Ctrl+X`, `Cmd/Ctrl+E`).
pub fn handle_key(edit: &mut TextEdit, outline: &DraftOutline, ev: &KeyEvent) -> bool {
    if edit.preedit().is_some() {
        return false;
    }
    let primary = ev.mods.cmd || ev.mods.ctrl;
    let selection = edit.anchor..edit.focus;

    if ev.key == Key::Tab && !primary && !ev.mods.alt {
        let direction = if ev.mods.shift {
            IndentDirection::Outdent
        } else {
            IndentDirection::Indent
        };
        return match outline.outline.tab_edit(&edit.text, selection, direction) {
            TabOutcome::Unhandled => false,
            TabOutcome::Consumed => true,
            TabOutcome::Replace(rep) => {
                apply_replacement(edit, &rep);
                true
            }
        };
    }

    if ev.key == Key::Enter && !primary {
        let mode = if ev.mods.shift || ev.mods.alt {
            EnterMode::Newline
        } else {
            EnterMode::Plain
        };
        if let Some(rep) = outline.outline.enter_edit(&edit.text, selection, mode) {
            apply_replacement(edit, &rep);
            return true;
        }
        return false;
    }

    if let Key::Command(ch) = ev.key
        && !ev.mods.alt
    {
        let mut buf = [0u8; 4];
        return handle_shortcut(edit, ch.encode_utf8(&mut buf), ev.mods.shift);
    }

    if let Key::Text(ch) = &ev.key {
        if primary && !ev.mods.alt {
            return handle_shortcut(edit, ch, ev.mods.shift);
        }
        if !primary && !ev.mods.alt && edit.anchor != edit.focus {
            let wrap = match ch.as_str() {
                "`" => Some("`"),
                "*" => Some("*"),
                "~" => Some("~~"),
                _ => None,
            };
            if let Some(delim) = wrap
                && let Some(rep) = wrap_selection(&edit.text, edit.anchor..edit.focus, delim)
            {
                apply_replacement(edit, &rep);
                return true;
            }
        }
    }

    false
}

fn handle_shortcut(edit: &mut TextEdit, ch: &str, shift: bool) -> bool {
    let lower = ch.to_ascii_lowercase();
    let delim = if shift {
        match lower.as_str() {
            "b" => Some("**"),
            "x" => Some("~~"),
            _ => None,
        }
    } else {
        match lower.as_str() {
            "i" => Some("*"),
            "e" | "`" => Some("`"),
            "b" if edit.anchor != edit.focus => Some("**"),
            _ => None,
        }
    };
    let Some(delim) = delim else {
        return false;
    };
    if let Some(rep) = toggle_wrap(&edit.text, edit.anchor..edit.focus, delim) {
        apply_replacement(edit, &rep);
        return true;
    }
    false
}

fn apply_replacement(edit: &mut TextEdit, rep: &TextReplacement) {
    let simple_insert = edit.anchor == edit.focus
        && rep.range.start == rep.range.end
        && rep.range.start == edit.focus
        && rep.selection.start == rep.selection.end
        && rep.selection.start == rep.range.start + rep.text.len();
    if simple_insert {
        edit.insert(&rep.text);
        return;
    }
    edit.undo_group(|edit| {
        edit.set_selection(rep.range.start, rep.range.end);
        edit.insert(&rep.text);
        if rep.selection.start == rep.selection.end {
            edit.set_caret(rep.selection.start);
        } else {
            edit.set_selection(rep.selection.start, rep.selection.end);
        }
    });
}
