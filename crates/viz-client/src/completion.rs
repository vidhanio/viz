//! Pure fuzzy ranking and metadata types for inline `@` files, `$` skills,
//! `^` models & thinking levels, and `&` threads & tasks shared across viz
//! clients.

use viz_protocol::{
    Attention, CommandSource, ConfigOption, FileSearchMatch, OptionChoice, OptionKind, OptionValue,
    PromptRef, Shelf, SlashCommand, TaskId, TaskStatus, ThreadId, ThreadStatus, ThreadSummary,
};

use crate::{
    filter::FuzzyRanker,
    options::{OptionRole, choice_group, model_name, provider_name},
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
    /// `&thread` or `&task` mention.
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

const fn is_currency_symbol(c: char) -> bool {
    matches!(
        c,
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
            || format!("^{}", self.model_label),
            |level| format!("^{} · {}", self.model_label, level.label),
        );
        let target = PromptRef::Model {
            harness: Some(self.harness_id.clone()),
            model: self.model_value.clone(),
            thinking: thinking.map(|level| level.value.clone()),
        };
        (target, label)
    }
}

/// Target metadata for one `&` thread or delegated task completion row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThreadMentionKind {
    /// Conversation thread in the active environment.
    Thread {
        /// Thread identifier.
        id: ThreadId,
        /// Triage shelf (`Working`, `Inbox`, `Snoozed`, `Settled`).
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
    /// Delegated task tracked by the active environment.
    Task {
        /// Delegated task identifier.
        id: TaskId,
        /// Current task lifecycle status.
        status: TaskStatus,
        /// Environment where the task runs.
        environment: String,
        /// Child thread opened for the task, if any.
        thread: Option<ThreadId>,
        /// Last updated Unix timestamp (ms).
        updated_at: i64,
    },
}

/// One selectable thread or delegated task item in `&` completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadMentionEntry {
    /// Primary display title.
    pub title: String,
    /// Compact prefixed identifier (e.g., `thr_0195a8c0` or `tsk_0195a8c0`).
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
            ThreadMentionKind::Thread { updated_at, .. }
            | ThreadMentionKind::Task { updated_at, .. } => *updated_at,
        }
    }

    /// Builds the typed [`PromptRef`] and display label for this reference.
    #[must_use]
    pub fn prompt_ref(&self) -> (PromptRef, String) {
        let target = match &self.kind {
            ThreadMentionKind::Thread { id, .. } => PromptRef::Thread { thread: *id },
            ThreadMentionKind::Task { id, .. } => PromptRef::Task { task: *id },
        };
        (target, format!("&{}", self.title))
    }
}

/// Source badge displayed on `$` skill rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillOrigin {
    /// Repository skill.
    Repo,
    /// Project skill.
    Project,
    /// Personal / user skill.
    Personal,
    /// System skill.
    System,
    /// ACP provider / harness skill.
    Provider,
}

impl SkillOrigin {
    /// Short badge text rendered on the trailing edge of a `$` skill row.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Repo => "Repo",
            Self::Project => "Project",
            Self::Personal => "Personal",
            Self::System => "System",
            Self::Provider => "Provider",
        }
    }
}

/// One selectable item in `$` skill completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillEntry {
    /// Skill name without `$`.
    pub name: String,
    /// Single-line description.
    pub description: String,
    /// Source badge label.
    pub origin: SkillOrigin,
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
    let name_score = ranker.score(name).map(|s| s.saturating_add(32));
    let desc_score = ranker.score(description);
    match (name_score, desc_score) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(s), None) | (None, Some(s)) => Some(s),
        (None, None) => None,
    }
}

