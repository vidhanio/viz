//! Shared `rune_kit::Markdown` linkification, pill styling (`file://` and
//! canonical `viz://` entity URIs), and click handlers used across user
//! bubbles, assistant prose, plans, task results, and tool inspectors.

use std::{borrow::Cow, collections::HashMap, ops::Range};

use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use rune::{LinkPaint, Span, Tx};
use rune_kit::Markdown;
use viz_client::{
    pill::Pill,
    protocol::{EntityRef, OptionKind, RunStatus, VizUri},
};

use super::file_preview;
use crate::{
    app::Desktop,
    state::{Model, OptionRole, model_name, thinking_label, thread_title},
    theme::Theme,
};

/// Maximum display characters for a resolved entity pill label before
/// truncating with an ellipsis.
const MAX_PILL_LABEL_CHARS: usize = 42;

/// Exact byte length of a prefixed `UUIDv7` entity identifier (`4 + 36`).
const ENTITY_ID_LEN: usize = 40;

/// Result of a single-pass entity rewrite over Markdown prose, pairing the
/// rewritten Markdown with resolved `viz://` hover tooltips so callers never
/// parse the document twice.
pub struct PreparedMarkdown<'a> {
    /// Markdown with bare `viz://` URIs and entity IDs rewritten into links.
    pub text: Cow<'a, str>,
    /// Pre-resolved hover tooltips keyed by canonical `viz://` URI string.
    pub tooltips: HashMap<String, String>,
}

/// Escapes `\` and square brackets inside a Markdown link label.
#[must_use]
pub fn escape_link_label(label: &str) -> Cow<'_, str> {
    if !label.contains(['\\', '[', ']']) {
        return Cow::Borrowed(label);
    }
    Cow::Owned(
        label
            .replace('\\', "\\\\")
            .replace('[', "\\[")
            .replace(']', "\\]"),
    )
}

/// Rewrites bare `viz://` URIs and bare prefixed entity IDs (`thr_…`, `tsk_…`,
/// `ent_…`, `prj_…`) in Markdown prose and exact single-ID inline code spans
/// into canonical Markdown links with live titles and tooltips resolved from
/// `model` in a single `pulldown_cmark` pass.
///
/// Fenced/indented code blocks, multi-token inline code spans, and existing
/// Markdown links are preserved verbatim.
#[must_use]
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "pulldown-cmark's Event grows with parser features; only text spans are scanned for entities"
)]
#[expect(
    clippy::too_many_lines,
    reason = "one parse pass gathers entity replacements and tooltips with source ranges"
)]
pub fn prepare_entity_markdown<'a>(source: &'a str, model: &Model) -> PreparedMarkdown<'a> {
    if !might_contain_viz_entity(source) {
        return PreparedMarkdown {
            text: Cow::Borrowed(source),
            tooltips: HashMap::new(),
        };
    }

    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let mut replacements: Vec<(Range<usize>, String)> = Vec::new();
    let mut tooltips: HashMap<String, String> = HashMap::new();
    let mut in_code_block = 0usize;
    let mut in_link = 0usize;

    for (event, range) in Parser::new_ext(source, options).into_offset_iter() {
        match event {
            Event::Start(Tag::CodeBlock(_)) => in_code_block += 1,
            Event::End(TagEnd::CodeBlock) => in_code_block = in_code_block.saturating_sub(1),
            Event::Start(Tag::Link { dest_url, .. }) => {
                in_link += 1;
                if dest_url.starts_with("viz://")
                    && !tooltips.contains_key(dest_url.as_ref())
                    && let Some(uri) = VizUri::parse(&dest_url)
                {
                    tooltips.insert(
                        dest_url.as_ref().to_owned(),
                        resolve_viz_tooltip(&uri, model),
                    );
                }
            }
            Event::Start(Tag::Image { .. }) => in_link += 1,
            Event::End(TagEnd::Link | TagEnd::Image) => in_link = in_link.saturating_sub(1),
            Event::Code(code) if in_code_block == 0 && in_link == 0 => {
                let trimmed = code.trim();
                if let Some(uri) = parse_exact_entity(trimmed) {
                    replacements.push((range, format_entity_link(&uri, model, &mut tooltips)));
                }
            }
            Event::Text(_) if in_code_block == 0 && in_link == 0 => {
                if let Some(slice) = source.get(range.clone()) {
                    scan_prose_entities(
                        slice,
                        range.start,
                        model,
                        &mut replacements,
                        &mut tooltips,
                    );
                }
            }
            _ => {}
        }
    }

    if replacements.is_empty() {
        return PreparedMarkdown {
            text: Cow::Borrowed(source),
            tooltips,
        };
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
    PreparedMarkdown {
        text: Cow::Owned(out),
        tooltips,
    }
}

