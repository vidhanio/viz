use ratatui::{
    layout::Size,
    style::{Color, Modifier, Style},
};
use viz_app::{
    presentation::{DiffKind, SubagentView, ToolView, tool_output_preview},
    timeline::{TurnGroup, turn_groups},
};
use viz_client::{
    OverlayEntry, ThreadView,
    protocol::{
        AttachmentRef, DeltaKind, Entry, EntryData, EntryId, PlanEntry, PlanStatus, ThreadRef,
        ToolCall, ToolStatus, TurnOutcome,
    },
};

use crate::{
    images::{self, ImageNeed, ImageOrigin, Images, tool_image_source},
    markdown,
    text::{Block, Line, Span, WrapMode},
    theme::Theme,
};
const MAX_DIFF_LINES: usize = 60;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Marker {
    pub ch: char,
    pub style: Style,
}
#[derive(Debug, Clone)]
pub struct Row {
    pub line: Line,
    pub marker: Option<Marker>,
    pub entry: Option<EntryId>,
}
#[derive(Debug, Clone)]
pub struct ImageBlock {
    pub row: usize,
    pub source: String,
    pub size: Size,
}
#[derive(Debug, Clone, Default)]
pub struct TranscriptLayout {
    pub rows: Vec<Row>,
    pub images: Vec<ImageBlock>,
    pub needs: Vec<ImageNeed>,
    pub source: String,
}
impl TranscriptLayout {
    #[must_use]
    pub fn build(view: &ThreadView, width: u16, theme: &Theme, images: &Images) -> Self {
        let mut builder = Builder {
            view,
            theme,
            width: width.max(1),
            rows: Vec::new(),
            images: Vec::new(),
            needs: Vec::new(),
            source: String::new(),
            images_model: images,
        };
        for group in turn_groups(view) {
            builder.turn_header(&group);
            for entry in &group.entries {
                builder.entry(entry);
            }
        }
        for (entry_id, streamed) in view.streamed_entries() {
            builder.streaming(entry_id, streamed);
        }
        Self {
            rows: builder.rows,
            images: builder.images,
            needs: builder.needs,
            source: builder.source,
        }
    }

    #[must_use]
    pub fn entry_at(&self, index: usize) -> Option<&EntryId> {
        self.rows.get(index).and_then(|row| row.entry.as_ref())
    }

    #[must_use]
    pub fn entries(&self) -> Vec<EntryId> {
        let mut entries = Vec::new();
        for row in &self.rows {
            if let Some(entry) = &row.entry
                && entries.last() != Some(entry)
            {
                entries.push(entry.clone());
            }
        }
        entries
    }

