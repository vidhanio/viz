//! Unified `@` mention completion shared by both frontends.

use std::{cell::RefCell, ops::Range};

use nucleo_matcher::{
    Config, Matcher, Utf32Str,
    pattern::{CaseMatching, Normalization, Pattern},
};
pub use viz_client::short_thread_id;
use viz_protocol::{
    BotInfo, FileEntry, FileEntryKind, HarnessInfo, OptionCategory, OptionChoice, OptionKind,
    ThreadId, ThreadStatus, ThreadSummary,
};

/// Kind-specific data for one `@` completion candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MentionKind {
    File { path: String, kind: FileEntryKind },
    Thread { id: ThreadId },
    Bot { handle: String },
    Model { harness: String, value: String },
}

/// One ranked `@` completion candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MentionItem {
    pub kind: MentionKind,
    pub label: String,
    pub detail: Option<String>,
    pub insert: String,
    pub score: u32,
}

impl MentionItem {
    /// Text inserted into the composer when this candidate is accepted.
    #[must_use]
    pub fn completion_insert(&self) -> String {
        let trailing = match self.kind {
            MentionKind::File {
                kind: FileEntryKind::Directory,
                ..
            } => "",
            MentionKind::File { .. }
            | MentionKind::Thread { .. }
            | MentionKind::Bot { .. }
            | MentionKind::Model { .. } => " ",
        };
        format!("{}{trailing}", self.insert)
    }

    /// Short kind badge for popup rows.
    #[must_use]
    pub const fn badge(&self) -> &'static str {
        self.kind.badge()
    }
}

impl MentionKind {
    /// Short kind badge for popup rows.
    #[must_use]
    pub const fn badge(&self) -> &'static str {
        match self {
            Self::File { kind, .. } => match kind {
                FileEntryKind::Directory => "dir",
                FileEntryKind::File | FileEntryKind::Symlink => "file",
            },
            Self::Thread { .. } => "thread",
            Self::Bot { .. } => "bot",
            Self::Model { .. } => "model",
        }
    }
}

/// Sources ranked together for one `@` completion pass.
#[derive(Debug, Clone, Copy)]
pub struct MentionSources<'a> {
    pub files: &'a [FileEntry],
    pub threads: &'a [ThreadSummary],
    pub bots: &'a [BotInfo],
    pub harnesses: &'a [HarnessInfo],
}

/// Active editable `@token` at a UTF-8 caret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MentionToken<'a> {
    pub range: Range<usize>,
    pub query: &'a str,
}

/// Finds the `@query` token around `caret` in `text`. Returns `None` when the
/// caret is not inside a whitespace-delimited token beginning with `@` or is
/// not a UTF-8 boundary.
#[must_use]
pub fn mention_token(text: &str, caret: usize) -> Option<MentionToken<'_>> {
    let before = text.get(..caret)?;
    let after = text.get(caret..)?;
    let prefix = before.rsplit(char::is_whitespace).next()?;
    let start = before.len().saturating_sub(prefix.len());
    let mut chars = prefix.chars();
    if chars.next()? != '@' {
        return None;
    }
    let end = caret + after.find(char::is_whitespace).unwrap_or(after.len());
    Some(MentionToken {
        range: start..end,
        query: chars.as_str(),
    })
}

/// Replaces `token.range` in `text` with `item.completion_insert()`.
///
/// Returns the updated text plus the UTF-8 caret immediately after the
/// inserted completion; text outside the token range is preserved verbatim.
#[must_use]
pub fn accept_mention(
    text: &str,
    token: &MentionToken<'_>,
    item: &MentionItem,
) -> Option<(String, usize)> {
    let range = token.range.clone();
    if range.start > range.end
        || range.end > text.len()
        || !text.is_char_boundary(range.start)
        || !text.is_char_boundary(range.end)
    {
        return None;
    }
    let insert = item.completion_insert();
    let mut updated = String::with_capacity(text.len() - (range.end - range.start) + insert.len());
    updated.push_str(text.get(..range.start)?);
    updated.push_str(&insert);
    let caret = updated.len();
    updated.push_str(text.get(range.end..)?);
    Some((updated, caret))
}

