//! `CommonMark` to styled terminal lines.

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};

use super::theme;

/// Renders Markdown as unwrapped lines; the caller wraps them to its width.
pub fn render(text: &str, base: Style) -> Vec<Line<'static>> {
    let mut renderer = Renderer {
        lines: Vec::new(),
        current: Vec::new(),
        styles: vec![base],
        prefixes: Vec::new(),
        lists: Vec::new(),
        code: None,
        link: None,
        marker: None,
        pending_blank: false,
    };
    let options =
        Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES | Options::ENABLE_TASKLISTS;
    for event in Parser::new_ext(text, options) {
        renderer.event(event);
    }
    renderer.flush();
    renderer.lines
}

struct Renderer {
    lines: Vec<Line<'static>>,
    current: Vec<Span<'static>>,
    styles: Vec<Style>,
    /// Line prefixes of enclosing quotes and list items.
    prefixes: Vec<Span<'static>>,
    /// Next number of each enclosing list; `None` for bullets.
    lists: Vec<Option<u64>>,
    /// The language of the code block being read.
    code: Option<String>,
    link: Option<String>,
    /// A list item's marker, which replaces its indent on its first line.
    marker: Option<Span<'static>>,
    /// A block ended, so the next one starts after a blank line.
    pending_blank: bool,
}

impl Renderer {
    fn style(&self) -> Style {
        self.styles.last().copied().unwrap_or_default()
    }

    fn push_style(&mut self, patch: Style) {
        self.styles.push(self.style().patch(patch));
    }

    fn start_block(&mut self) {
        self.flush();
        if self.pending_blank && !self.lines.is_empty() {
            self.lines.push(Line::from(self.prefixes.clone()));
        }
        self.pending_blank = false;
    }

    fn end_block(&mut self) {
        self.flush();
        self.pending_blank = true;
    }

    fn flush(&mut self) {
        if !self.current.is_empty() {
            let mut spans = self.line_prefix();
            spans.append(&mut self.current);
            self.lines.push(Line::from(spans));
        }
    }

