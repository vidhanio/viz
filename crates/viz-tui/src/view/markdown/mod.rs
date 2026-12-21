//! From-scratch GFM Markdown renderer built on `pulldown-cmark` events.
//!
//! Headings, paragraphs, inline emphasis/code/links, blockquotes, rules,
//! nested lists/tasks, syntax-highlighted fenced code, and Unicode-width-aware
//! tables all project into `Roles`-styled Ratatui lines.

mod code;
mod table;
#[cfg(test)]
mod tests;

use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag};
use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};

use crate::view::text::{Ink, clip_spans, push_text, width_of, wrap_lines};

#[derive(Debug, Clone)]
enum Node {
    Element {
        tag: Tag<'static>,
        children: Vec<Self>,
    },
    Text(String),
    Code(String),
    SoftBreak,
    HardBreak,
    Rule,
    TaskListMarker(bool),
    FootnoteReference(String),
}

#[derive(Debug, Clone)]
struct ListItem {
    task: Option<bool>,
    blocks: Vec<Block>,
}

type TableRow = Vec<Vec<Span<'static>>>;

#[derive(Debug, Clone)]
enum Block {
    Heading {
        spans: Vec<Span<'static>>,
    },
    Paragraph(Vec<Span<'static>>),
    Code {
        lang: String,
        code: String,
    },
    Rule,
    Quote(Vec<Self>),
    List {
        start: Option<u64>,
        items: Vec<ListItem>,
    },
    Table {
        alignments: Vec<Alignment>,
        header: Vec<Vec<Span<'static>>>,
        rows: Vec<Vec<Vec<Span<'static>>>>,
    },
}

fn options() -> Options {
    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TASKLISTS);
    options.insert(Options::ENABLE_GFM);
    options
}

