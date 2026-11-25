//! Shared `rune_kit::Markdown` linkification, pill styling (`file://` and
//! canonical `viz://` entity URIs), and click handlers used across user
//! bubbles, assistant prose, plans, task results, and tool inspectors.

use std::{borrow::Cow, collections::HashMap, fmt::Write as _, ops::Range};

use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use rune::{Color, LinkPaint, Span, Tx};
use rune_kit::Markdown;
use viz_client::protocol::{EntityRef, OptionKind, TaskStatus, VizUri};

use super::file_preview;
use crate::{
    app::Desktop,
    model::{Model, OptionRole, model_name, option_role, thinking_label, thread_title},
    theme::Theme,
    update::{Msg, TimelineMsg},
};

/// Maximum display characters for a resolved entity pill label before
/// truncating with an ellipsis.
const MAX_PILL_LABEL_CHARS: usize = 42;

/// Exact byte length of a prefixed `UUIDv7` entity identifier (`4 + 36`).
const ENTITY_ID_LEN: usize = 40;

/// Rewrites bare `viz://` URIs and bare prefixed entity IDs (`thr_…`, `tsk_…`,
/// `ent_…`, `prj_…`) in Markdown prose and exact single-ID inline code spans
/// into canonical Markdown links with live titles resolved from `model`.
///
/// Fenced/indented code blocks, multi-token inline code spans, and existing
/// Markdown links are preserved verbatim.
#[must_use]
pub fn prepare_entity_markdown<'a>(source: &'a str, model: &Model) -> Cow<'a, str> {
    if !might_contain_viz_entity(source) {
        return Cow::Borrowed(source);
    }

    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let mut replacements: Vec<(Range<usize>, String)> = Vec::new();
    let mut in_code_block = 0usize;
    let mut in_link = 0usize;

    for (event, range) in Parser::new_ext(source, options).into_offset_iter() {
        match event {
            Event::Start(Tag::CodeBlock(_)) => in_code_block += 1,
            Event::End(TagEnd::CodeBlock) => in_code_block = in_code_block.saturating_sub(1),
            Event::Start(Tag::Link { .. } | Tag::Image { .. }) => in_link += 1,
            Event::End(TagEnd::Link | TagEnd::Image) => in_link = in_link.saturating_sub(1),
            Event::Code(code) if in_code_block == 0 && in_link == 0 => {
                let trimmed = code.trim();
                if let Some(uri) = parse_exact_entity(trimmed) {
                    replacements.push((range, format_entity_link(&uri, model)));
                }
            }
            Event::Text(_) if in_code_block == 0 && in_link == 0 => {
                if let Some(slice) = source.get(range.clone()) {
                    scan_prose_entities(slice, range.start, model, &mut replacements);
                }
            }
            _ => {}
        }
    }

    if replacements.is_empty() {
        return Cow::Borrowed(source);
    }

    replacements.sort_by_key(|(range, _)| range.start);
    let mut out = String::with_capacity(source.len() + replacements.len() * 24);
    let mut cursor = 0usize;
    for (range, replacement) in replacements {
        if range.start < cursor || range.end > source.len() {
            continue;
        }
        out.push_str(&source[cursor..range.start]);
        out.push_str(&replacement);
        cursor = range.end;
    }
    out.push_str(&source[cursor..]);
    Cow::Owned(out)
}

/// Configures `md` with clickable `file://` and canonical `viz://` entity
/// pills, routing every link click to [`TimelineMsg::OpenUrl`].
pub fn with_entity_pills(
    md: Markdown,
    prepared: &str,
    model: &Model,
    cwd: Option<&str>,
    t: &Theme,
) -> Markdown {
    let palette = PillColors::from_theme(t);
    let cwd_owned = cwd.map(|p| p.trim_end_matches('/').to_owned());
    let tooltips = collect_viz_tooltips(prepared, model);

    md.on_link_tx(|s: &mut Desktop, url: &str, tx: &mut Tx| {
        s.dispatch(Msg::Timeline(TimelineMsg::OpenUrl(url.to_owned())), tx);
    })
    .link_style(move |url| pill_style(url, palette))
    .link_help(move |url| pill_help(url, cwd_owned.as_deref(), &tooltips))
}

#[derive(Clone, Copy)]
struct PillColors {
    text: Color,
    text_strong: Color,
    accent: Color,
    accent_text: Color,
    delegated: Color,
    info: Color,
    dark: bool,
}

impl PillColors {
    const fn from_theme(t: &Theme) -> Self {
        Self {
            text: t.text,
            text_strong: t.text_strong,
            accent: t.accent,
            accent_text: t.accent_text,
            delegated: t.delegated,
            info: t.info,
            dark: t.k.dark,
        }
    }
}

