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

/// Bounded best-effort excerpt of an entry's searchable text.
///
/// Contentless FTS5 tables cannot return matched text via `snippet()`, so this
/// flattens control characters and keeps a leading window without re-tokenizing
/// the query. Matches past the window intentionally keep the leading excerpt.
pub(super) fn excerpt(text: &str) -> String {
    const MAX_CHARS: usize = 160;
    let flattened: String = text
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let mut excerpt: String = flattened.chars().take(MAX_CHARS).collect();
    if flattened.chars().nth(MAX_CHARS).is_some() {
        excerpt.push('…');
    }
    excerpt
}
