//! Pure inline composer completion types, token parsing, and choice mapping
//! for `@` files, `^` models & thinking levels, `&` threads & tasks, `/`
//! commands and `$` skills.

use std::ops::Range;

use viz_client::protocol::{
    Attention, FileSearchKind, FileSearchMatch, PromptRef, Shelf, SlashCommand, TaskId, TaskStatus,
    ThreadId, ThreadStatus,
};

pub use super::completion_match::{
    matching_commands, matching_files, matching_models, matching_models_counted, matching_skills,
    matching_threads_and_tasks,
};
use super::{CompletionKind, CompletionToken, DraftCursor, DraftPill, Model};

/// Built-in client-side slash action executed immediately on acceptance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuiltinCommand {
    /// Open the Model Picker.
    Model,
    /// Start a new thread in the current project.
    New,
    /// Compact or summarize the conversation.
    Compact,
}

/// One selectable item in the `/` slash-command completion panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashEntry {
    /// Command name without the leading `/`.
    pub name: String,
    /// Single-line description shown beside the command name.
    pub description: String,
    /// Optional argument hint.
    pub hint: Option<String>,
    /// Built-in desktop action, if not forwarded directly to the harness.
    pub builtin: Option<BuiltinCommand>,
    /// Ranking score (higher is better).
    pub score: u32,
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

/// One selectable harness + model item in the `^` completion panel.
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
    /// override from
    /// [`super::composer_state::CompletionState::thinking_index`].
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

    /// Formats the accepted `^` pill choice using `thinking_choice`.
    #[must_use]
    pub fn to_choice(&self, thinking_choice: Option<&ModelThinkingChoice>) -> CompletionChoice {
        let label = thinking_choice.map_or_else(
            || format!("^{}", self.model_label),
            |level| format!("^{} · {}", self.model_label, level.label),
        );
        CompletionChoice::Pill {
            target: PromptRef::Model {
                harness: Some(self.harness_id.clone()),
                model: self.model_value.clone(),
                thinking: thinking_choice.map(|level| level.value.clone()),
            },
            label,
        }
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

/// One selectable thread or delegated task item in the `&` completion panel.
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

/// One selectable item in the `$` skill completion panel.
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

/// Unified accepted completion action returned when pressing Enter/Tab or
/// clicking a completion row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompletionChoice {
    /// Execute a built-in slash command immediately.
    Builtin(BuiltinCommand),
    /// Insert plain `/command ` text.
    SlashText(String),
    /// Insert an atomic [`rune::Mark::Pill`] replacing the trigger range.
    Pill {
        /// Typed reference carried in the prompt wire format.
        target: PromptRef,
        /// Visible pill text (e.g., `@main.rs`, `^Opus · High`, `&Fix export`,
        /// or `$review`).
        label: String,
    },
}

/// Parses an active `@`, `^`, `&`, `/`, or `$` completion token at the
/// composer caret.
///
/// No token is offered inside existing atomic pills, inside code
/// ([`DraftCursor::in_code`]), for filesystem paths such as `/usr/local/bin`
/// (a second `/` in the word), or for amounts such as `$100` and `$€`.
/// Accepting completion in any of those turns literal text into a pill or a
/// slash command the user did not mean to send.
#[must_use]
pub fn completion_token_at(
    text: &str,
    cursor: &DraftCursor,
    pills: &[DraftPill],
) -> Option<CompletionToken> {
    if !cursor.focused || cursor.anchor != cursor.focus || cursor.in_code {
        return None;
    }
    if pills
        .iter()
        .any(|pill| cursor.focus > pill.range.start && cursor.focus <= pill.range.end)
    {
        return None;
    }
    let before = text.get(..cursor.focus)?;
    let word = before.rsplit(char::is_whitespace).next()?;
    let start = before.len() - word.len();
    if pills.iter().any(|pill| ranges_overlap(&pill.range, start)) {
        return None;
    }
    let after = text.get(cursor.focus..)?;
    let whitespace_end = cursor.focus + after.find(char::is_whitespace).unwrap_or(after.len());
    let next_pill_start = pills
        .iter()
        .filter(|pill| pill.range.start >= cursor.focus)
        .map(|pill| pill.range.start)
        .min();
    let end = next_pill_start.map_or(whitespace_end, |pill_start| whitespace_end.min(pill_start));
    let mut chars = word.chars();
    let trigger = chars.next()?;
    let query = chars.as_str();
    let kind = match trigger {
        '/' if !query.contains('/') => CompletionKind::Slash,
        '@' if !word.starts_with("@\"") => CompletionKind::File,
        '^' => CompletionKind::Model,
        '&' => CompletionKind::Thread,
        '$' if !query.starts_with(|c: char| c.is_numeric() || is_currency_symbol(c)) => {
            CompletionKind::Skill
        }
        _ => return None,
    };
    Some(CompletionToken {
        kind,
        range: start..end,
        query: query.to_owned(),
    })
}

