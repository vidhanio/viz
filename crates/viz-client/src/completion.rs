//! Pure fuzzy ranking and metadata types for inline `@` files, `$` skills,
//! `^` models & thinking levels, and `&` threads shared across viz clients.

use viz_protocol::{
    CommandSource, ConfigOption, FileSearchMatch, OptionChoice, OptionKind, OptionValue, PromptRef,
    RunStatus, SlashCommand, ThreadId, ThreadStatus, ThreadSummary,
};

use crate::{
    filter::FuzzyRanker,
    options::{OptionRole, choice_group, model_name, provider_name},
    triage::{Attention, Shelf, ThreadTriage as _},
    workspace::WorkspaceReplica,
};

/// Which completion sigil starts the token at the cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionKind {
    /// Leading `/command`.
    Slash,
    /// `@file` mention.
    File,
    /// `$skill` mention.
    Skill,
    /// `^model[:thinking]` mention.
    Model,
    /// `&thread` mention.
    Thread,
}

impl CompletionKind {
    #[must_use]
    pub const fn sigil(self) -> char {
        match self {
            Self::Slash => '/',
            Self::File => '@',
            Self::Skill => '$',
            Self::Model => '^',
            Self::Thread => '&',
        }
    }
}

/// Active completion token at the editor cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionToken<'a> {
    pub trigger: CompletionKind,
    pub range: std::ops::Range<usize>,
    pub query: &'a str,
}

/// Finds the editable token around a UTF-8 caret, using its prefix as the
/// query and its whole word as the replacement range.
#[must_use]
pub fn token_at(text: &str, caret: usize) -> Option<CompletionToken<'_>> {
    let before = text.get(..caret)?;
    let after = text.get(caret..)?;
    let prefix = before.rsplit(char::is_whitespace).next()?;
    let start = before.len() - prefix.len();
    let end = caret + after.find(char::is_whitespace).unwrap_or(after.len());
    let word = &text[start..end];
    let mut chars = prefix.chars();
    let sigil = chars.next()?;
    let trigger = match sigil {
        '/' if !word[1..].contains('/') => CompletionKind::Slash,
        '@' if !word.starts_with("@\"") => CompletionKind::File,
        '$' if !word[1..].starts_with(|ch: char| ch.is_numeric() || is_currency_symbol(ch)) => {
            CompletionKind::Skill
        }
        '^' => CompletionKind::Model,
        '&' => CompletionKind::Thread,
        _ => return None,
    };
    Some(CompletionToken {
        trigger,
        range: start..end,
        query: chars.as_str(),
    })
}

const fn is_currency_symbol(ch: char) -> bool {
    matches!(
        ch,
        '$' | '\u{a2}'..='\u{a5}'
            | '\u{58f}'
            | '\u{60b}'
            | '\u{7fe}'..='\u{7ff}'
            | '\u{9f2}'..='\u{9f3}'
            | '\u{9fb}'
            | '\u{af1}'
            | '\u{bf9}'
            | '\u{e3f}'
            | '\u{17db}'
            | '\u{20a0}'..='\u{20c0}'
            | '\u{a838}'
            | '\u{fdfc}'
            | '\u{fe69}'
            | '\u{ff04}'
            | '\u{ffe0}'..='\u{ffe1}'
            | '\u{ffe5}'..='\u{ffe6}'
            | '\u{11fdd}'..='\u{11fe0}'
            | '\u{1e2ff}'
            | '\u{1ecb0}'
    )
}

/// One selectable reasoning / thinking level offered by a model in `^`
/// completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelThinkingChoice {
    /// Wire value carried in [`PromptRef::Model::thinking`].
    pub value: String,
    /// Short display label (e.g., `Low`, `Medium`, `High`, `Xhigh`).
    pub label: String,
}

/// One selectable harness + model item in `^` completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelEntry {
    /// Owning harness identifier (e.g., `claude`, `codex`).
    pub harness_id: String,
    /// Human-readable harness name (e.g., `Claude Code`, `Codex`).
    pub harness_name: String,
    /// Wire model value.
    pub model_value: String,
    /// Clean display name for the model.
    pub model_label: String,
    /// Optional sub-provider group heading.
    pub group: Option<String>,
    /// Available thinking levels for this model, if any.
    pub thinking_levels: Vec<ModelThinkingChoice>,
    /// Thinking-level index matched by an explicit `:level` query suffix.
    pub matched_thinking: Option<usize>,
    /// Whether this model is currently active in the open thread or draft.
    pub is_current: bool,
    /// Ranking score (higher is better).
    pub score: u32,
}