/// Ranked unified `@` mentions for `query` from a client's current fleet
/// workspace, listing files under `root` when present.
///
/// # Errors
/// Returns a connection or transport error from file browsing.
pub async fn complete_mention(
    client: &viz_client::WorkspaceClient,
    root: Option<&str>,
    query: &str,
    limit: usize,
) -> Result<Vec<MentionItem>, viz_client::Error> {
    let state = client.snapshot();
    let files = match root.filter(|root| !root.is_empty()) {
        Some(root) => client.browse_files(root, query).await?,
        None => Vec::new(),
    };
    let workspace = &state.workspace;
    let sources = MentionSources {
        files: &files,
        threads: workspace.threads(),
        bots: workspace.bots(),
        harnesses: workspace.harnesses(),
    };
    Ok(rank_mentions(query, &sources, limit))
}

/// Ranks all mention sources together, returning at most `limit` items. Scores
/// are higher-is-better; ties break by label, detail, then insertion text so
/// results are deterministic.
#[must_use]
pub fn rank_mentions(query: &str, sources: &MentionSources<'_>, limit: usize) -> Vec<MentionItem> {
    if limit == 0 {
        return Vec::new();
    }
    let path_ranker = FuzzyRanker::new(query, true);
    let name_ranker = FuzzyRanker::new(query, false);
    let mut items = Vec::new();
    collect_files(&path_ranker, &name_ranker, sources.files, &mut items);
    collect_threads(&name_ranker, sources.threads, &mut items);
    collect_bots(&name_ranker, sources.bots, &mut items);
    collect_models(&path_ranker, &name_ranker, sources.harnesses, &mut items);
    sort_mentions(&mut items);
    items.truncate(limit);
    items
}

struct MatcherScratch {
    plain: Matcher,
    paths: Matcher,
    buffer: Vec<char>,
}

thread_local! {
    static SCRATCH: RefCell<MatcherScratch> = RefCell::new(MatcherScratch {
        plain: Matcher::new(Config::DEFAULT),
        paths: Matcher::new(Config::DEFAULT.match_paths()),
        buffer: Vec::new(),
    });
}

struct FuzzyRanker {
    active: bool,
    match_paths: bool,
    pattern: Pattern,
}

impl FuzzyRanker {
    fn new(query: &str, match_paths: bool) -> Self {
        let trimmed = query.trim();
        Self {
            active: !trimmed.is_empty(),
            match_paths,
            pattern: Pattern::parse(trimmed, CaseMatching::Smart, Normalization::Smart),
        }
    }

    const fn is_empty(&self) -> bool {
        !self.active
    }

    fn score(&self, candidate: &str) -> Option<u32> {
        if !self.active {
            return Some(0);
        }
        SCRATCH.with(|cell| {
            let mut scratch = cell.borrow_mut();
            let MatcherScratch {
                plain,
                paths,
                buffer,
            } = &mut *scratch;
            buffer.clear();
            let haystack = Utf32Str::new(candidate, buffer);
            let matcher = if self.match_paths { paths } else { plain };
            self.pattern.score(haystack, matcher)
        })
    }
}

fn scored(ranker: &FuzzyRanker, candidate: &str, bonus: u32) -> Option<u32> {
    ranker
        .score(candidate)
        .map(|score| score.saturating_add(bonus))
}

fn best_score(candidates: impl IntoIterator<Item = Option<u32>>) -> Option<u32> {
    candidates.into_iter().flatten().max()
}

fn collect_files(
    path_ranker: &FuzzyRanker,
    name_ranker: &FuzzyRanker,
    files: &[FileEntry],
    out: &mut Vec<MentionItem>,
) {
    let empty = name_ranker.is_empty();
    for file in files {
        let label = if file.name.is_empty() {
            file.path.clone()
        } else {
            file.name.clone()
        };
        let score = if empty {
            300
        } else {
            let by_name = scored(name_ranker, &file.name, 20);
            let by_path = path_ranker.score(&file.path);
            let Some(score) = best_score([by_name, by_path]) else {
                continue;
            };
            score
        };
        let is_directory = matches!(file.kind, FileEntryKind::Directory);
        let detail = file
            .path
            .rsplit_once('/')
            .map(|(directory, _)| directory.to_owned())
            .filter(|directory| !directory.is_empty());
        let insert = if is_directory {
            format!("@{}/", file.path)
        } else {
            format!("@{}", file.path)
        };
        out.push(MentionItem {
            kind: MentionKind::File {
                path: file.path.clone(),
                kind: file.kind,
            },
            label,
            detail,
            insert,
            score,
        });
    }
}