/// Infers a [`SkillOrigin`] badge from a skill's name and description.
#[must_use]
pub fn infer_skill_origin(name: &str, description: &str) -> SkillOrigin {
    let lower_desc = description.to_ascii_lowercase();
    let lower_name = name.to_ascii_lowercase();
    if lower_desc.contains("repo") || lower_name.starts_with("repo:") {
        SkillOrigin::Repo
    } else if lower_desc.contains("project") || lower_name.starts_with("project:") {
        SkillOrigin::Project
    } else if lower_desc.contains("personal") || lower_desc.contains("user") {
        SkillOrigin::Personal
    } else if lower_desc.contains("system") {
        SkillOrigin::System
    } else {
        SkillOrigin::Provider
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
            let name_score = ranker.score(name).map(|s| s.saturating_add(24));
            let path_score = ranker.score(&matched.path);
            let score = match (name_score, path_score) {
                (Some(a), Some(b)) => a.max(b),
                (Some(s), None) | (None, Some(s)) => s,
                (None, None) => return None,
            };
            Some((score, matched))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.path.cmp(&b.1.path)));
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
                origin: infer_skill_origin(&command.name, &command.description),
                score,
            });
        }
    }
    out.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.name.cmp(&b.name)));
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
        .filter(|q| !q.is_empty())
        .map(|q| FuzzyRanker::new(q, false));

    let mut out = Vec::new();
    for harness in harnesses {
        collect_harness_models(
            harness,
            active_model,
            &model_ranker,
            thinking_query,
            thinking_ranker.as_ref(),
            &mut out,
        );
    }

    if model_ranker.is_empty() {
        out.sort_by(|a, b| {
            b.score
                .cmp(&a.score)
                .then_with(|| b.is_current.cmp(&a.is_current))
        });
    } else {
        out.sort_by(|a, b| {
            b.score
                .cmp(&a.score)
                .then_with(|| b.is_current.cmp(&a.is_current))
                .then_with(|| a.model_label.cmp(&b.model_label))
                .then_with(|| a.harness_name.cmp(&b.harness_name))
        });
    }
    let total = out.len();
    out.truncate(max_results);
    (out, total)
}

fn collect_harness_models(
    harness: HarnessModels<'_>,
    active_model: Option<(&str, &str)>,
    model_ranker: &FuzzyRanker,
    thinking_query: Option<&str>,
    thinking_ranker: Option<&FuzzyRanker>,
    out: &mut Vec<ModelEntry>,
) {
    let Some(model_opt) = harness
        .options
        .iter()
        .find(|opt| opt.role() == OptionRole::Model && opt.kind == OptionKind::Select)
    else {
        return;
    };
    let shared_thinking = harness
        .options
        .iter()
        .find(|opt| opt.role() == OptionRole::Thinking && opt.kind == OptionKind::Select)
        .filter(|opt| opt.choices.len() > 1);
    let current_harness_model = match &model_opt.value {
        OptionValue::Select(value) => Some(value.as_str()),
        OptionValue::Boolean(_) => None,
    };
    let any_per_model_thinking = model_opt
        .choices
        .iter()
        .any(|choice| choice.thinking.is_some());

    for choice in &model_opt.choices {
        let label = model_name(choice);
        let is_current = active_model
            .is_some_and(|(h, value)| h == harness.id && value == choice.value.as_str());

        let mut base_score = if model_ranker.is_empty() {
            let mut rank = 100u32;
            if is_current {
                rank += 40;
            }
            if harness.own {
                rank += 20;
            }
            rank
        } else {
            let combined = format!("{}/{label} {} {}", harness.id, harness.name, choice.value);
            let direct_label = model_ranker.score(label).map(|s| s.saturating_add(32));
            let direct_value = model_ranker
                .score(&choice.value)
                .map(|s| s.saturating_add(16));
            let full_score = model_ranker.score(&combined);
            let Some(mut best) = direct_label
                .into_iter()
                .chain(direct_value)
                .chain(full_score)
                .max()
            else {
                continue;
            };
            if is_current {
                best = best.saturating_add(12);
            } else if harness.own {
                best = best.saturating_add(6);
            }
            best
        };

        let thinking_levels = resolve_thinking_levels(
            choice,
            shared_thinking,
            current_harness_model == Some(choice.value.as_str()),
            any_per_model_thinking,
        );

        let matched_thinking = if let Some(ranker) = thinking_ranker {
            let best = thinking_levels
                .iter()
                .enumerate()
                .filter_map(|(idx, level)| {
                    let s = ranker
                        .score(&level.label)
                        .into_iter()
                        .chain(ranker.score(&level.value))
                        .max()?;
                    Some((s, idx))
                })
                .max_by_key(|&(score, _)| score);
            match best {
                Some((_, idx)) => Some(idx),
                None => continue,
            }
        } else {
            None
        };

        if thinking_query.is_some() && !thinking_levels.is_empty() {
            let bonus = if model_ranker.is_empty() { 15 } else { 10 };
            base_score = base_score.saturating_add(bonus);
        }

        let group = choice_group(choice).map(|g| provider_name(g).into_owned());
        out.push(ModelEntry {
            harness_id: harness.id.to_owned(),
            harness_name: harness.name.to_owned(),
            model_value: choice.value.clone(),
            model_label: label.to_owned(),
            group,
            thinking_levels,
            matched_thinking,
            is_current,
            score: base_score,
        });
    }
}