impl ModelEntry {
    /// Resolves the effective thinking-level index given an explicit UI
    /// override.
    #[must_use]
    pub fn effective_thinking(&self, override_index: Option<usize>) -> Option<usize> {
        let len = self.thinking_levels.len();
        if len == 0 {
            return None;
        }
        override_index
            .or(self.matched_thinking)
            .filter(|&index| index < len)
    }

    /// Builds the typed [`PromptRef::Model`] and display label for this entry.
    #[must_use]
    pub fn prompt_ref(&self, thinking: Option<&ModelThinkingChoice>) -> (PromptRef, String) {
        let label = thinking.map_or_else(
            || self.model_label.clone(),
            |level| format!("{} · {}", self.model_label, level.label),
        );
        let target = PromptRef::Model {
            harness: Some(self.harness_id.clone()),
            model: self.model_value.clone(),
            thinking: thinking.map(|level| level.value.clone()),
        };
        (target, label)
    }
}

/// Target metadata for one `&` thread or delegated child completion row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThreadMentionKind {
    /// Conversation thread in the active environment.
    Thread {
        /// Thread identifier.
        id: ThreadId,
        /// Triage shelf (`Working`, `Active`, `Settled`, `Archived`).
        shelf: Shelf,
        /// Live execution status.
        status: ThreadStatus,
        /// Pending attention marker, if any.
        attention: Option<Attention>,
        /// Harness running this thread.
        harness_id: String,
        /// Optional project display name.
        project: Option<String>,
        /// Last updated Unix timestamp (ms).
        updated_at: i64,
    },
    /// Delegated child tracked by the active environment.
    ChildThread {
        /// Delegated child identifier.
        id: ThreadId,
        /// Current delegated run status.
        status: RunStatus,
        /// Environment where the child runs.
        environment: String,
    },
}

/// One selectable thread or delegated child item in `&` completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadMentionEntry {
    /// Primary display title.
    pub title: String,
    /// Compact prefixed identifier (e.g., `thr_0195a8c0`).
    pub short_id: String,
    /// Kind-specific metadata and identifiers.
    pub kind: ThreadMentionKind,
    /// Ranking score (higher is better).
    pub score: u32,
}

impl ThreadMentionEntry {
    /// Last updated Unix timestamp (ms) used as a recency tie-breaker.
    #[must_use]
    pub const fn updated_at(&self) -> i64 {
        match &self.kind {
            ThreadMentionKind::Thread { updated_at, .. } => *updated_at,
            ThreadMentionKind::ChildThread { .. } => 0,
        }
    }

    /// Builds the typed [`PromptRef`] and display label for this reference.
    #[must_use]
    pub fn prompt_ref(&self) -> (PromptRef, String) {
        let target = match &self.kind {
            ThreadMentionKind::Thread { id, .. } | ThreadMentionKind::ChildThread { id, .. } => {
                PromptRef::Thread { thread: *id }
            }
        };
        (target, self.title.clone())
    }
}

/// One selectable item in `$` skill completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillEntry {
    /// Skill name without `$`.
    pub name: String,
    /// Single-line description.
    pub description: String,
    /// Ranking score (higher is better).
    pub score: u32,
}

/// Borrowed harness catalog input for [`rank_models`].
#[derive(Debug, Clone, Copy)]
pub struct HarnessModels<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub options: &'a [ConfigOption],
    pub own: bool,
}

/// The `:thinking` half of a `^` query.
#[derive(Debug, Clone, Copy)]
struct ThinkingQuery<'a> {
    /// Whether the user typed a `:thinking` suffix, even an empty one.
    requested: bool,
    /// Matches thinking-level labels and values.
    ranker: Option<&'a FuzzyRanker>,
}

/// Splits a `^model[:thinking]` query into `(model_query, thinking_query)`.
#[must_use]
pub fn split_model_query(query: &str) -> (&str, Option<&str>) {
    match query.rsplit_once(':') {
        Some((model_part, thinking_part)) => (model_part.trim(), Some(thinking_part.trim())),
        None => (query, None),
    }
}