fn pill_style(url: &str, c: PillColors) -> Option<(Span, LinkPaint)> {
    let rest_alpha = if c.dark { 0.15 } else { 0.11 };
    let hover_alpha = if c.dark { 0.24 } else { 0.19 };

    if let Some(uri) = VizUri::parse(url) {
        if matches!(uri, VizUri::File { .. } | VizUri::Attachment { .. }) {
            let rest_bg = c.text.alpha(if c.dark { 0.08 } else { 0.06 });
            let hover_bg = c.text.alpha(if c.dark { 0.14 } else { 0.11 });
            let span = Span::new(0, 0)
                .color(c.text_strong)
                .weight(500.0)
                .bg(rest_bg, 2.0);
            let paint = LinkPaint::new().color(c.accent_text).bg(hover_bg);
            return Some((span, paint));
        }
        let (fg, rest_bg, hover_bg) = match uri {
            VizUri::Thread { .. } => (
                c.accent_text,
                c.accent.alpha(rest_alpha),
                c.accent.alpha(hover_alpha),
            ),
            VizUri::Task { .. } | VizUri::Model { .. } => (
                c.delegated,
                c.delegated.alpha(rest_alpha),
                c.delegated.alpha(hover_alpha),
            ),
            VizUri::Project { .. } => (c.info, c.info.alpha(rest_alpha), c.info.alpha(hover_alpha)),
            VizUri::Entry { .. }
            | VizUri::Run { .. }
            | VizUri::Request { .. }
            | VizUri::File { .. }
            | VizUri::Attachment { .. } => (
                c.text_strong,
                c.text.alpha(if c.dark { 0.09 } else { 0.07 }),
                c.text.alpha(if c.dark { 0.16 } else { 0.13 }),
            ),
        };
        let span = Span::new(0, 0).color(fg).weight(500.0).bg(rest_bg, 3.0);
        let paint = LinkPaint::new().color(fg).bg(hover_bg);
        return Some((span, paint));
    }

    if url.starts_with("file://") {
        let rest_bg = c.text.alpha(if c.dark { 0.08 } else { 0.06 });
        let hover_bg = c.text.alpha(if c.dark { 0.14 } else { 0.11 });
        let span = Span::new(0, 0)
            .color(c.text_strong)
            .weight(500.0)
            .bg(rest_bg, 2.0);
        let paint = LinkPaint::new().color(c.accent_text).bg(hover_bg);
        return Some((span, paint));
    }
    None
}

fn pill_help(url: &str, cwd: Option<&str>, tooltips: &HashMap<String, String>) -> Option<String> {
    if let Some(tip) = tooltips.get(url) {
        return Some(tip.clone());
    }
    if let Some(uri) = VizUri::parse(url) {
        return Some(fallback_viz_tooltip(&uri));
    }
    if let Some((path, lines)) = file_preview::parse_file_link(url) {
        let rel = cwd
            .and_then(|root| path.strip_prefix(root))
            .and_then(|rest| rest.strip_prefix('/'))
            .filter(|rest| !rest.is_empty())
            .unwrap_or(&path);
        return Some(format_file_preview_help(rel, lines));
    }
    None
}

fn format_file_preview_help(path: &str, lines: Option<(usize, usize)>) -> String {
    match lines {
        Some((a, b)) if a == b => format!("Preview {path} (L{a})"),
        Some((a, b)) => format!("Preview {path} (L{a}–L{b})"),
        None => format!("Preview {path}"),
    }
}

fn might_contain_viz_entity(source: &str) -> bool {
    source.contains("viz://")
        || source.contains("thr_")
        || source.contains("tsk_")
        || source.contains("ent_")
        || source.contains("prj_")
}

fn parse_exact_entity(token: &str) -> Option<VizUri> {
    if let Some(uri) = VizUri::parse(token) {
        return Some(uri);
    }
    match EntityRef::parse(token)? {
        entity @ (EntityRef::Thread(_)
        | EntityRef::Task(_)
        | EntityRef::Entry(_)
        | EntityRef::Project(_)) => Some(entity.to_uri()),
        EntityRef::Run(_) | EntityRef::Request(_) => None,
    }
}