fn resolve_thinking_levels(
    choice: &OptionChoice,
    shared_thinking: Option<&ConfigOption>,
    is_harness_default_model: bool,
    any_per_model_thinking: bool,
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
    let Some(shared) = (is_harness_default_model || !any_per_model_thinking)
        .then_some(shared_thinking)
        .flatten()
    else {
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

/// Ranks `&` references spanning non-archived threads and delegated tasks in
/// `workspace`.
#[must_use]
pub fn rank_threads_and_tasks(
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
    for task in workspace.tasks() {
        if let Some(entry) = score_task(task, workspace, &ranker) {
            out.push(entry);
        }
    }

    out.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| b.updated_at().cmp(&a.updated_at()))
            .then_with(|| a.title.cmp(&b.title))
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
        .map(|p| p.name.clone());

    let score = if ranker.is_empty() {
        let active_boost = u32::from(thread.status == ThreadStatus::Working) * 20
            + u32::from(thread.attention.is_some()) * 15;
        100 + active_boost
    } else {
        let title_score = ranker.score(title).map(|s| s.saturating_add(24));
        let id_score = ranker
            .score(&short_id)
            .into_iter()
            .chain(ranker.score(&full_id))
            .max()
            .map(|s| s.saturating_add(16));
        let project_score = project
            .as_deref()
            .and_then(|name| ranker.score(name))
            .map(|s| s.saturating_add(4));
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
            shelf: thread.shelf,
            status: thread.status,
            attention: thread.attention,
            harness_id: thread.harness.clone(),
            project,
            updated_at: thread.updated_at,
        },
        score,
    })
}

fn score_task(
    task: &viz_protocol::Task,
    workspace: &WorkspaceReplica,
    ranker: &FuzzyRanker,
) -> Option<ThreadMentionEntry> {
    let title = if task.title.trim().is_empty() {
        "Delegated task"
    } else {
        task.title.trim()
    };
    let short_id = task.id.short();
    let full_id = task.id.to_string();
    let score = if ranker.is_empty() {
        let active_boost = match task.status {
            TaskStatus::Running => 25,
            TaskStatus::Pending => 15,
            TaskStatus::Completed | TaskStatus::Failed | TaskStatus::Cancelled => 0,
        };
        100 + active_boost
    } else {
        let title_score = ranker.score(title).map(|s| s.saturating_add(24));
        let id_score = ranker
            .score(&short_id)
            .into_iter()
            .chain(ranker.score(&full_id))
            .max()
            .map(|s| s.saturating_add(16));
        let env_score = ranker
            .score(&format!("{title} {}", task.environment))
            .map(|s| s.saturating_add(4));
        title_score
            .into_iter()
            .chain(id_score)
            .chain(env_score)
            .max()?
    };

    let updated_at = task
        .thread
        .and_then(|id| workspace.summary(id))
        .map_or(0, |summary| summary.updated_at);
    Some(ThreadMentionEntry {
        title: title.to_owned(),
        short_id,
        kind: ThreadMentionKind::Task {
            id: task.id,
            status: task.status,
            environment: task.environment.clone(),
            thread: task.thread,
            updated_at,
        },
        score,
    })
}