/// Applies the shared flat horizontal-rule table styling onto a
/// `rune_kit::MarkdownStyle` for both user bubbles and assistant prose.
#[must_use]
#[expect(
    clippy::too_many_arguments,
    reason = "the table style threads its palette, spacing, and border choices through one builder"
)]
pub fn with_table_style(
    style: rune_kit::MarkdownStyle,
    font: rune::TextStyle,
    cell_pad: (f32, f32),
    margin: (f32, f32),
    full_width: bool,
    theme: &Theme,
) -> rune_kit::MarkdownStyle {
    let style = style
        .table_outline(None)
        .table_header_fill(rune::Color::TRANSPARENT)
        .table_header_text(theme.text_strong)
        .table_header_weight(600.0)
        .table_rules(theme.hairline)
        .table_flush_left(true)
        .table_font(font)
        .table_cell_padding(cell_pad.0, cell_pad.1)
        .table_header_pad(cell_pad.0, cell_pad.1)
        .table_margin(margin.0, margin.1)
        .table_scroll_bar(theme.faint.alpha(0.35), theme.muted.alpha(0.55));
    if full_width {
        style.table_full_width(true)
    } else {
        style
    }
}

/// Configures `md` with clickable `file://` and canonical `viz://` entity
/// pills, routing every link click to [`Desktop::timeline_open_url`].
pub fn with_entity_pills(
    md: Markdown,
    tooltips: HashMap<String, String>,
    cwd: Option<&str>,
    theme: &Theme,
) -> Markdown {
    let palette = crate::ui::EntityPalette::from_theme(theme);
    let cwd_owned = cwd.map(|path| path.trim_end_matches('/').to_owned());

    md.on_link_tx(|desktop: &mut Desktop, url: &str, tx: &mut Tx| {
        desktop.timeline_open_url(url, tx);
    })
    .link_style(move |url| pill_style(url, &palette))
    .link_help(move |url| pill_help(url, cwd_owned.as_deref(), &tooltips))
}

fn pill_style(url: &str, palette: &crate::ui::EntityPalette) -> Option<(Span, LinkPaint)> {
    Pill::of_url(url).map(|pill| crate::pills::link_style(&pill, palette))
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
        Some((start, end)) if start == end => format!("Preview {path} (L{start})"),
        Some((start, end)) => format!("Preview {path} (L{start}–L{end})"),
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
    tooltips: &mut HashMap<String, String>,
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
                    format_entity_link(&uri, model, tooltips),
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
                format_entity_link(&uri, model, tooltips),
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

fn format_entity_link(
    uri: &VizUri,
    model: &Model,
    tooltips: &mut HashMap<String, String>,
) -> String {
    let label = resolve_entity_label(uri, model);
    let escaped = escape_link_label(&label);
    let uri_str = uri.to_string();
    tooltips
        .entry(uri_str.clone())
        .or_insert_with(|| resolve_viz_tooltip(uri, model));
    format!("[{escaped}]({uri_str})")
}

#[expect(
    clippy::too_many_lines,
    reason = "resolving a label from every model source keeps fallback order in one place"
)]
fn resolve_entity_label(uri: &VizUri, model: &Model) -> String {
    match uri {
        VizUri::Thread { thread, entry } => {
            let base = model.summary(*thread).map_or_else(
                || {
                    model
                        .delegated()
                        .iter()
                        .find(|child| child.id == *thread)
                        .map_or_else(|| thread.short(), |child| child.title.clone())
                },
                |summary| truncate_label(thread_title(summary), MAX_PILL_LABEL_CHARS),
            );
            match entry {
                Some(entry) => format!("{base} › {}", entry.short()),
                None => base,
            }
        }
        VizUri::Task { task } => model
            .delegated()
            .iter()
            .find(|item| item.legacy_task_ids.contains(task))
            .map(|item| item.title.trim())
            .filter(|title| !title.is_empty())
            .map_or_else(
                || task.short(),
                |title| truncate_label(title, MAX_PILL_LABEL_CHARS),
            ),
        VizUri::Entry { entry } => entry.short(),
        VizUri::Project { project } => model
            .cache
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
                || display_model.to_owned(),
                |level| format!("{display_model} · {}", thinking_label(level)),
            )
        }
        VizUri::File { path, lines } => {
            let short = path
                .rsplit('/')
                .next()
                .filter(|name| !name.is_empty())
                .unwrap_or(path);
            match lines {
                Some((start, end)) if start == end => format!("{short}:L{start}"),
                Some((start, end)) => format!("{short}:L{start}–L{end}"),
                None => truncate_label(short, MAX_PILL_LABEL_CHARS),
            }
        }
        VizUri::Attachment { id, .. } => truncate_label(id, MAX_PILL_LABEL_CHARS),
        VizUri::Run { run } => run.short(),
        VizUri::Skill { name } => name.clone(),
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
            .find(|opt| opt.role() == OptionRole::Model && opt.kind == OptionKind::Select)
            && let Some(choice) = opt.choices.iter().find(|choice| choice.value == value)
        {
            return model_name(choice);
        }
    }
    value
}