fn push_node(stack: &mut [(Tag<'static>, Vec<Node>)], roots: &mut Vec<Node>, node: Node) {
    if let Some((_, children)) = stack.last_mut() {
        children.push(node);
    } else {
        roots.push(node);
    }
}

fn parse_tree(source: &str) -> Vec<Node> {
    let mut stack: Vec<(Tag<'static>, Vec<Node>)> = Vec::new();
    let mut roots: Vec<Node> = Vec::new();
    for event in Parser::new_ext(source, options()) {
        match event {
            Event::Start(tag) => stack.push((tag.into_static(), Vec::new())),
            Event::End(_) => {
                if let Some((tag, children)) = stack.pop() {
                    let node = Node::Element { tag, children };
                    push_node(&mut stack, &mut roots, node);
                }
            }
            Event::Text(text)
            | Event::InlineMath(text)
            | Event::DisplayMath(text)
            | Event::Html(text)
            | Event::InlineHtml(text) => {
                push_node(&mut stack, &mut roots, Node::Text(text.into_string()));
            }
            Event::Code(text) => {
                push_node(&mut stack, &mut roots, Node::Code(text.into_string()));
            }
            Event::FootnoteReference(label) => {
                push_node(
                    &mut stack,
                    &mut roots,
                    Node::FootnoteReference(label.into_string()),
                );
            }
            Event::SoftBreak => push_node(&mut stack, &mut roots, Node::SoftBreak),
            Event::HardBreak => push_node(&mut stack, &mut roots, Node::HardBreak),
            Event::Rule => push_node(&mut stack, &mut roots, Node::Rule),
            Event::TaskListMarker(checked) => {
                push_node(&mut stack, &mut roots, Node::TaskListMarker(checked));
            }
        }
    }
    while let Some((tag, children)) = stack.pop() {
        push_node(&mut stack, &mut roots, Node::Element { tag, children });
    }
    roots
}

fn collect_plain_text(nodes: &[Node]) -> String {
    let mut out = String::new();
    for node in nodes {
        match node {
            Node::Element { children, .. } => out.push_str(&collect_plain_text(children)),
            Node::Text(text) | Node::Code(text) | Node::FootnoteReference(text) => {
                out.push_str(text);
            }
            Node::SoftBreak | Node::HardBreak => out.push('\n'),
            Node::Rule | Node::TaskListMarker(_) => {}
        }
    }
    out
}

fn find_task_marker(nodes: &[Node]) -> Option<bool> {
    for node in nodes {
        match node {
            Node::TaskListMarker(checked) => return Some(*checked),
            Node::Element { children, .. } => {
                if let Some(checked) = find_task_marker(children) {
                    return Some(checked);
                }
            }
            Node::Text(_)
            | Node::Code(_)
            | Node::SoftBreak
            | Node::HardBreak
            | Node::Rule
            | Node::FootnoteReference(_) => {}
        }
    }
    None
}

fn heading_style(level: HeadingLevel, ink: &Ink) -> Style {
    match level {
        HeadingLevel::H1 => Style::new()
            .fg(ink.accent_text)
            .add_modifier(Modifier::BOLD),
        HeadingLevel::H2 => Style::new()
            .fg(ink.text_strong)
            .add_modifier(Modifier::BOLD),
        HeadingLevel::H3 => Style::new()
            .fg(ink.text_secondary)
            .add_modifier(Modifier::BOLD),
        HeadingLevel::H4 => Style::new()
            .fg(ink.text_secondary)
            .add_modifier(Modifier::BOLD | Modifier::ITALIC),
        HeadingLevel::H5 => Style::new().fg(ink.muted).add_modifier(Modifier::BOLD),
        HeadingLevel::H6 => Style::new().fg(ink.faint).add_modifier(Modifier::BOLD),
    }
}

struct Converter<'a> {
    ink: &'a Ink,
}

impl Converter<'_> {
    #[expect(
        clippy::too_many_lines,
        reason = "one block converter keeps every pulldown block tag in one exhaustive match"
    )]
    fn blocks(&self, nodes: &[Node], base: Style) -> Vec<Block> {
        let mut blocks = Vec::new();
        for node in nodes {
            match node {
                Node::Element { tag, children } => match tag {
                    Tag::Heading { level, .. } => {
                        let style = heading_style(*level, self.ink);
                        blocks.push(Block::Heading {
                            spans: self.inlines(children, style),
                        });
                    }
                    Tag::CodeBlock(kind) => {
                        let lang = match kind {
                            CodeBlockKind::Fenced(info) => info
                                .split_whitespace()
                                .next()
                                .unwrap_or_default()
                                .to_owned(),
                            CodeBlockKind::Indented => String::new(),
                        };
                        let raw = collect_plain_text(children);
                        let code = raw.strip_suffix('\n').unwrap_or(&raw).to_owned();
                        blocks.push(Block::Code { lang, code });
                    }
                    Tag::BlockQuote(_) => {
                        let quote_base = Style::new()
                            .fg(self.ink.text_secondary)
                            .add_modifier(Modifier::ITALIC);
                        blocks.push(Block::Quote(self.blocks(children, quote_base)));
                    }
                    Tag::List(start) => {
                        blocks.push(Block::List {
                            start: *start,
                            items: self.list_items(children, base),
                        });
                    }
                    Tag::Table(alignments) => {
                        let (header, rows) = self.table_parts(children, base);
                        blocks.push(Block::Table {
                            alignments: alignments.clone(),
                            header,
                            rows,
                        });
                    }
                    Tag::HtmlBlock | Tag::MetadataBlock(_) => {
                        let text = collect_plain_text(children);
                        if !text.trim().is_empty() {
                            blocks.push(Block::Paragraph(vec![Span::styled(text, base)]));
                        }
                    }
                    Tag::FootnoteDefinition(label) => {
                        let mut spans = vec![Span::styled(
                            format!("[^{label}] "),
                            Style::new().fg(self.ink.accent_text),
                        )];
                        spans.extend(self.inlines(children, base));
                        blocks.push(Block::Paragraph(spans));
                    }
                    Tag::Item => {
                        blocks.extend(self.blocks(children, base));
                    }
                    Tag::Paragraph
                    | Tag::Emphasis
                    | Tag::Strong
                    | Tag::Strikethrough
                    | Tag::Superscript
                    | Tag::Subscript
                    | Tag::Link { .. }
                    | Tag::Image { .. }
                    | Tag::TableHead
                    | Tag::TableRow
                    | Tag::TableCell
                    | Tag::DefinitionList
                    | Tag::DefinitionListTitle
                    | Tag::DefinitionListDefinition => {
                        blocks.push(Block::Paragraph(self.inlines(children, base)));
                    }
                },
                Node::Text(text) => {
                    if !text.trim().is_empty() {
                        blocks.push(Block::Paragraph(
                            self.inlines(std::slice::from_ref(node), base),
                        ));
                    }
                }
                Node::Code(_) => {
                    blocks.push(Block::Paragraph(
                        self.inlines(std::slice::from_ref(node), base),
                    ));
                }
                Node::Rule => blocks.push(Block::Rule),
                Node::SoftBreak | Node::HardBreak | Node::TaskListMarker(_) => {}
                Node::FootnoteReference(label) => {
                    blocks.push(Block::Paragraph(vec![Span::styled(
                        format!("[{label}]"),
                        base,
                    )]));
                }
            }
        }
        blocks
    }

    fn list_items(&self, nodes: &[Node], base: Style) -> Vec<ListItem> {
        let mut items = Vec::new();
        for child in nodes {
            let Node::Element {
                tag: Tag::Item,
                children,
            } = child
            else {
                continue;
            };
            items.push(ListItem {
                task: find_task_marker(children),
                blocks: self.blocks(children, base),
            });
        }
        items
    }

    fn table_parts(&self, nodes: &[Node], base: Style) -> (TableRow, Vec<TableRow>) {
        let mut header = Vec::new();
        let mut rows = Vec::new();
        for child in nodes {
            let Node::Element { tag, children } = child else {
                continue;
            };
            if matches!(tag, Tag::TableHead) {
                header = self.table_cells(children, base);
            } else if matches!(tag, Tag::TableRow) {
                rows.push(self.table_cells(children, base));
            }
        }
        (header, rows)
    }

    fn table_cells(&self, nodes: &[Node], base: Style) -> TableRow {
        let mut cells = Vec::new();
        for node in nodes {
            match node {
                Node::Element {
                    tag: Tag::TableCell,
                    children,
                } => cells.push(self.inlines(children, base)),
                Node::Element { children, .. } => cells.extend(self.table_cells(children, base)),
                Node::Text(_)
                | Node::Code(_)
                | Node::SoftBreak
                | Node::HardBreak
                | Node::Rule
                | Node::TaskListMarker(_)
                | Node::FootnoteReference(_) => {}
            }
        }
        cells
    }

    fn inlines(&self, nodes: &[Node], base: Style) -> Vec<Span<'static>> {
        let mut out = Vec::new();
        self.walk_inlines(nodes, base, &mut out);
        out
    }

    fn walk_inlines(&self, nodes: &[Node], style: Style, out: &mut Vec<Span<'static>>) {
        for node in nodes {
            match node {
                Node::Text(text) => push_text(out, text, style),
                Node::Code(code) => {
                    let code_style = style.fg(self.ink.info).bg(self.ink.surface);
                    push_text(out, code, code_style);
                }
                Node::SoftBreak => push_text(out, " ", style),
                Node::HardBreak => push_text(out, "\n", style),
                Node::TaskListMarker(_) | Node::Rule => {}
                Node::FootnoteReference(label) => {
                    push_text(out, &format!("[{label}]"), style.fg(self.ink.info));
                }
                Node::Element { tag, children } => match tag {
                    Tag::Emphasis => {
                        self.walk_inlines(children, style.add_modifier(Modifier::ITALIC), out);
                    }
                    Tag::Strong => {
                        self.walk_inlines(children, style.add_modifier(Modifier::BOLD), out);
                    }
                    Tag::Strikethrough => {
                        self.walk_inlines(children, style.add_modifier(Modifier::CROSSED_OUT), out);
                    }
                    Tag::Link { dest_url, .. } => {
                        self.walk_link(children, style, dest_url.as_ref(), out);
                    }
                    Tag::Image { dest_url, .. } => {
                        let alt = collect_plain_text(children);
                        let label = if alt.trim().is_empty() {
                            format!("[image: {}]", dest_url.as_ref())
                        } else {
                            format!("[image: {}]", alt.trim())
                        };
                        push_text(out, &label, style.fg(self.ink.info));
                    }
                    Tag::Superscript
                    | Tag::Subscript
                    | Tag::FootnoteDefinition(_)
                    | Tag::Paragraph
                    | Tag::Heading { .. }
                    | Tag::BlockQuote(_)
                    | Tag::CodeBlock(_)
                    | Tag::HtmlBlock
                    | Tag::List(_)
                    | Tag::Item
                    | Tag::Table(_)
                    | Tag::TableHead
                    | Tag::TableRow
                    | Tag::TableCell
                    | Tag::MetadataBlock(_)
                    | Tag::DefinitionList
                    | Tag::DefinitionListTitle
                    | Tag::DefinitionListDefinition => {
                        self.walk_inlines(children, style, out);
                    }
                },
            }
        }
    }

    fn walk_link(
        &self,
        children: &[Node],
        style: Style,
        destination: &str,
        out: &mut Vec<Span<'static>>,
    ) {
        let link_style = style
            .fg(self.ink.accent_text)
            .add_modifier(Modifier::UNDERLINED);
        let start = out.len();
        self.walk_inlines(children, link_style, out);
        if out.len() == start {
            if !destination.is_empty() {
                push_text(out, destination, link_style);
            }
            return;
        }
        let label = out[start..]
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>();
        if !destination.is_empty() && destination != label.trim() {
            push_text(
                out,
                &format!(" ({destination})"),
                Style::new().fg(self.ink.faint),
            );
        }
    }
}

