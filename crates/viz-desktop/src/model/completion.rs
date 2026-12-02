//! Pure inline composer completion types, token parsing, and choice mapping
//! for `@` files, `^` models & thinking levels, `&` threads & tasks, `/`
//! commands and `$` skills.

use std::ops::Range;

pub use viz_client::completion::{ModelEntry, SkillEntry, ThreadMentionEntry, ThreadMentionKind};
use viz_client::protocol::{FileSearchKind, FileSearchMatch, PromptRef, SlashCommand};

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
            let (target, label) = entry.prompt_ref(thinking);
            Some(CompletionChoice::Pill { target, label })
        }
        CompletionKind::Thread => {
            let list = matching_threads_and_tasks(model, &token.query);
            let entry = list.get(index)?;
            let (target, label) = entry.prompt_ref();
            Some(CompletionChoice::Pill { target, label })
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
    let (target, label) = entry.prompt_ref(thinking);
    Some(CompletionChoice::Pill { target, label })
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