#[expect(
    clippy::too_many_lines,
    reason = "resolving tooltip copy from every model source keeps fallback order in one place"
)]
fn resolve_viz_tooltip(uri: &VizUri, model: &Model) -> String {
    match uri {
        VizUri::Thread { thread, entry } => {
            let title = model.summary(*thread).map_or_else(
                || {
                    model
                        .delegated()
                        .iter()
                        .find(|child| child.id == *thread)
                        .map_or_else(|| thread.short(), |child| child.title.clone())
                },
                |summary| thread_title(summary).to_owned(),
            );
            entry.map_or_else(
                || format!("Open thread “{title}”"),
                |entry| format!("Jump to {} in “{title}”", entry.short()),
            )
        }
        VizUri::Task { task } => model
            .delegated()
            .iter()
            .find(|item| item.legacy_task_ids.contains(task))
            .map_or_else(
                || format!("Open subagent {}", task.short()),
                |item| {
                    let status = match item.status {
                        RunStatus::Running => "running",
                        RunStatus::Queued => "queued",
                        RunStatus::Completed => "completed",
                        RunStatus::Failed => "failed",
                        RunStatus::Interrupted => "interrupted",
                        RunStatus::Cancelled => "stopped",
                    };
                    let title = if item.title.trim().is_empty() {
                        task.short()
                    } else {
                        item.title.trim().to_owned()
                    };
                    format!("Open subagent “{title}” ({status})")
                },
            ),
        VizUri::Entry { entry } => format!("Jump to message {}", entry.short()),
        VizUri::Project { project } => model
            .cache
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
                    .find(|harness| harness.id == id)
                    .map_or(id, |harness| harness.name.as_str())
            });
            match (harness_prefix, thinking) {
                (Some(harness), Some(level)) => {
                    format!(
                        "{harness} · {display_model} · {} thinking",
                        thinking_label(level)
                    )
                }
                (Some(harness), None) => format!("{harness} · {display_model}"),
                (None, Some(level)) => {
                    format!("{display_model} · {} thinking", thinking_label(level))
                }
                (None, None) => display_model.to_owned(),
            }
        }
        VizUri::File { path, lines } => format_file_preview_help(
            path,
            lines.map(|(start, end)| (start.get() as usize, end.get() as usize)),
        ),
        VizUri::Attachment { .. } => "Preview attachment".into(),
        VizUri::Run { run } => format!("Run {}", run.short()),
        VizUri::Request { request } => format!("Request {}", request.short()),
        VizUri::Skill { name } => format!("Skill {name}"),
    }
}

fn fallback_viz_tooltip(uri: &VizUri) -> String {
    match uri {
        VizUri::Thread { entry: Some(_), .. } => "Jump to message in thread".into(),
        VizUri::Thread { entry: None, .. } => "Open thread".into(),
        VizUri::Task { .. } => "Open subagent".into(),
        VizUri::Entry { .. } => "Jump to message".into(),
        VizUri::Project { .. } => "Filter by project".into(),
        VizUri::File { path, lines } => format_file_preview_help(
            path,
            lines.map(|(start, end)| (start.get() as usize, end.get() as usize)),
        ),
        VizUri::Attachment { .. } => "Preview attachment".into(),
        VizUri::Model { .. } => "Model reference".into(),
        VizUri::Run { .. } => "Run reference".into(),
        VizUri::Request { .. } => "Request reference".into(),
        VizUri::Skill { .. } => "Skill".into(),
    }
}

fn truncate_label(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    match trimmed.char_indices().nth(max_chars) {
        Some((end, _)) => format!("{}…", trimmed[..end].trim_end()),
        None => trimmed.to_owned(),
    }
}