/// Whether `c` is in Unicode general category `Sc` (currency symbol).
///
/// The desktop has no Unicode property tables in its dependency graph; this
/// list is the complete `Sc` set as of Unicode 15.1.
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

const fn ranges_overlap(pill: &Range<usize>, token_start: usize) -> bool {
    token_start >= pill.start && token_start < pill.end
}

/// Commands advertised by the active thread or draft harness.
#[must_use]
pub fn available_commands(model: &Model) -> &[SlashCommand] {
    if let Some(state) = model.thread_state() {
        return &state.commands;
    }
    model
        .resolve_launch_harness(model.selection.new_thread())
        .map_or(&[], |harness| harness.commands.as_slice())
}

/// Total selectable item count for the active completion token.
#[must_use]
pub fn completion_count(model: &Model, token: &CompletionToken) -> usize {
    match token.kind {
        CompletionKind::Slash => {
            matching_commands(model, &token.query, token.range.start == 0).len()
        }
        CompletionKind::File => matching_files(model, &token.query).len(),
        CompletionKind::Model => matching_models(model, &token.query).len(),
        CompletionKind::Thread => matching_threads_and_tasks(model, &token.query).len(),
        CompletionKind::Skill => matching_skills(model, &token.query).len(),
    }
}

/// Resolves row `index` for `token` into a [`CompletionChoice`], applying any
/// selected thinking level for `^` model rows.
#[must_use]
pub fn completion_choice_at(
    model: &Model,
    token: &CompletionToken,
    index: usize,
) -> Option<CompletionChoice> {
    match token.kind {
        CompletionKind::Slash => {
            let list = matching_commands(model, &token.query, token.range.start == 0);
            let entry = list.get(index)?;
            Some(entry.builtin.map_or_else(
                || CompletionChoice::SlashText(format!("/{}", entry.name)),
                CompletionChoice::Builtin,
            ))
        }
        CompletionKind::File => {
            let list = matching_files(model, &token.query);
            let file = list.get(index)?;
            Some(file_to_choice(file))
        }
        CompletionKind::Model => {
            let list = matching_models(model, &token.query);
            let entry = list.get(index)?;
            let override_index = (index == model.composer.completion.highlighted)
                .then_some(model.composer.completion.thinking_index)
                .flatten();
            let thinking = entry
                .effective_thinking(override_index)
                .and_then(|level| entry.thinking_levels.get(level));
            Some(entry.to_choice(thinking))
        }
        CompletionKind::Thread => {
            let list = matching_threads_and_tasks(model, &token.query);
            let entry = list.get(index)?;
            Some(thread_mention_to_choice(entry))
        }
        CompletionKind::Skill => {
            let list = matching_skills(model, &token.query);
            let entry = list.get(index)?;
            Some(CompletionChoice::Pill {
                target: PromptRef::Skill {
                    name: entry.name.clone(),
                },
                label: format!("${}", entry.name),
            })
        }
    }
}

/// Resolves row `index` for a `^` model completion with an explicit thinking
/// level index (`None` inserts the model without a thinking override).
#[must_use]
pub fn completion_model_choice(
    model: &Model,
    token: &CompletionToken,
    index: usize,
    thinking_index: Option<usize>,
) -> Option<CompletionChoice> {
    if token.kind != CompletionKind::Model {
        return None;
    }
    let list = matching_models(model, &token.query);
    let entry = list.get(index)?;
    let thinking = thinking_index.and_then(|level| entry.thinking_levels.get(level));
    Some(entry.to_choice(thinking))
}

fn file_to_choice(file: &FileSearchMatch) -> CompletionChoice {
    let short = file
        .path
        .rsplit('/')
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or(&file.path);
    CompletionChoice::Pill {
        target: PromptRef::File {
            path: file.path.clone(),
            directory: file.kind == FileSearchKind::Directory,
        },
        label: format!("@{short}"),
    }
}

fn thread_mention_to_choice(entry: &ThreadMentionEntry) -> CompletionChoice {
    let target = match &entry.kind {
        ThreadMentionKind::Thread { id, .. } => PromptRef::Thread { thread: *id },
        ThreadMentionKind::Task { id, .. } => PromptRef::Task { task: *id },
    };
    CompletionChoice::Pill {
        target,
        label: format!("&{}", entry.title),
    }
}