/// Scores a named item (`name` + `description`), preferring matches on `name`.
#[must_use]
pub fn score_named_item(ranker: &FuzzyRanker, name: &str, description: &str) -> Option<u32> {
    if ranker.is_empty() {
        return Some(0);
    }
    let name_score = ranker.score(name).map(|score| score.saturating_add(32));
    let desc_score = ranker.score(description);
    match (name_score, desc_score) {
        (Some(name_hit), Some(desc_hit)) => Some(name_hit.max(desc_hit)),
        (Some(score), None) | (None, Some(score)) => Some(score),
        (None, None) => None,
    }
}

/// Display title of a thread summary, falling back to `"Untitled"`.
#[must_use]
pub fn thread_display_title(thread: &ThreadSummary) -> &str {
    let title = thread.title.trim();
    if title.is_empty() { "Untitled" } else { title }
}

/// Ranks `@` file matches against `query` using path-aware fuzzy matching.
#[must_use]
pub fn rank_files(files: &[FileSearchMatch], query: &str) -> Vec<FileSearchMatch> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return files.to_vec();
    }
    let ranker = FuzzyRanker::new(trimmed, true);
    let mut scored: Vec<(u32, &FileSearchMatch)> = files
        .iter()
        .filter_map(|matched| {
            let name = matched
                .path
                .rsplit('/')
                .next()
                .unwrap_or(matched.path.as_str());
            let name_score = ranker.score(name).map(|score| score.saturating_add(24));
            let path_score = ranker.score(&matched.path);
            let score = match (name_score, path_score) {
                (Some(name_hit), Some(path_hit)) => name_hit.max(path_hit),
                (Some(score), None) | (None, Some(score)) => score,
                (None, None) => return None,
            };
            Some((score, matched))
        })
        .collect();
    scored.sort_by(|left, right| {
        right
            .0
            .cmp(&left.0)
            .then_with(|| left.1.path.cmp(&right.1.path))
    });
    scored.into_iter().map(|(_, file)| file.clone()).collect()
}

/// Ranks `$` skills advertised in `commands` against `query`.
#[must_use]
pub fn rank_skills(commands: &[SlashCommand], query: &str) -> Vec<SkillEntry> {
    let ranker = FuzzyRanker::new(query, false);
    let mut out = Vec::new();
    for command in commands {
        if command.source != CommandSource::Skill {
            continue;
        }
        if let Some(score) = score_named_item(&ranker, &command.name, &command.description) {
            out.push(SkillEntry {
                name: command.name.clone(),
                description: command.description.clone(),
                score,
            });
        }
    }
    out.sort_by(|left, right| {
        right
            .score
            .cmp(&left.score)
            .then_with(|| left.name.cmp(&right.name))
    });
    out
}

/// Ranks `^` harness + model + optional thinking-level entries across
/// `harnesses`, capped to `max_results`, paired with the pre-truncation total.
///
/// Supports `^opus`, `^claude/opus`, and `^opus:high` / `^claude/opus:high`.
#[must_use]
pub fn rank_models<'a>(
    harnesses: impl IntoIterator<Item = HarnessModels<'a>>,
    active_model: Option<(&str, &str)>,
    query: &str,
    max_results: usize,
) -> (Vec<ModelEntry>, usize) {
    let trimmed = query.trim();
    let (model_query, thinking_query) = split_model_query(trimmed);
    let model_ranker = FuzzyRanker::new(model_query, false);
    let thinking_ranker = thinking_query
        .filter(|thinking| !thinking.is_empty())
        .map(|thinking| FuzzyRanker::new(thinking, false));
    let thinking = ThinkingQuery {
        requested: thinking_query.is_some(),
        ranker: thinking_ranker.as_ref(),
    };

    let mut out = Vec::new();
    for harness in harnesses {
        harness.collect_models(active_model, &model_ranker, thinking, &mut out);
    }

    if model_ranker.is_empty() {
        out.sort_by(|left, right| {
            right
                .score
                .cmp(&left.score)
                .then_with(|| right.is_current.cmp(&left.is_current))
        });
    } else {
        out.sort_by(|left, right| {
            right
                .score
                .cmp(&left.score)
                .then_with(|| right.is_current.cmp(&left.is_current))
                .then_with(|| left.model_label.cmp(&right.model_label))
                .then_with(|| left.harness_name.cmp(&right.harness_name))
        });
    }
    let total = out.len();
    out.truncate(max_results);
    (out, total)
}

