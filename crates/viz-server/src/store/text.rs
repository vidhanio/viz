//! Plain-text projections of transcript entries for session seeds, full-text
//! search, and search snippets.

use viz_protocol::EntryData;

pub(super) fn remember_attachments(data: &EntryData, into: &mut Vec<String>) {
    let EntryData::Prompt { attachments, .. } = data else {
        return;
    };
    for attachment in attachments {
        if !into.contains(&attachment.digest) {
            into.push(attachment.digest.clone());
        }
    }
}

pub(super) fn seed_line(data: &EntryData) -> Option<String> {
    match data {
        EntryData::Prompt { text, .. } => Some(format!("user: {text}")),
        EntryData::Text { text } => Some(format!("assistant: {text}")),
        EntryData::Compaction { summary } => Some(format!("compaction: {summary}")),
        EntryData::Error { message } => Some(format!("error: {message}")),
        EntryData::TaskResult {
            title,
            status,
            summary,
            ..
        } => Some(format!("task {title} ({status:?}): {summary}")),
        EntryData::Thought { .. } | EntryData::Tool(_) | EntryData::Plan { .. } => None,
    }
}

pub(super) fn searchable_text(data: &EntryData) -> String {
    match data {
        EntryData::Prompt { text, .. } | EntryData::Text { text } | EntryData::Thought { text } => {
            text.clone()
        }
        EntryData::Tool(call) => {
            let fields = [
                Some(call.title.as_str()),
                call.command.as_deref(),
                call.path.as_deref(),
                call.output.as_deref(),
            ];
            let diff = call.diff.as_ref().map(|diff| {
                [
                    diff.path.as_str(),
                    diff.old_text.as_str(),
                    diff.new_text.as_str(),
                ]
            });
            fields
                .into_iter()
                .flatten()
                .chain(diff.into_iter().flatten())
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join("\n")
        }
        EntryData::Error { message } => message.clone(),
        EntryData::Compaction { summary } => summary.clone(),
        EntryData::TaskResult { title, summary, .. } => format!("{title}\n{summary}"),
        EntryData::Plan { entries } => entries
            .iter()
            .map(|entry| entry.content.as_str())
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

pub(super) fn search_text(data: &EntryData) -> Option<String> {
    let sanitized = searchable_text(data).replace(['\0', '\u{1}', '\u{2}'], " ");
    (!sanitized.trim().is_empty()).then_some(sanitized)
}

pub(super) fn search_terms(query: &str) -> Vec<String> {
    query
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|term| !term.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// Bounded best-effort excerpt centered on the first matching term.
///
/// Contentless FTS5 tables cannot return matched text via `snippet()`, so this
/// flattens control characters and centers a bounded window around the first
/// matched query term.
pub(super) fn excerpt(text: &str, terms: &[String]) -> String {
    const MAX_CHARS: usize = 160;
    let flattened: String = text
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let chars: Vec<char> = flattened.chars().collect();
    if chars.len() <= MAX_CHARS {
        return flattened;
    }
    let (start, end) = match match_span(&chars, terms) {
        Some((position, length)) => {
            let has_leading = position > 0;
            let has_trailing = position + length < chars.len();
            let max_width = if has_leading && has_trailing {
                MAX_CHARS - 1
            } else {
                MAX_CHARS
            };
            let width = max_width.max(length.min(MAX_CHARS));
            let desired = if position + length <= width && has_trailing {
                0
            } else if chars.len().saturating_sub(position) <= width && has_leading {
                chars.len().saturating_sub(width)
            } else {
                position
                    .saturating_sub(width.saturating_sub(length) / 2)
                    .min(chars.len().saturating_sub(width))
            };
            (desired, (desired + width).min(chars.len()))
        }
        None => (0, MAX_CHARS),
    };
    let mut excerpt = String::new();
    if start > 0 {
        excerpt.push('…');
    }
    excerpt.extend(&chars[start..end]);
    if end < chars.len() {
        excerpt.push('…');
    }
    excerpt
}

fn match_span(chars: &[char], terms: &[String]) -> Option<(usize, usize)> {
    let lowered: Vec<(char, usize)> = chars
        .iter()
        .enumerate()
        .flat_map(|(index, ch)| ch.to_lowercase().map(move |lower| (lower, index)))
        .collect();
    let mut best: Option<(usize, usize)> = None;
    for term in terms {
        let needle: Vec<char> = term.chars().flat_map(char::to_lowercase).collect();
        if needle.is_empty() || needle.len() > lowered.len() {
            continue;
        }
        let window = lowered.windows(needle.len());
        if let Some(offset) = window
            .into_iter()
            .position(|window| window.iter().map(|(ch, _)| *ch).eq(needle.iter().copied()))
        {
            let start = lowered[offset].1;
            let end = lowered[offset + needle.len() - 1].1 + 1;
            if best.is_none_or(|(best_start, _)| start < best_start) {
                best = Some((start, end - start));
            }
        }
    }
    best
}