    #[must_use]
    pub fn first_row_of(&self, entry: &EntryId) -> Option<usize> {
        self.rows
            .iter()
            .position(|row| row.entry.as_ref() == Some(entry))
    }
}
struct Builder<'a> {
    view: &'a ThreadView,
    theme: &'a Theme,
    width: u16,
    rows: Vec<Row>,
    images: Vec<ImageBlock>,
    needs: Vec<ImageNeed>,
    source: String,
    images_model: &'a Images,
}
impl Builder<'_> {
    fn fg(&self, color: Color) -> Style {
        self.theme.fg(color)
    }

    fn bold(&self, color: Color) -> Style {
        self.theme.bold(color)
    }

    fn italic(&self, color: Color) -> Style {
        self.theme.italic(color)
    }

    fn marker(&self, ch: char, color: Color) -> Marker {
        Marker {
            ch,
            style: self.fg(color),
        }
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "call sites build entries and blocks inline"
    )]
    fn block(&mut self, mut block: Block, marker: Option<Marker>, entry: Option<EntryId>) {
        if block.lines.is_empty() {
            return;
        }
        if !self.rows.is_empty() {
            self.source.push('\n');
        }
        let base = self.source.len();
        self.source.push_str(&block.source);
        for (index, mut line) in block.lines.drain(..).enumerate() {
            line.source.start += base;
            line.source.end += base;
            self.rows.push(Row {
                line,
                marker: if index == 0 { marker } else { None },
                entry: entry.clone(),
            });
        }
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "call sites build span vectors inline"
    )]
    fn wrapped(
        &mut self,
        spans: Vec<Span>,
        mode: WrapMode,
        marker: Option<Marker>,
        entry: Option<EntryId>,
    ) {
        let block = Block::wrap(&spans, self.width, mode);
        self.block(block, marker, entry);
    }

    fn note(&mut self, text: String, entry: Option<EntryId>) {
        let style = self.fg(self.theme.roles.faint);
        self.wrapped(
            vec![Span::new(text, style)],
            WrapMode::Preserve,
            None,
            entry,
        );
    }

    fn entry(&mut self, entry: &Entry) {
        let id = Some(entry.id.clone());
        let roles = &self.theme.roles;
        match &entry.data {
            EntryData::Prompt {
                text, attachments, ..
            } => self.prompt(text, attachments, id),
            EntryData::Text { .. } => {
                let content = self.view.composed_text(entry);
                let block = markdown::render(&content, self.width, self.theme);
                self.block(block, Some(self.marker('•', roles.text_strong)), id);
            }
            EntryData::Thought { .. } => {
                let content = self.view.composed_text(entry);
                let style = self.italic(roles.muted);
                self.wrapped(
                    vec![Span::new(content, style)],
                    WrapMode::Preserve,
                    Some(self.marker('│', roles.muted)),
                    id,
                );
            }
            EntryData::Tool(call) => self.tool(call, id),
            EntryData::Error { message } => {
                let style = self.fg(roles.danger);
                let spans = vec![
                    Span::new("error ", style.add_modifier(Modifier::BOLD)),
                    Span::new(message.clone(), style),
                ];
                self.wrapped(
                    spans,
                    WrapMode::Preserve,
                    Some(self.marker('✗', roles.danger)),
                    id,
                );
            }
            EntryData::Compaction { summary } => {
                self.note(format!("compaction {summary}"), id);
            }
            EntryData::TaskResult {
                child,
                title,
                status,
                summary,
            } => {
                self.task_result(child, title, *status, summary, id);
            }
            EntryData::Plan { entries } => self.plan(entries, id.as_ref()),
        }
    }

    /// A plan checklist: one row per step, marked by its progress.
    fn plan(&mut self, entries: &[PlanEntry], entry: Option<&EntryId>) {
        let roles = &self.theme.roles;
        let (faint, text, accent, success) = (roles.faint, roles.text, roles.accent, roles.success);
        self.note("plan".to_owned(), entry.cloned());
        for step in entries {
            let (ch, color) = match step.status {
                PlanStatus::Pending => ('○', faint),
                PlanStatus::InProgress => ('◐', accent),
                PlanStatus::Completed => ('●', success),
            };
            let style = if step.status == PlanStatus::Completed {
                self.fg(faint)
            } else {
                self.fg(text)
            };
            self.wrapped(
                vec![Span::new(step.content.clone(), style)],
                WrapMode::Preserve,
                Some(self.marker(ch, color)),
                entry.cloned(),
            );
        }
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "prompt attachments flow into inline image/text rows"
    )]
    fn prompt(&mut self, text: &str, attachments: &[AttachmentRef], entry: Option<EntryId>) {
        let marker = Marker {
            ch: '▸',
            style: self.fg(self.theme.roles.accent),
        };
        if !text.is_empty() {
            self.wrapped(
                vec![Span::new(text, self.fg(self.theme.roles.text))],
                WrapMode::Preserve,
                Some(marker),
                entry.clone(),
            );
        }
        for attachment in attachments {
            if attachment.mime.starts_with("image/") {
                self.image_block(
                    attachment.digest.clone(),
                    format!("{} ({})", attachment.name, attachment.mime),
                    ImageOrigin::Attachment {
                        digest: attachment.digest.clone(),
                    },
                    entry.clone(),
                );
            } else {
                let note = format!(
                    "[attachment] {} ({}, {} bytes)",
                    attachment.name, attachment.mime, attachment.size
                );
                let style = self.fg(self.theme.roles.info);
                self.wrapped(
                    vec![Span::new(note, style)],
                    WrapMode::Preserve,
                    Some(marker),
                    entry.clone(),
                );
            }
        }
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "call sites derive image source and alt text inline"
    )]
    fn image_block(
        &mut self,
        source: String,
        alt: String,
        origin: ImageOrigin,
        entry: Option<EntryId>,
    ) {
        let info = self.theme.roles.info;
        if self.images_model.is_failed(&source) {
            let danger = self.fg(self.theme.roles.danger);
            self.wrapped(
                vec![Span::new(format!("[image] {alt} - failed"), danger)],
                WrapMode::Prose,
                None,
                entry,
            );
            return;
        }
        let Some(size) = self.images_model.plan(&source, self.width) else {
            let row = self.rows.len();
            self.wrapped(
                vec![Span::new(format!("[image] {alt} - loading"), self.fg(info))],
                WrapMode::Preserve,
                None,
                entry,
            );
            self.needs.push(ImageNeed {
                source,
                row,
                rows: u16::try_from(self.rows.len() - row).unwrap_or(u16::MAX),
                origin,
            });
            return;
        };
        let ready = self.images_model.ready(&source, size);
        let start = self.rows.len();
        let alt = Block::wrap(
            &[Span::new(format!("[image: {alt}]"), self.fg(info))],
            self.width,
            WrapMode::Prose,
        );
        let total = usize::from(size.height.max(1)).max(alt.lines.len());
        self.block(alt, None, entry.clone());
        while self.rows.len() - start < total {
            let pos = self.source.len();
            self.rows.push(Row {
                line: Line {
                    spans: Vec::new(),
                    source: pos..pos,
                },
                marker: None,
                entry: entry.clone(),
            });
        }
        self.images.push(ImageBlock {
            row: start,
            source: source.clone(),
            size,
        });
        if !ready {
            self.needs.push(ImageNeed {
                source,
                row: start,
                rows: u16::try_from(total).unwrap_or(u16::MAX),
                origin,
            });
        }
    }

    fn turn_header(&mut self, group: &TurnGroup<'_>) {
        if group.turn_id.is_none() {
            return;
        }
        let fixed = match (group.origin_label(), group.status_label()) {
            (Some(origin), Some(status)) => format!(" {origin} · {status} "),
            _ => " turn ".to_owned(),
        };
        let used = unicode_width::UnicodeWidthStr::width(fixed.as_str());
        let fill = usize::from(self.width).saturating_sub(used + 2);
        let rule = format!("──{fixed}{}", "─".repeat(fill));
        self.wrapped(
            vec![Span::new(rule, self.bold(self.theme.roles.faint))],
            WrapMode::Preserve,
            None,
            None,
        );
    }

    fn tool(&mut self, call: &ToolCall, entry: Option<EntryId>) {
        let marker = Marker {
            ch: '▸',
            style: self.fg(self.theme.roles.muted),
        };
        let block = tool_block(call, self.theme, self.width, MAX_DIFF_LINES);
        let id = entry.clone();
        self.block(block, Some(marker), entry);
        self.tool_output(call, id);
    }

    fn tool_output(&mut self, call: &ToolCall, entry: Option<EntryId>) {
        let Some(entry_id) = entry.as_ref() else {
            return;
        };
        let preview = tool_output_preview(self.view, entry_id, call);
        for (index, line) in preview.lines.iter().enumerate() {
            if images::parse_data_uri(line).is_some() {
                self.image_block(
                    tool_image_source(entry_id, index),
                    "tool output".to_owned(),
                    ImageOrigin::ToolLine {
                        entry: entry_id.clone(),
                        line: index,
                    },
                    entry.clone(),
                );
            } else {
                let style = self.fg(self.theme.roles.text_secondary);
                self.wrapped(
                    vec![Span::new(line.clone(), style)],
                    WrapMode::Preserve,
                    None,
                    entry.clone(),
                );
            }
        }
        if preview.omitted > 0 {
            self.note(
                format!("… {} more output lines", preview.omitted),
                entry.clone(),
            );
        }
        if preview.truncated {
            self.note("(output truncated on ingest)".to_owned(), entry);
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "subagent rows combine shared presentation projection with transcript layout"
    )]
    fn task_result(
        &mut self,
        child: &ThreadRef,
        title: &str,
        status: TurnOutcome,
        summary: &str,
        entry: Option<EntryId>,
    ) {
        let view = SubagentView::new(child, title, status, summary);
        let roles = &self.theme.roles;
        let faint = self.fg(roles.faint);
        let outcome_color = match view.outcome() {
            TurnOutcome::Completed => roles.success,
            TurnOutcome::Failed => roles.danger,
            TurnOutcome::Cancelled => roles.warning,
            TurnOutcome::Interrupted => roles.muted,
        };
        let spans = vec![
            Span::new(view.actor(), self.bold(roles.delegated)),
            Span::new(" ", faint),
            Span::new(view.title(), self.fg(roles.text_strong)),
            Span::new(" · ", faint),
            Span::new(view.outcome_label(), self.fg(outcome_color)),
            Span::new(" · ", faint),
            Span::new(view.identity(), self.fg(roles.info)),
        ];
        self.wrapped(
            spans,
            WrapMode::Prose,
            Some(self.marker('◆', roles.delegated)),
            entry.clone(),
        );
        if let Some(summary) = view.summary() {
            let style = self.fg(roles.text_secondary);
            self.wrapped(
                vec![Span::new(summary.to_owned(), style)],
                WrapMode::Prose,
                None,
                entry,
            );
        }
    }

    fn streaming(&mut self, entry_id: &EntryId, streamed: &OverlayEntry) {
        let entry = Some(entry_id.clone());
        let roles = &self.theme.roles;
        let text = streamed.text(DeltaKind::Text);
        if !text.is_empty() {
            let block = markdown::render(text, self.width, self.theme);
            self.block(
                block,
                Some(self.marker('•', roles.text_strong)),
                entry.clone(),
            );
        }
        let thought = streamed.text(DeltaKind::Thought);
        if !thought.is_empty() {
            let style = self.italic(roles.muted);
            self.wrapped(
                vec![Span::new(thought, style)],
                WrapMode::Preserve,
                Some(self.marker('│', roles.muted)),
                entry,
            );
        }
    }
}
#[expect(
    clippy::too_many_lines,
    reason = "tool header, command, path, and bounded diff stay in one renderer"
)]
pub fn tool_block(call: &ToolCall, theme: &Theme, width: u16, max_diff: usize) -> Block {
    let view = ToolView::new(call);
    let faint = theme.fg(theme.roles.faint);
    let mut output = Block::default();
    let mut add =
        |spans: Vec<Span>, mode: WrapMode| output.append(Block::wrap(&spans, width, mode), "\n");
    let status = match call.status {
        ToolStatus::Running => theme.fg(theme.roles.warning),
        ToolStatus::Completed => theme.fg(theme.roles.success),
        ToolStatus::Failed => theme.fg(theme.roles.danger),
    };
    let mut header = vec![
        Span::new(view.kind_label(), theme.bold(theme.roles.warning)),
        Span::new(" · ", faint),
        Span::new(view.status_label(), status),
    ];
    if let Some(title) = view.title() {
        header.push(Span::new(" · ", faint));
        header.push(Span::new(title, theme.fg(theme.roles.text_strong)));
    }
    add(header, WrapMode::Prose);
    for (index, line) in view.command_lines().enumerate() {
        add(
            vec![
                Span::new(if index == 0 { "$ " } else { "  " }, faint),
                Span::new(line.to_owned(), theme.fg(theme.roles.syntax.plain)),
            ],
            WrapMode::Preserve,
        );
    }
    let property = theme.fg(theme.roles.syntax.property);
    if let Some(path) = view.path() {
        add(
            vec![
                Span::new("path ", faint),
                Span::new(path.to_owned(), property),
            ],
            WrapMode::Preserve,
        );
    }
    let diff = view.diff(max_diff);
    if let Some(path) = diff.path {
        add(
            vec![Span::new("diff ", faint), Span::new(path, property)],
            WrapMode::Preserve,
        );
    }
    for line in diff.lines {
        let (prefix, style) = match line.kind {
            DiffKind::Delete => ("- ", theme.fg(theme.roles.danger).bg(theme.roles.removed)),
            DiffKind::Insert => ("+ ", theme.fg(theme.roles.success).bg(theme.roles.added)),
            DiffKind::Equal => ("  ", theme.fg(theme.roles.muted)),
        };
        add(
            vec![Span::new(prefix, style), Span::new(line.text, style)],
            WrapMode::Preserve,
        );
    }
    if diff.omitted > 0 {
        add(
            vec![Span::new(
                format!("… {} more diff lines", diff.omitted),
                faint,
            )],
            WrapMode::Preserve,
        );
    }
    output
}