fn scan_prose_entities(
    slice: &str,
    base: usize,
    model: &Model,
    out: &mut Vec<(Range<usize>, String)>,
) {
    let bytes = slice.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if slice[i..].starts_with("viz://") && is_token_start_boundary(slice, i) {
            let mut end = i + 6;
            while end < bytes.len() && is_uri_char(bytes[end]) {
                end += 1;
            }
            let mut trimmed_end = end;
            while trimmed_end > i + 6
                && matches!(
                    bytes[trimmed_end - 1],
                    b'.' | b',' | b';' | b':' | b'!' | b'?' | b')' | b']' | b'}' | b'\'' | b'"'
                )
            {
                trimmed_end -= 1;
            }
            if let Some(uri) = VizUri::parse(&slice[i..trimmed_end]) {
                out.push((
                    (base + i)..(base + trimmed_end),
                    format_entity_link(&uri, model),
                ));
                i = trimmed_end;
                continue;
            }
        } else if i + ENTITY_ID_LEN <= bytes.len()
            && matches!(&bytes[i..i + 4], b"thr_" | b"tsk_" | b"ent_" | b"prj_")
            && is_id_start_boundary(slice, i)
            && is_id_end_boundary(slice, i + ENTITY_ID_LEN)
            && let Some(entity) = EntityRef::parse(&slice[i..i + ENTITY_ID_LEN])
        {
            let uri = entity.to_uri();
            out.push((
                (base + i)..(base + i + ENTITY_ID_LEN),
                format_entity_link(&uri, model),
            ));
            i += ENTITY_ID_LEN;
            continue;
        }
        let step = slice[i..].chars().next().map_or(1, char::len_utf8);
        i += step;
    }
}

fn is_token_start_boundary(slice: &str, idx: usize) -> bool {
    idx == 0
        || slice[..idx]
            .chars()
            .next_back()
            .is_some_and(|ch| !ch.is_ascii_alphanumeric() && ch != '_' && ch != '/')
}

fn is_id_start_boundary(slice: &str, idx: usize) -> bool {
    idx == 0
        || slice[..idx]
            .chars()
            .next_back()
            .is_some_and(|ch| !ch.is_ascii_alphanumeric() && ch != '_' && ch != '/' && ch != ':')
}

/// Whether an id ending at byte `end` is followed by a non-id character.
///
/// `end` may fall inside a multi-byte character (for example when an
/// `→` sits within the candidate span); that span can't be an ASCII id, so it
/// isn't a boundary.
fn is_id_end_boundary(slice: &str, end: usize) -> bool {
    end >= slice.len()
        || slice
            .get(end..)
            .and_then(|rest| rest.chars().next())
            .is_some_and(|ch| !ch.is_ascii_alphanumeric() && ch != '_' && ch != '-')
}

const fn is_uri_char(byte: u8) -> bool {
    byte.is_ascii_graphic() && !matches!(byte, b'<' | b'>' | b'"' | b'\'' | b'`')
}

fn format_entity_link(uri: &VizUri, model: &Model) -> String {
    let label = resolve_entity_label(uri, model);
    let escaped = label
        .replace('\\', "\\\\")
        .replace('[', "\\[")
        .replace(']', "\\]");
    let mut link = String::with_capacity(escaped.len() + 64);
    let _ = write!(link, "[{escaped}]({uri})");
    link
}

fn resolve_entity_label(uri: &VizUri, model: &Model) -> String {
    match uri {
        VizUri::Thread { thread, entry } => {
            let base = model.summary(*thread).map_or_else(
                || thread.short(),
                |summary| truncate_label(thread_title(summary), MAX_PILL_LABEL_CHARS),
            );
            entry.map_or_else(
                || format!("& {base}"),
                |entry| format!("& {base} › {}", entry.short()),
            )
        }
        VizUri::Task { task } => {
            let title = model
                .tasks()
                .iter()
                .find(|item| item.id == *task)
                .map(|item| item.title.trim())
                .filter(|title| !title.is_empty())
                .map_or_else(
                    || task.short(),
                    |title| truncate_label(title, MAX_PILL_LABEL_CHARS),
                );
            format!("& {title}")
        }
        VizUri::Entry { entry } => format!("¶ {}", entry.short()),
        VizUri::Project { project } => model
            .cache()
            .projects()
            .find(|item| item.id == *project)
            .map_or_else(
                || project.short(),
                |item| truncate_label(&item.name, MAX_PILL_LABEL_CHARS),
            ),
        VizUri::Model {
            harness,
            model: model_value,
            thinking,
        } => {
            let display_model = resolve_model_display(model, harness.as_deref(), model_value);
            thinking.as_deref().map_or_else(
                || format!("^ {display_model}"),
                |level| format!("^ {display_model} · {}", thinking_label(level)),
            )
        }
        VizUri::File { path, lines } => {
            let short = path
                .rsplit('/')
                .next()
                .filter(|name| !name.is_empty())
                .unwrap_or(path);
            match lines {
                Some((a, b)) if a == b => format!("{short}:L{a}"),
                Some((a, b)) => format!("{short}:L{a}–L{b}"),
                None => truncate_label(short, MAX_PILL_LABEL_CHARS),
            }
        }
        VizUri::Attachment { id, .. } => truncate_label(id, MAX_PILL_LABEL_CHARS),
        VizUri::Run { run } => run.short(),
        VizUri::Request { request } => request.short(),
    }
}

