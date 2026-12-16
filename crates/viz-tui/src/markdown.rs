//! Markdown-to-styled-block rendering for transcript entries.

use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use ratatui::style::{Modifier, Style};

use crate::{
    text::{self, Block, Span, WrapMode},
    theme::Theme,
};

struct Renderer<'a> {
    theme: &'a Theme,
    width: u16,
    current: Style,
    styles: Vec<Style>,
    link: Option<String>,
    links: Vec<Option<String>>,
    spans: Vec<Span>,
    output: Block,
    code: Option<String>,
    quote: usize,
    lists: Vec<Option<u64>>,
}

impl<'a> Renderer<'a> {
    fn new(width: u16, theme: &'a Theme) -> Self {
        Self {
            theme,
            width,
            current: theme.fg(theme.roles.text),
            styles: Vec::new(),
            link: None,
            links: Vec::new(),
            spans: Vec::new(),
            output: Block::default(),
            code: None,
            quote: 0,
            lists: Vec::new(),
        }
    }

    fn push_style(&mut self, style: Style) {
        self.styles.push(self.current);
        self.current = style;
    }

    fn pop_style(&mut self) {
        if let Some(style) = self.styles.pop() {
            self.current = style;
        }
    }

    fn text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if let Some(last) = self.spans.last_mut()
            && last.style == self.current
            && last.link == self.link
        {
            last.text.push_str(text);
        } else {
            self.spans.push(Span {
                text: text.to_owned(),
                style: self.current,
                link: self.link.clone(),
            });
        }
    }

    fn flush(&mut self, mode: WrapMode) {
        if !self.spans.is_empty() {
            let spans = std::mem::take(&mut self.spans);
            let block = Block::wrap(&spans, self.width, mode);
            self.output.append(block, "\n");
        }
    }

    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "markdown tags without dedicated styling render as plain text"
    )]
    fn start(&mut self, tag: Tag<'_>) {
        let roles = &self.theme.roles;
        match tag {
            Tag::Paragraph if self.quote > 0 => {
                let style = self.theme.fg(roles.muted);
                self.spans.push(Span::new("│ ", style));
            }
            Tag::Heading { level, .. } => {
                let mut style = self
                    .current
                    .fg(roles.accent_text)
                    .add_modifier(Modifier::BOLD);
                if level == pulldown_cmark::HeadingLevel::H1 {
                    style = style.add_modifier(Modifier::UNDERLINED);
                }
                self.push_style(style);
            }
            Tag::BlockQuote(_) => self.quote += 1,
            Tag::CodeBlock(_) => self.code = Some(String::new()),
            Tag::List(start) => self.lists.push(start),
            Tag::Item => {
                let marker = match self.lists.last_mut() {
                    Some(Some(number)) => {
                        let label = format!("{number}. ");
                        *number += 1;
                        label
                    }
                    _ => "• ".to_owned(),
                };
                let style = self.theme.fg(roles.muted);
                self.spans.push(Span::new(marker, style));
            }
            Tag::Emphasis => {
                let style = self.current.add_modifier(Modifier::ITALIC);
                self.push_style(style);
            }
            Tag::Strong => {
                let style = self.current.add_modifier(Modifier::BOLD);
                self.push_style(style);
            }
            Tag::Strikethrough => {
                let style = self.current.add_modifier(Modifier::CROSSED_OUT);
                self.push_style(style);
            }
            Tag::Link { dest_url, .. } => {
                let style = self
                    .current
                    .fg(roles.accent_text)
                    .add_modifier(Modifier::UNDERLINED);
                self.push_style(style);
                self.links.push(self.link.take());
                let uri = text::sanitize_uri(&dest_url);
                self.link = (!uri.is_empty()).then_some(uri);
            }
            Tag::Image { .. } => {
                let style = self.theme.fg(roles.faint);
                self.spans.push(Span::new("[image", style));
            }
            _ => {}
        }
    }

    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "markdown end tags without dedicated styling need no transition"
    )]
    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph | TagEnd::Item => self.flush(WrapMode::Prose),
            TagEnd::Heading(_) => {
                self.flush(WrapMode::Prose);
                self.pop_style();
            }
            TagEnd::BlockQuote(_) => self.quote = self.quote.saturating_sub(1),
            TagEnd::CodeBlock => {
                if let Some(code) = self.code.take() {
                    let style = self
                        .theme
                        .fg(self.theme.roles.syntax.plain)
                        .bg(self.theme.roles.surface);
                    let block =
                        Block::wrap(&[Span::new(code, style)], self.width, WrapMode::Preserve);
                    self.output.append(block, "\n");
                }
            }
            TagEnd::List(_) => {
                self.lists.pop();
            }
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => self.pop_style(),
            TagEnd::Link => {
                self.pop_style();
                self.link = self.links.pop().flatten();
            }
            TagEnd::Image => {
                let style = self.theme.fg(self.theme.roles.faint);
                self.spans.push(Span::new("]", style));
            }
            _ => {}
        }
    }
}

#[must_use]
pub fn render(input: &str, width: u16, theme: &Theme) -> Block {
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let mut renderer = Renderer::new(width, theme);
    for event in Parser::new_ext(input, options) {
        match event {
            Event::Start(tag) => renderer.start(tag),
            Event::End(tag) => renderer.end(tag),
            Event::Text(text) => {
                if let Some(code) = &mut renderer.code {
                    code.push_str(&text);
                } else {
                    renderer.text(&text);
                }
            }
            Event::Code(code) => {
                let style = renderer
                    .current
                    .bg(renderer.theme.roles.surface)
                    .fg(renderer.theme.roles.info);
                renderer.spans.push(Span {
                    text: code.to_string(),
                    style,
                    link: renderer.link.clone(),
                });
            }
            Event::InlineMath(text)
            | Event::DisplayMath(text)
            | Event::Html(text)
            | Event::InlineHtml(text) => {
                renderer.text(&text);
            }
            Event::FootnoteReference(label) => renderer.text(&format!("[{label}]")),
            Event::SoftBreak => renderer.text(" "),
            Event::HardBreak => renderer.text("\n"),
            Event::Rule => {
                let rule = "─".repeat(usize::from(renderer.width.max(1)));
                let style = Style::default().fg(renderer.theme.roles.faint);
                let block = Block::wrap(
                    &[Span::new(rule, style)],
                    renderer.width,
                    WrapMode::Preserve,
                );
                renderer.output.append(block, "\n");
            }
            Event::TaskListMarker(checked) => {
                let style = renderer.theme.fg(renderer.theme.roles.muted);
                renderer
                    .spans
                    .push(Span::new(if checked { "[x] " } else { "[ ] " }, style));
            }
        }
    }
    renderer.flush(WrapMode::Prose);
    if renderer.output.lines.is_empty() {
        Block::blank()
    } else {
        renderer.output
    }
}