impl HarnessModels<'_> {
    /// Pushes one entry per matching choice of this harness's model option.
    fn collect_models(
        self,
        active_model: Option<(&str, &str)>,
        model_ranker: &FuzzyRanker,
        thinking: ThinkingQuery<'_>,
        out: &mut Vec<ModelEntry>,
    ) {
        let Some(model_option) = self
            .options
            .iter()
            .find(|option| option.role() == OptionRole::Model && option.kind == OptionKind::Select)
        else {
            return;
        };
        let shared_thinking = self
            .options
            .iter()
            .find(|option| {
                option.role() == OptionRole::Thinking && option.kind == OptionKind::Select
            })
            .filter(|option| option.choices.len() > 1);
        let current_harness_model = match &model_option.value {
            OptionValue::Select(value) => Some(value.as_str()),
            OptionValue::Boolean(_) => None,
        };
        let any_per_model_thinking = model_option
            .choices
            .iter()
            .any(|choice| choice.thinking.is_some());

        for choice in &model_option.choices {
            let label = model_name(choice);
            let is_current = active_model.is_some_and(|(harness_id, value)| {
                harness_id == self.id && value == choice.value.as_str()
            });
            let Some(mut score) = self.base_score(choice, label, is_current, model_ranker) else {
                continue;
            };
            let use_shared_thinking =
                current_harness_model == Some(choice.value.as_str()) || !any_per_model_thinking;
            let thinking_levels =
                resolve_thinking_levels(choice, shared_thinking, use_shared_thinking);
            let matched_thinking = if let Some(ranker) = thinking.ranker {
                let Some(index) = best_thinking_match(&thinking_levels, ranker) else {
                    continue;
                };
                Some(index)
            } else {
                None
            };
            if thinking.requested && !thinking_levels.is_empty() {
                let bonus = if model_ranker.is_empty() { 15 } else { 10 };
                score = score.saturating_add(bonus);
            }
            let group = choice_group(choice).map(|group| provider_name(group).into_owned());
            out.push(ModelEntry {
                harness_id: self.id.to_owned(),
                harness_name: self.name.to_owned(),
                model_value: choice.value.clone(),
                model_label: label.to_owned(),
                group,
                thinking_levels,
                matched_thinking,
                is_current,
                score,
            });
        }
    }

    /// The score of one model choice before the thinking-level bonus.
    fn base_score(
        &self,
        choice: &OptionChoice,
        label: &str,
        is_current: bool,
        model_ranker: &FuzzyRanker,
    ) -> Option<u32> {
        if model_ranker.is_empty() {
            let mut rank = 100u32;
            if is_current {
                rank += 40;
            }
            if self.own {
                rank += 20;
            }
            return Some(rank);
        }
        let combined = format!("{}/{label} {} {}", self.id, self.name, choice.value);
        let direct_label = model_ranker
            .score(label)
            .map(|score| score.saturating_add(32));
        let direct_value = model_ranker
            .score(&choice.value)
            .map(|score| score.saturating_add(16));
        let best = direct_label
            .into_iter()
            .chain(direct_value)
            .chain(model_ranker.score(&combined))
            .max()?;
        Some(if is_current {
            best.saturating_add(12)
        } else if self.own {
            best.saturating_add(6)
        } else {
            best
        })
    }
}

fn best_thinking_match(levels: &[ModelThinkingChoice], ranker: &FuzzyRanker) -> Option<usize> {
    levels
        .iter()
        .enumerate()
        .filter_map(|(index, level)| {
            let level_score = ranker
                .score(&level.label)
                .into_iter()
                .chain(ranker.score(&level.value))
                .max()?;
            Some((level_score, index))
        })
        .max_by_key(|&(score, _)| score)
        .map(|(_, index)| index)
}

fn resolve_thinking_levels(
    choice: &OptionChoice,
    shared_thinking: Option<&ConfigOption>,
    use_shared_thinking: bool,
) -> Vec<ModelThinkingChoice> {
    if let Some(dependent) = choice.thinking.as_ref().filter(|dep| dep.choices.len() > 1) {
        return dependent
            .choices
            .iter()
            .map(|level| ModelThinkingChoice {
                value: level.value.clone(),
                label: crate::options::thinking_choice_label(
                    &dependent.name,
                    &level.value,
                    &level.name,
                )
                .into_owned(),
            })
            .collect();
    }
    let Some(shared) = shared_thinking.filter(|_| use_shared_thinking) else {
        return Vec::new();
    };
    shared
        .choices
        .iter()
        .map(|level| ModelThinkingChoice {
            value: level.value.clone(),
            label: crate::options::thinking_choice_label(&shared.name, &level.value, &level.name)
                .into_owned(),
        })
        .collect()
}