    /// The enclosing prefixes, with a pending list marker in place of its
    /// item's indent.
    fn line_prefix(&mut self) -> Vec<Span<'static>> {
        let mut spans = self.prefixes.clone();
        if let Some(marker) = self.marker.take()
            && let Some(last) = spans.last_mut()
        {
            *last = marker;
        }
        spans
    }

    fn text(&mut self, text: &str) {
        if self.code.is_some() {
            for (index, line) in text.split('\n').enumerate() {
                if index > 0 {
                    self.flush_code_line();
                }
                if !line.is_empty() {
                    self.current
                        .push(Span::styled(line.to_owned(), theme::code()));
                }
            }
            return;
        }
        let style = self.style();
        self.current.push(Span::styled(text.to_owned(), style));
    }

    fn flush_code_line(&mut self) {
        let mut spans = self.line_prefix();
        spans.push(Span::styled("│ ", theme::dim()));
        spans.append(&mut self.current);
        self.lines.push(Line::from(spans));
    }

    fn event(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(text) => self.text(&text),
            Event::Code(code) => self
                .current
                .push(Span::styled(code.into_string(), theme::code())),
            Event::InlineMath(math) | Event::DisplayMath(math) => {
                self.current
                    .push(Span::styled(math.into_string(), theme::code()));
            }
            Event::Html(html) | Event::InlineHtml(html) => self.text(&html),
            Event::SoftBreak => self.current.push(Span::raw(" ")),
            Event::HardBreak => self.flush(),
            Event::Rule => {
                self.start_block();
                self.current
                    .push(Span::styled("─".repeat(24), theme::dim()));
                self.end_block();
            }
            Event::TaskListMarker(done) => {
                self.current
                    .push(Span::styled(if done { "☑ " } else { "☐ " }, theme::dim()));
            }
            Event::FootnoteReference(name) => {
                self.current
                    .push(Span::styled(format!("[{name}]"), theme::dim()));
            }
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph | Tag::Table(_) => self.start_block(),
            Tag::Heading { level, .. } => {
                self.start_block();
                let marker = match level {
                    HeadingLevel::H1 => "# ",
                    HeadingLevel::H2 => "## ",
                    _ => "### ",
                };
                self.current.push(Span::styled(marker, theme::dim()));
                self.push_style(theme::accent().add_modifier(Modifier::BOLD));
            }
            Tag::BlockQuote(_) => {
                self.start_block();
                self.prefixes.push(Span::styled("│ ", theme::dim()));
                self.push_style(Style::new().add_modifier(Modifier::ITALIC));
            }
            Tag::CodeBlock(kind) => {
                self.start_block();
                let language = match kind {
                    CodeBlockKind::Fenced(language) => language.into_string(),
                    CodeBlockKind::Indented => String::new(),
                };
                if !language.is_empty() {
                    let mut spans = self.prefixes.clone();
                    spans.push(Span::styled(format!("╭ {language}"), theme::dim()));
                    self.lines.push(Line::from(spans));
                }
                self.code = Some(language);
            }
            Tag::List(start) => {
                if self.lists.is_empty() {
                    self.start_block();
                } else {
                    self.flush();
                }
                self.lists.push(start);
            }
            Tag::Item => {
                self.flush();
                let depth = self.lists.len().saturating_sub(1);
                let marker = match self.lists.last_mut() {
                    Some(Some(number)) => {
                        let marker = format!("{number}. ");
                        *number += 1;
                        marker
                    }
                    _ => ["• ", "◦ ", "▪ "][depth % 3].to_owned(),
                };
                let width = u16::try_from(marker.chars().count()).unwrap_or(2);
                self.prefixes
                    .push(Span::raw(" ".repeat(usize::from(width))));
                self.marker = Some(Span::styled(marker, theme::accent()));
            }
            Tag::Emphasis => self.push_style(Style::new().add_modifier(Modifier::ITALIC)),
            Tag::Strong | Tag::TableHead => {
                self.push_style(Style::new().add_modifier(Modifier::BOLD));
            }
            Tag::Strikethrough => {
                self.push_style(Style::new().add_modifier(Modifier::CROSSED_OUT));
            }
            Tag::Link { dest_url, .. } => {
                self.link = Some(dest_url.into_string());
                self.push_style(theme::accent().add_modifier(Modifier::UNDERLINED));
            }
            Tag::Image { dest_url, .. } => {
                self.current
                    .push(Span::styled(format!("[image {dest_url}]"), theme::dim()));
                self.push_style(theme::dim());
            }
            Tag::TableRow => self.flush(),
            Tag::TableCell if !self.current.is_empty() => {
                self.current.push(Span::styled(" │ ", theme::dim()));
            }
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph | TagEnd::Table => self.end_block(),
            TagEnd::Heading(_) => {
                self.styles.pop();
                self.end_block();
            }
            TagEnd::BlockQuote(_) => {
                self.flush();
                self.prefixes.pop();
                self.styles.pop();
                self.pending_blank = true;
            }
            TagEnd::CodeBlock => {
                if !self.current.is_empty() {
                    self.flush_code_line();
                }
                self.code = None;
                self.pending_blank = true;
            }
            TagEnd::List(_) => {
                self.flush();
                self.lists.pop();
                self.pending_blank = self.lists.is_empty();
            }
            TagEnd::Item => {
                self.flush();
                self.prefixes.pop();
                // Paragraphs inside tight items don't separate items.
                self.pending_blank = false;
            }
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough | TagEnd::TableHead => {
                self.styles.pop();
                if matches!(tag, TagEnd::TableHead) {
                    self.flush();
                }
            }
            TagEnd::Link => {
                self.styles.pop();
                if let Some(url) = self.link.take()
                    && !url.starts_with('#')
                    && !self.current.iter().any(|span| span.content == url.as_str())
                {
                    self.current
                        .push(Span::styled(format!(" ({url})"), theme::dim()));
                }
            }
            TagEnd::Image => {
                self.styles.pop();
            }
            _ => {}
        }
    }
}