fn collect_threads(
    name_ranker: &FuzzyRanker,
    threads: &[ThreadSummary],
    out: &mut Vec<MentionItem>,
) {
    let empty = name_ranker.is_empty();
    for thread in threads {
        if thread.archived || thread.bot.is_some() {
            continue;
        }
        let short_id = short_thread_id(&thread.id);
        let label = if thread.title.trim().is_empty() {
            short_id.clone()
        } else {
            thread.title.trim().to_owned()
        };
        let score = if empty {
            let active = if matches!(
                thread.status,
                ThreadStatus::Working | ThreadStatus::Steering
            ) {
                20
            } else {
                0
            };
            let unread = if thread.unread { 10 } else { 0 };
            200 + active + unread
        } else {
            let by_title = scored(name_ranker, &label, 20);
            let by_id = best_score([
                name_ranker.score(&short_id),
                name_ranker.score(thread.id.as_str()),
            ])
            .map(|score| score.saturating_add(10));
            let Some(score) = best_score([by_title, by_id]) else {
                continue;
            };
            score
        };
        out.push(MentionItem {
            kind: MentionKind::Thread {
                id: thread.id.clone(),
            },
            label,
            detail: Some(short_id),
            insert: format!("@{}", thread.id),
            score,
        });
    }
}

fn collect_bots(name_ranker: &FuzzyRanker, bots: &[BotInfo], out: &mut Vec<MentionItem>) {
    let empty = name_ranker.is_empty();
    for bot in bots {
        let label = if bot.name.trim().is_empty() {
            bot.handle.clone()
        } else {
            bot.name.trim().to_owned()
        };
        let score = if empty {
            150
        } else {
            let by_handle = scored(name_ranker, &bot.handle, 20);
            let by_name = scored(name_ranker, &bot.name, 20);
            let Some(score) = best_score([by_handle, by_name]) else {
                continue;
            };
            score
        };
        out.push(MentionItem {
            kind: MentionKind::Bot {
                handle: bot.handle.clone(),
            },
            label,
            detail: Some(format!("@{}", bot.handle)),
            insert: format!("@{}", bot.handle),
            score,
        });
    }
}

fn collect_models(
    path_ranker: &FuzzyRanker,
    name_ranker: &FuzzyRanker,
    harnesses: &[HarnessInfo],
    out: &mut Vec<MentionItem>,
) {
    for harness in harnesses {
        for option in &harness.options {
            if option.category != Some(OptionCategory::Model) {
                continue;
            }
            let OptionKind::Select { choices, .. } = &option.kind else {
                continue;
            };
            for choice in choices {
                if let Some(item) = model_item(harness, choice, path_ranker, name_ranker) {
                    out.push(item);
                }
            }
        }
    }
}

fn model_item(
    harness: &HarnessInfo,
    choice: &OptionChoice,
    path_ranker: &FuzzyRanker,
    name_ranker: &FuzzyRanker,
) -> Option<MentionItem> {
    let label = if choice.name.trim().is_empty() {
        choice.value.clone()
    } else {
        choice.name.trim().to_owned()
    };
    let score = if name_ranker.is_empty() {
        100
    } else {
        let combined = format!("{}/{}", harness.id, choice.value);
        best_score([
            scored(name_ranker, &choice.name, 20),
            scored(name_ranker, &choice.value, 10),
            path_ranker.score(&combined),
        ])?
    };
    let harness_label = if harness.name.trim().is_empty() {
        harness.id.as_str()
    } else {
        harness.name.trim()
    };
    let detail = Some(format!("{harness_label} · {}", choice.value));
    let insert = format!("@{}", choice.value);
    Some(MentionItem {
        kind: MentionKind::Model {
            harness: harness.id.clone(),
            value: choice.value.clone(),
        },
        label,
        detail,
        insert,
        score,
    })
}

fn sort_mentions(items: &mut [MentionItem]) {
    items.sort_by(|left, right| {
        right
            .score
            .cmp(&left.score)
            .then_with(|| left.label.cmp(&right.label))
            .then_with(|| left.detail.cmp(&right.detail))
            .then_with(|| left.insert.cmp(&right.insert))
    });
}