/// Ranks `&` references spanning non-archived threads and delegated childs in
/// `workspace`.
#[must_use]
pub fn rank_threads(
    workspace: &WorkspaceReplica,
    current_thread: Option<ThreadId>,
    query: &str,
    max_empty: usize,
) -> Vec<ThreadMentionEntry> {
    let ranker = FuzzyRanker::new(query, false);
    let mut out = Vec::new();

    for thread in workspace.threads() {
        if let Some(entry) = score_thread(thread, workspace, current_thread, &ranker) {
            out.push(entry);
        }
    }
    for child in workspace.delegated() {
        if workspace.summary(child.id).is_none()
            && (!ranker.is_empty() || Some(child.id) != current_thread)
            && let Some(entry) = score_child(child, &ranker)
        {
            out.push(entry);
        }
    }

    out.sort_by(|left, right| {
        right
            .score
            .cmp(&left.score)
            .then_with(|| right.updated_at().cmp(&left.updated_at()))
            .then_with(|| left.title.cmp(&right.title))
    });
    if ranker.is_empty() {
        out.truncate(max_empty);
    }
    out
}

fn score_thread(
    thread: &ThreadSummary,
    workspace: &WorkspaceReplica,
    current_thread: Option<ThreadId>,
    ranker: &FuzzyRanker,
) -> Option<ThreadMentionEntry> {
    if thread.lifecycle.archived {
        return None;
    }
    if ranker.is_empty() && Some(thread.id) == current_thread {
        return None;
    }
    let title = thread_display_title(thread);
    let short_id = thread.id.short();
    let full_id = thread.id.to_string();
    let project = thread
        .project
        .as_deref()
        .and_then(|path| workspace.project(path))
        .map(|project| project.name.clone());

    let score = if ranker.is_empty() {
        let active_boost = u32::from(thread.status == ThreadStatus::Working) * 20
            + u32::from(thread.attention().is_some()) * 15;
        100 + active_boost
    } else {
        let title_score = ranker.score(title).map(|score| score.saturating_add(24));
        let id_score = ranker
            .score(&short_id)
            .into_iter()
            .chain(ranker.score(&full_id))
            .max()
            .map(|score| score.saturating_add(16));
        let project_score = project
            .as_deref()
            .and_then(|name| ranker.score(name))
            .map(|score| score.saturating_add(4));
        let combined_score = project
            .as_deref()
            .and_then(|name| ranker.score(&format!("{title} {name}")));
        title_score
            .into_iter()
            .chain(id_score)
            .chain(project_score)
            .chain(combined_score)
            .max()?
    };

    Some(ThreadMentionEntry {
        title: title.to_owned(),
        short_id,
        kind: ThreadMentionKind::Thread {
            id: thread.id,
            shelf: thread.shelf(),
            status: thread.status,
            attention: thread.attention(),
            harness_id: thread.harness.clone(),
            project,
            updated_at: thread.updated_at,
        },
        score,
    })
}

fn score_child(
    task: &viz_protocol::ChildThread,
    ranker: &FuzzyRanker,
) -> Option<ThreadMentionEntry> {
    let title = if task.title.trim().is_empty() {
        "Delegated child"
    } else {
        task.title.trim()
    };
    let short_id = task.id.short();
    let full_id = task.id.to_string();
    let score = if ranker.is_empty() {
        let active_boost = match task.status {
            RunStatus::Running => 25,
            RunStatus::Queued => 15,
            RunStatus::Completed
            | RunStatus::Failed
            | RunStatus::Interrupted
            | RunStatus::Cancelled => 0,
        };
        100 + active_boost
    } else {
        let title_score = ranker.score(title).map(|score| score.saturating_add(24));
        let id_score = ranker
            .score(&short_id)
            .into_iter()
            .chain(ranker.score(&full_id))
            .max()
            .map(|score| score.saturating_add(16));
        let env_score = ranker
            .score(&format!("{title} {}", task.environment))
            .map(|score| score.saturating_add(4));
        title_score
            .into_iter()
            .chain(id_score)
            .chain(env_score)
            .max()?
    };

    Some(ThreadMentionEntry {
        title: title.to_owned(),
        short_id,
        kind: ThreadMentionKind::ChildThread {
            id: task.id,
            status: task.status,
            environment: task.environment.clone(),
        },
        score,
    })
}