struct Renderer<'a> {
    ink: &'a Ink,
}

impl Renderer<'_> {
    fn render(&self, source: &str, width: usize) -> Vec<Line<'static>> {
        if width == 0 || source.trim().is_empty() {
            return Vec::new();
        }
        let converter = Converter { ink: self.ink };
        let nodes = parse_tree(source);
        let base = Style::new().fg(self.ink.text_strong);
        let blocks = converter.blocks(&nodes, base);
        let mut lines = self.render_blocks(&blocks, width, 0);
        while lines
            .last()
            .is_some_and(|line| line.spans.iter().all(|span| span.content.trim().is_empty()))
        {
            let _ = lines.pop();
        }
        lines
    }

    fn render_blocks(&self, blocks: &[Block], width: usize, depth: usize) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        for block in blocks {
            let rendered = self.render_block(block, width, depth);
            if rendered.is_empty() {
                continue;
            }
            if !lines.is_empty() {
                lines.push(Line::default());
            }
            lines.extend(rendered);
        }
        lines
    }

    fn render_block(&self, block: &Block, width: usize, depth: usize) -> Vec<Line<'static>> {
        match block {
            Block::Heading { spans } | Block::Paragraph(spans) => wrap_lines(spans, width),
            Block::Code { lang, code } => code::render(lang, code, width, self.ink),
            Block::Rule => {
                if width == 0 {
                    Vec::new()
                } else {
                    vec![Line::from(Span::styled(
                        "─".repeat(width),
                        Style::new().fg(self.ink.hairline),
                    ))]
                }
            }
            Block::Quote(blocks) => {
                let inner = self.render_blocks(blocks, width.saturating_sub(2), depth);
                let prefix = Style::new().fg(self.ink.hairline);
                inner
                    .into_iter()
                    .map(|line| {
                        let mut spans = vec![Span::styled("│ ", prefix)];
                        spans.extend(line.spans);
                        Line::from(clip_spans(&spans, width)).style(line.style)
                    })
                    .collect()
            }
            Block::List { start, items } => self.render_list(*start, items, width, depth),
            Block::Table {
                alignments,
                header,
                rows,
            } => table::render(alignments, header, rows, width, self.ink),
        }
    }

    fn list_marker(
        &self,
        start: Option<u64>,
        index: usize,
        task: Option<bool>,
        depth: usize,
    ) -> Vec<Span<'static>> {
        if let Some(checked) = task {
            return if checked {
                vec![Span::styled(
                    "☑ ",
                    Style::new()
                        .fg(self.ink.success)
                        .add_modifier(Modifier::BOLD),
                )]
            } else {
                vec![Span::styled("☐ ", Style::new().fg(self.ink.muted))]
            };
        }
        if let Some(first) = start {
            let number = first.saturating_add(u64::try_from(index).unwrap_or(u64::MAX));
            return vec![Span::styled(
                format!("{number}. "),
                Style::new().fg(self.ink.accent_text),
            )];
        }
        let glyph = match depth % 4 {
            0 => "•",
            1 => "◦",
            2 => "▪",
            _ => "·",
        };
        vec![Span::styled(
            format!("{glyph} "),
            Style::new().fg(self.ink.accent_text),
        )]
    }

    fn render_list(
        &self,
        start: Option<u64>,
        items: &[ListItem],
        width: usize,
        depth: usize,
    ) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        for (index, item) in items.iter().enumerate() {
            let marker = self.list_marker(start, index, item.task, depth);
            let prefix_width = width_of(&marker).max(1);
            let content_width = width.saturating_sub(prefix_width);
            let mut item_lines = Vec::new();
            for block in &item.blocks {
                let rendered = self.render_block(block, content_width, depth + 1);
                item_lines.extend(rendered);
            }
            if item_lines.is_empty() {
                item_lines.push(Line::default());
            }
            for (line_index, line) in item_lines.into_iter().enumerate() {
                let mut spans = Vec::new();
                if line_index == 0 {
                    spans.extend(marker.clone());
                } else {
                    push_text(&mut spans, &" ".repeat(prefix_width), Style::default());
                }
                spans.extend(line.spans);
                lines.push(Line::from(clip_spans(&spans, width)).style(line.style));
            }
        }
        lines
    }
}

/// Renders `source` as GFM Markdown into width-bounded styled lines.
pub(super) fn render(source: &str, width: usize, ink: &Ink) -> Vec<Line<'static>> {
    let renderer = Renderer { ink };
    renderer.render(source, width)
}