fn resolve_model_display<'a>(model: &'a Model, harness: Option<&str>, value: &'a str) -> &'a str {
    for candidate in model.harnesses() {
        if harness.is_some_and(|id| id != candidate.id) {
            continue;
        }
        if let Some(opt) = candidate
            .options
            .iter()
            .find(|opt| option_role(opt) == OptionRole::Model && opt.kind == OptionKind::Select)
            && let Some(choice) = opt.choices.iter().find(|c| c.value == value)
        {
            return model_name(choice);
        }
    }
    value
}

fn collect_viz_tooltips(prepared: &str, model: &Model) -> HashMap<String, String> {
    let mut tips = HashMap::new();
    if !prepared.contains("viz://") {
        return tips;
    }
    for (event, _) in Parser::new_ext(
        prepared,
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS,
    )
    .into_offset_iter()
    {
        if let Event::Start(Tag::Link { dest_url, .. }) = event
            && dest_url.starts_with("viz://")
            && !tips.contains_key(dest_url.as_ref())
            && let Some(uri) = VizUri::parse(&dest_url)
        {
            tips.insert(
                dest_url.as_ref().to_owned(),
                resolve_viz_tooltip(&uri, model),
            );
        }
    }
    tips
}

fn resolve_viz_tooltip(uri: &VizUri, model: &Model) -> String {
    match uri {
        VizUri::Thread { thread, entry } => {
            let title = model.summary(*thread).map_or_else(
                || thread.short(),
                |summary| thread_title(summary).to_owned(),
            );
            entry.map_or_else(
                || format!("Open thread “{title}”"),
                |entry| format!("Jump to {} in “{title}”", entry.short()),
            )
        }
        VizUri::Task { task } => model
            .tasks()
            .iter()
            .find(|item| item.id == *task)
            .map_or_else(
                || format!("Open task {}", task.short()),
                |item| {
                    let status = match item.status {
                        TaskStatus::Running => "running",
                        TaskStatus::Queued => "queued",
                        TaskStatus::Completed => "completed",
                        TaskStatus::Failed => "failed",
                        TaskStatus::Cancelled => "stopped",
                    };
                    let title = if item.title.trim().is_empty() {
                        task.short()
                    } else {
                        item.title.trim().to_owned()
                    };
                    format!("Open task “{title}” ({status})")
                },
            ),
        VizUri::Entry { entry } => format!("Jump to message {}", entry.short()),
        VizUri::Project { project } => model
            .cache()
            .projects()
            .find(|item| item.id == *project)
            .map_or_else(
                || format!("Filter project {}", project.short()),
                |item| format!("Filter project “{}”", item.name),
            ),
        VizUri::Model {
            harness,
            model: model_value,
            thinking,
        } => {
            let display_model = resolve_model_display(model, harness.as_deref(), model_value);
            let harness_prefix = harness.as_deref().map(|id| {
                model
                    .harnesses()
                    .iter()
                    .find(|h| h.id == id)
                    .map_or(id, |h| h.name.as_str())
            });
            match (harness_prefix, thinking) {
                (Some(h), Some(level)) => {
                    format!("{h} · {display_model} · {} thinking", thinking_label(level))
                }
                (Some(h), None) => format!("{h} · {display_model}"),
                (None, Some(level)) => {
                    format!("{display_model} · {} thinking", thinking_label(level))
                }
                (None, None) => display_model.to_owned(),
            }
        }
        VizUri::File { path, lines } => format_file_preview_help(path, *lines),
        VizUri::Attachment { .. } => "Preview attachment".into(),
        VizUri::Run { run } => format!("Run {}", run.short()),
        VizUri::Request { request } => format!("Request {}", request.short()),
    }
}

fn fallback_viz_tooltip(uri: &VizUri) -> String {
    match uri {
        VizUri::Thread { entry: Some(_), .. } => "Jump to message in thread".into(),
        VizUri::Thread { entry: None, .. } => "Open thread".into(),
        VizUri::Task { .. } => "Open delegated task".into(),
        VizUri::Entry { .. } => "Jump to message".into(),
        VizUri::Project { .. } => "Filter by project".into(),
        VizUri::File { path, lines } => format_file_preview_help(path, *lines),
        VizUri::Attachment { .. } => "Preview attachment".into(),
        VizUri::Model { .. } => "Model reference".into(),
        VizUri::Run { .. } => "Run reference".into(),
        VizUri::Request { .. } => "Request reference".into(),
    }
}

fn truncate_label(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    match trimmed.char_indices().nth(max_chars) {
        Some((end, _)) => format!("{}…", trimmed[..end].trim_end()),
        None => trimmed.to_owned(),
    }
}
