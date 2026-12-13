use ratatui::text::Line;
use viz_client::protocol::SubagentInfo;
use viz_transcript::Transcript as Fold;

use super::{
    render,
    terminal::{RenderedRow, encode_rows},
    wrap,
};

pub fn visible(core: &viz_client::core::Core) -> &Fold {
    static EMPTY: std::sync::LazyLock<Fold> = std::sync::LazyLock::new(Fold::default);
    if core.pending().is_some() {
        &EMPTY
    } else {
        core.transcript()
    }
}

#[derive(Debug)]
struct Note {
    after: Option<String>,
    lines: Vec<Line<'static>>,
}

#[derive(Debug)]
struct CachedRows {
    revision: u64,
    width: u16,
    options: render::Options,
    cwd: Option<String>,
    subagents: Option<Vec<SubagentInfo>>,
    rows: Vec<RenderedRow>,
}

#[derive(Clone, Copy)]
pub struct RenderContext<'a> {
    pub fold: &'a Fold,
    pub cwd: Option<&'a str>,
    pub subagents: &'a [SubagentInfo],
}

#[derive(Clone, Copy)]
pub enum Render<'a> {
    Committed,
    Live(Option<&'a str>),
}

#[derive(Debug, Default)]
pub struct Transcript {
    notes: Vec<Note>,
    rendered: std::collections::HashMap<String, CachedRows>,
}

impl Transcript {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn push_note(&mut self, fold: &Fold, lines: Vec<Line<'static>>) {
        if lines.is_empty() {
            return;
        }
        let after = fold.items.last().map(|item| item.key().to_owned());
        self.notes.push(Note { after, lines });
    }

    pub fn render_rows(
        &mut self,
        width: u16,
        options: render::Options,
        context: RenderContext<'_>,
        view: Render<'_>,
    ) -> Vec<RenderedRow> {
        let fold = context.fold;
        let include_live = matches!(view, Render::Live(_));
        let mut out = Vec::new();
        push_notes(&mut out, &self.notes, None, width);
        let history_len = if include_live {
            fold.displayed_history().len()
        } else {
            fold.items.len()
        };
        for index in 0..history_len {
            let item = &fold.items[index];
            let key = item.key().to_owned();
            let revision = fold.item_rev(index);
            let uses_subagents = item_uses_subagents(item);
            let cached = self.rendered.get(&key).is_some_and(|cached| {
                cached.revision == revision
                    && cached.width == width
                    && cached.options == options
                    && cached.cwd.as_deref() == context.cwd
                    && (!uses_subagents || cached.subagents.as_deref() == Some(context.subagents))
            });
            if cached {
                push_rows(&mut out, &self.rendered[&key].rows);
            } else {
                let mut lines = render::item(item, options, context.cwd, context.subagents, width);
                lines.extend(render::reactions(fold, item));
                let rows = encode_rows(&wrap::lines(&lines, width), width);
                push_rows(&mut out, &rows);
                self.rendered.insert(
                    key.clone(),
                    CachedRows {
                        revision,
                        width,
                        options,
                        cwd: context.cwd.map(str::to_owned),
                        subagents: uses_subagents.then(|| context.subagents.to_vec()),
                        rows,
                    },
                );
            }
            push_notes(&mut out, &self.notes, Some(&key), width);
        }
        if include_live && history_len < fold.items.len() {
            let hidden = fold.items[history_len].key();
            push_notes(&mut out, &self.notes, Some(hidden), width);
        }
        if let Render::Live(pending_prompt) = view {
            if let Some(prompt) = pending_prompt {
                push_lines(&mut out, &render::prompt_lines(prompt), width);
            }
            for item in &fold.acp_partial {
                let lines = render::item(item, options, context.cwd, context.subagents, width);
                push_lines(&mut out, &lines, width);
            }
        }
        out
    }
}

fn item_uses_subagents(item: &viz_transcript::TimelineItem) -> bool {
    match item {
        viz_transcript::TimelineItem::SessionMessage(_) => true,
        viz_transcript::TimelineItem::Tool(tool) => tool.record.sessions().next().is_some(),
        viz_transcript::TimelineItem::User(_)
        | viz_transcript::TimelineItem::Text { .. }
        | viz_transcript::TimelineItem::Thinking { .. }
        | viz_transcript::TimelineItem::Plan(_)
        | viz_transcript::TimelineItem::Compaction(_)
        | viz_transcript::TimelineItem::Media(_)
        | viz_transcript::TimelineItem::Continued { .. }
        | viz_transcript::TimelineItem::TurnStatus { .. }
        | viz_transcript::TimelineItem::TaskResult(_)
        | viz_transcript::TimelineItem::Notice { .. }
        | viz_transcript::TimelineItem::TurnEnd(_) => false,
    }
}

fn push_notes(out: &mut Vec<RenderedRow>, notes: &[Note], after: Option<&str>, width: u16) {
    for note in notes.iter().filter(|note| note.after.as_deref() == after) {
        push_lines(out, &note.lines, width);
    }
}

fn push_lines(out: &mut Vec<RenderedRow>, lines: &[Line<'_>], width: u16) {
    if lines.is_empty() {
        return;
    }
    let rows = encode_rows(&wrap::lines(lines, width), width);
    push_rows(out, &rows);
}

fn push_rows(out: &mut Vec<RenderedRow>, rows: &[RenderedRow]) {
    if rows.is_empty() {
        return;
    }
    if !out.is_empty() {
        out.push(RenderedRow::blank());
    }
    out.extend_from_slice(rows);
}
