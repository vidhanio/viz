//! Unified inline completion for `/command`, `@file`, `$skill`,
//! `^model[:thinking]`, and `&thread`/`&task` mentions.

use std::ops::Range;

use nucleo_matcher::{
    Config, Matcher, Utf32Str,
    pattern::{CaseMatching, Normalization, Pattern},
};
use viz_client::{
    core::DraftAttachment,
    protocol::{
        ConfigOption, FileSearchKind, FileSearchMatch, Harness, OptionKind, OptionValue, Prompt,
        PromptAttachment, PromptRef, SlashCommand, TaskStatus, ThreadId, ThreadStatus,
        WorkspaceSnapshot,
    },
};

use crate::{
    commands::{self, Candidate},
    editor::Trigger,
};

/// Maximum `^model` completion items shown.
const MAX_MODELS: usize = 32;
/// Maximum `&thread`/`&task` completion items shown for an empty query.
const MAX_THREADS: usize = 24;

/// Active completion popup state under the editor.
#[derive(Debug, Clone)]
pub struct Completion {
    pub trigger: Trigger,
    pub range: Range<usize>,
    pub items: Vec<Suggestion>,
    pub selected: usize,
    /// Explicit thinking-level override for the highlighted `^model` row.
    pub thinking: Option<usize>,
}

impl Completion {
    pub fn new(trigger: Trigger, range: Range<usize>, items: Vec<Suggestion>) -> Option<Self> {
        (!items.is_empty()).then_some(Self {
            trigger,
            range,
            items,
            selected: 0,
            thinking: None,
        })
    }

    pub fn up(&mut self) {
        self.selected = self
            .selected
            .checked_sub(1)
            .unwrap_or_else(|| self.items.len().saturating_sub(1));
        self.thinking = None;
    }

    pub fn down(&mut self) {
        self.selected = (self.selected + 1) % self.items.len().max(1);
        self.thinking = None;
    }

    /// Cycles the thinking level of the highlighted `^model` item when present.
    /// Returns `true` if the item has thinking levels to cycle.
    pub fn cycle_thinking(&mut self, delta: isize) -> bool {
        let Some(item) = self.items.get(self.selected) else {
            return false;
        };
        let len = item.thinking_levels.len();
        if len == 0 {
            return false;
        }
        // `None` = default (no explicit level), then 0..len.
        let total = len + 1;
        let current = item.effective_thinking(self.thinking).map_or(0, |i| i + 1);
        let next = (current.cast_signed() + delta).rem_euclid(total.cast_signed());
        self.thinking = usize::try_from(next)
            .ok()
            .and_then(|pos| pos.checked_sub(1));
        true
    }
}

/// One selectable reasoning/thinking level for a `^model` suggestion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThinkingChoice {
    pub value: String,
    pub label: String,
}

/// What accepting a suggestion produces.
#[derive(Debug, Clone)]
pub enum Action {
    Command(Candidate),
    Mention {
        target: PromptRef,
        /// Text placed after the sigil (used for matching on submit).
        text: String,
        directory: bool,
    },
    Model {
        harness_id: String,
        model_value: String,
        model_label: String,
    },
}

/// One row in the completion popup.
#[derive(Debug, Clone)]
pub struct Suggestion {
    pub label: String,
    pub detail: String,
    pub insert: String,
    pub action: Action,
    pub thinking_levels: Vec<ThinkingChoice>,
    pub matched_thinking: Option<usize>,
}

impl Suggestion {
    pub fn effective_thinking(&self, override_index: Option<usize>) -> Option<usize> {
        let len = self.thinking_levels.len();
        if len == 0 {
            return None;
        }
        override_index
            .or(self.matched_thinking)
            .filter(|&index| index < len)
    }

    pub fn command_hint(&self) -> Option<&str> {
        match &self.action {
            Action::Command(candidate) => candidate.hint.as_deref(),
            _ => None,
        }
    }
}

/// A completed reference in the prompt: the text after its sigil and what it
/// points to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mention {
    pub sigil: char,
    pub text: String,
    pub target: PromptRef,
}

/// Builds `/` command suggestions.
pub fn match_commands(query: &str, harness_commands: &[SlashCommand]) -> Vec<Suggestion> {
    commands::complete(query, harness_commands)
        .into_iter()
        .map(|candidate| Suggestion {
            label: candidate.name.clone(),
            detail: candidate.description.clone(),
            insert: String::new(),
            action: Action::Command(candidate),
            thinking_levels: Vec::new(),
            matched_thinking: None,
        })
        .collect()
}

/// Builds `@` file suggestions from server `SearchFiles` results.
pub fn match_files(files: Vec<FileSearchMatch>) -> Vec<Suggestion> {
    files
        .into_iter()
        .map(|file| {
            let directory = file.kind == FileSearchKind::Directory;
            let path = if directory {
                format!("{}/", file.path.trim_end_matches('/'))
            } else {
                file.path
            };
            let clean = path.trim_end_matches('/').to_owned();
            Suggestion {
                label: path.clone(),
                detail: String::new(),
                insert: format!("@{path} "),
                action: Action::Mention {
                    target: PromptRef::File {
                        path: clean.clone(),
                        directory,
                    },
                    text: clean,
                    directory,
                },
                thinking_levels: Vec::new(),
                matched_thinking: None,
            }
        })
        .collect()
}

/// Builds `$` skill suggestions.
pub fn match_skills(query: &str, commands: &[SlashCommand]) -> Vec<Suggestion> {
    commands::skills(query, commands)
        .into_iter()
        .map(|skill| Suggestion {
            label: skill.name.clone(),
            detail: skill.description.clone(),
            insert: format!("${} ", skill.name),
            action: Action::Mention {
                target: PromptRef::Skill {
                    name: skill.name.clone(),
                },
                text: skill.name.clone(),
                directory: false,
            },
            thinking_levels: Vec::new(),
            matched_thinking: None,
        })
        .collect()
}

/// Builds `^model[:thinking]` suggestions across all configured harnesses.
/// Supports `^opus`, `^claude/opus`, `^opus:high`, and `^claude/opus:high`.
pub fn match_models(
    query: &str,
    harnesses: &[Harness],
    active_harness: Option<&str>,
    active_options: &[ConfigOption],
    active_model: Option<&str>,
) -> Vec<Suggestion> {
    let trimmed = query.trim();
    let (model_query, thinking_query) = match trimmed.rsplit_once(':') {
        Some((model_part, thinking_part)) => (model_part.trim(), Some(thinking_part.trim())),
        None => (trimmed, None),
    };
    let ranker = Ranker::new(model_query);
    let thinking_ranker = thinking_query
        .filter(|query| !query.is_empty())
        .map(Ranker::new);

    let mut scored: Vec<(u32, bool, Suggestion)> = Vec::new();
    for harness in harnesses {
        let own = active_harness == Some(harness.id.as_str());
        let options = if own && !active_options.is_empty() {
            active_options
        } else {
            harness.options.as_slice()
        };
        collect_harness_models(
            harness,
            options,
            own,
            active_model,
            &ranker,
            thinking_query.is_some(),
            thinking_ranker.as_ref(),
            &mut scored,
        );
    }

    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.2.label.cmp(&b.2.label))
    });
    scored.truncate(MAX_MODELS);
    scored
        .into_iter()
        .map(|(_, _, suggestion)| suggestion)
        .collect()
}

#[expect(
    clippy::too_many_arguments,
    reason = "single pass scoring one harness's models"
)]
fn collect_harness_models(
    harness: &Harness,
    options: &[ConfigOption],
    own: bool,
    active_model: Option<&str>,
    ranker: &Ranker,
    has_thinking_query: bool,
    thinking_ranker: Option<&Ranker>,
    out: &mut Vec<(u32, bool, Suggestion)>,
) {
    let Some(model_opt) = options
        .iter()
        .find(|opt| opt.category.as_deref() == Some("model") && opt.kind == OptionKind::Select)
    else {
        return;
    };
    let shared_thinking: Vec<ThinkingChoice> = options
        .iter()
        .find(|opt| {
            opt.category.as_deref() == Some("thought_level") && opt.kind == OptionKind::Select
        })
        .map(|opt| {
            opt.choices
                .iter()
                .map(|choice| ThinkingChoice {
                    value: choice.value.clone(),
                    label: choice.name.clone(),
                })
                .collect()
        })
        .unwrap_or_default();

    for choice in &model_opt.choices {
        let levels: Vec<ThinkingChoice> = choice.thinking.as_ref().map_or_else(
            || shared_thinking.clone(),
            |thinking| {
                thinking
                    .choices
                    .iter()
                    .map(|level| ThinkingChoice {
                        value: level.value.clone(),
                        label: level.name.clone(),
                    })
                    .collect()
            },
        );
        let is_current = own && active_model == Some(choice.value.as_str());
        let base_score = if ranker.is_empty() {
            100 + u32::from(own) * 30 + u32::from(is_current) * 20
        } else {
            let Some(score) = [
                ranker.score(&choice.name).map(|s| s.saturating_add(24)),
                ranker.score(&choice.value).map(|s| s.saturating_add(18)),
                ranker
                    .score(&format!("{}/{}", harness.id, choice.name))
                    .map(|s| s.saturating_add(12)),
                ranker
                    .score(&format!("{}/{}", harness.id, choice.value))
                    .map(|s| s.saturating_add(10)),
                ranker.score(&format!("{} {}", harness.name, choice.name)),
            ]
            .into_iter()
            .flatten()
            .max() else {
                continue;
            };
            score + u32::from(own) * 6
        };

        let matched_thinking = if has_thinking_query {
            match match_thinking_level(&levels, thinking_ranker) {
                Some(idx) => Some(idx),
                None => continue,
            }
        } else {
            None
        };

        let detail = [
            Some(harness.name.clone()),
            choice.group.clone(),
            is_current.then(|| "current".to_owned()),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");

        out.push((
            base_score,
            is_current,
            Suggestion {
                label: choice.name.clone(),
                detail,
                insert: String::new(),
                action: Action::Model {
                    harness_id: harness.id.clone(),
                    model_value: choice.value.clone(),
                    model_label: choice.name.clone(),
                },
                thinking_levels: levels,
                matched_thinking,
            },
        ));
    }
}

fn match_thinking_level(levels: &[ThinkingChoice], ranker: Option<&Ranker>) -> Option<usize> {
    if levels.is_empty() {
        return None;
    }
    let Some(ranker) = ranker else {
        return Some(0);
    };
    levels
        .iter()
        .enumerate()
        .filter_map(|(index, level)| {
            let score = ranker
                .score(&level.label)
                .into_iter()
                .chain(ranker.score(&level.value))
                .max()?;
            Some((index, score))
        })
        .max_by_key(|&(_, score)| score)
        .map(|(index, _)| index)
}

/// Builds `&` thread and delegated-task suggestions from the workspace replica.
pub fn match_threads_and_tasks(
    query: &str,
    workspace: Option<&WorkspaceSnapshot>,
    current_thread: Option<ThreadId>,
) -> Vec<Suggestion> {
    let Some(workspace) = workspace else {
        return Vec::new();
    };
    let ranker = Ranker::new(query.trim());
    let mut scored: Vec<(u32, i64, Suggestion)> = Vec::new();

    for thread in &workspace.threads {
        if let Some(entry) = score_thread(thread, workspace, current_thread, &ranker) {
            scored.push(entry);
        }
    }
    for task in &workspace.tasks {
        if let Some(entry) = score_task(task, workspace, &ranker) {
            scored.push(entry);
        }
    }

    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.2.label.cmp(&b.2.label))
    });
    if ranker.is_empty() {
        scored.truncate(MAX_THREADS);
    }
    scored
        .into_iter()
        .map(|(_, _, suggestion)| suggestion)
        .collect()
}

fn score_thread(
    thread: &viz_client::protocol::ThreadSummary,
    workspace: &WorkspaceSnapshot,
    current_thread: Option<ThreadId>,
    ranker: &Ranker,
) -> Option<(u32, i64, Suggestion)> {
    if thread.lifecycle.archived {
        return None;
    }
    if ranker.is_empty() && Some(thread.id) == current_thread {
        return None;
    }
    let title = if thread.title.trim().is_empty() {
        thread.id.short()
    } else {
        thread.title.trim().to_owned()
    };
    let short_id = thread.id.short();
    let full_id = thread.id.to_string();
    let project = thread.project.as_deref().map(|path| {
        workspace
            .projects
            .iter()
            .find(|project| project.path == path)
            .map_or(path, |project| project.name.as_str())
    });
    let score = if ranker.is_empty() {
        100 + u32::from(thread.status == ThreadStatus::Working) * 20
            + u32::from(thread.attention.is_some()) * 15
    } else {
        [
            ranker.score(&title).map(|s| s.saturating_add(24)),
            ranker
                .score(&short_id)
                .into_iter()
                .chain(ranker.score(&full_id))
                .max()
                .map(|s| s.saturating_add(16)),
            project
                .and_then(|name| ranker.score(name))
                .map(|s| s.saturating_add(4)),
            project.and_then(|name| ranker.score(&format!("{title} {name}"))),
        ]
        .into_iter()
        .flatten()
        .max()?
    };
    let detail = [
        project.map(str::to_owned),
        Some(thread.harness_name.clone()),
        Some(short_id),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" · ");
    Some((
        score,
        thread.updated_at,
        Suggestion {
            label: title.clone(),
            detail,
            insert: format!("&{title} "),
            action: Action::Mention {
                target: PromptRef::Thread { thread: thread.id },
                text: title,
                directory: false,
            },
            thinking_levels: Vec::new(),
            matched_thinking: None,
        },
    ))
}

fn score_task(
    task: &viz_client::protocol::Task,
    workspace: &WorkspaceSnapshot,
    ranker: &Ranker,
) -> Option<(u32, i64, Suggestion)> {
    let title = if task.title.trim().is_empty() {
        "Delegated task".to_owned()
    } else {
        task.title.trim().to_owned()
    };
    let short_id = task.id.short();
    let full_id = task.id.to_string();
    let score = if ranker.is_empty() {
        let boost = match task.status {
            TaskStatus::Running => 25,
            TaskStatus::Queued => 15,
            TaskStatus::Completed | TaskStatus::Failed | TaskStatus::Cancelled => 0,
        };
        100 + boost
    } else {
        [
            ranker.score(&title).map(|s| s.saturating_add(24)),
            ranker
                .score(&short_id)
                .into_iter()
                .chain(ranker.score(&full_id))
                .max()
                .map(|s| s.saturating_add(16)),
            ranker
                .score(&format!("{title} {}", task.environment))
                .map(|s| s.saturating_add(4)),
        ]
        .into_iter()
        .flatten()
        .max()?
    };
    let updated_at = task
        .thread
        .and_then(|id| workspace.threads.iter().find(|t| t.id == id))
        .map_or(0, |summary| summary.updated_at);
    let detail = format!("task · {} · {short_id}", task.environment);
    Some((
        score,
        updated_at,
        Suggestion {
            label: title.clone(),
            detail,
            insert: format!("&{title} "),
            action: Action::Mention {
                target: PromptRef::Task { task: task.id },
                text: title,
                directory: false,
            },
            thinking_levels: Vec::new(),
            matched_thinking: None,
        },
    ))
}

/// Encodes `text` into a wire [`Prompt`], turning completed `@file`, `$skill`,
/// `^model`, and `&thread`/`&task` mentions into typed references and appending
/// inline references for any staged/pending attachments.
pub fn encode_prompt(text: &str, mentions: &[Mention], attachments: &[DraftAttachment]) -> Prompt {
    let mut prompt = Prompt::new(String::new());
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find(['@', '$', '^', '&']) {
        let sigil = rest[at..].chars().next().unwrap_or('@');
        let after = &rest[at + sigil.len_utf8()..];
        out.push_str(&rest[..at]);
        let found = mentions
            .iter()
            .filter(|mention| {
                mention.sigil == sigil
                    && after.starts_with(mention.text.as_str())
                    && after[mention.text.len()..]
                        .chars()
                        .next()
                        .is_none_or(|ch| ch.is_whitespace() || (sigil == '@' && ch == '/'))
            })
            .max_by_key(|mention| mention.text.len());
        if let Some(mention) = found {
            let label = match sigil {
                '$' | '^' | '&' => format!("{sigil}{}", mention.text),
                _ => mention.text.clone(),
            };
            out.push_str(&prompt.reference(&label, mention.target.clone()));
            let slash = sigil == '@' && after[mention.text.len()..].starts_with('/');
            rest = &after[mention.text.len() + usize::from(slash)..];
        } else {
            out.push(sigil);
            rest = after;
        }
    }
    out.push_str(rest);
    prompt.text = out;
    for attachment in attachments {
        prompt.append_attachment(PromptAttachment {
            id: attachment.id.to_string(),
            name: attachment.name.clone(),
            mime: attachment.mime.clone(),
        });
    }
    prompt
}

/// Current selected model wire value for a harness from its options or thread.
pub fn active_model_value<'a>(
    options: &'a [ConfigOption],
    override_model: Option<&'a str>,
) -> Option<&'a str> {
    override_model.or_else(|| {
        options
            .iter()
            .find(|opt| opt.category.as_deref() == Some("model"))
            .and_then(|opt| match &opt.value {
                OptionValue::Select(value) => Some(value.as_str()),
                OptionValue::Boolean(_) => None,
            })
    })
}

struct Ranker {
    pattern: Pattern,
    empty: bool,
}

impl Ranker {
    fn new(query: &str) -> Self {
        Self {
            pattern: Pattern::parse(query, CaseMatching::Smart, Normalization::Smart),
            empty: query.is_empty(),
        }
    }

    const fn is_empty(&self) -> bool {
        self.empty
    }

    fn score(&self, haystack: &str) -> Option<u32> {
        let mut matcher = Matcher::new(Config::DEFAULT);
        let mut buffer = Vec::new();
        self.pattern
            .score(Utf32Str::new(haystack, &mut buffer), &mut matcher)
    }
}

#[cfg(test)]
mod tests {
    use viz_client::protocol::{
        DependentChoice, DependentOption, HarnessIcon, HarnessStatus, Lifecycle, OptionChoice,
        Shelf, Task, ThreadSummary,
    };

    use super::*;

    fn sample_harnesses() -> Vec<Harness> {
        vec![Harness {
            id: "claude".into(),
            name: "Claude Code".into(),
            icon: HarnessIcon::Claude,
            default: true,
            status: HarnessStatus::Ready,
            checked_at: None,
            options: vec![ConfigOption {
                id: "model".into(),
                name: "Model".into(),
                description: None,
                category: Some("model".into()),
                kind: OptionKind::Select,
                value: OptionValue::Select("opus".into()),
                choices: vec![
                    OptionChoice {
                        value: "opus".into(),
                        name: "Opus 4.5".into(),
                        description: None,
                        group: None,
                        thinking: Some(DependentOption {
                            id: "effort".into(),
                            name: "Effort".into(),
                            description: None,
                            value: OptionValue::Select("medium".into()),
                            choices: vec![
                                DependentChoice {
                                    value: "low".into(),
                                    name: "Low".into(),
                                    description: None,
                                },
                                DependentChoice {
                                    value: "high".into(),
                                    name: "High".into(),
                                    description: None,
                                },
                            ],
                        }),
                    },
                    OptionChoice {
                        value: "sonnet".into(),
                        name: "Sonnet 4.5".into(),
                        description: None,
                        group: None,
                        thinking: None,
                    },
                ],
            }],
            commands: Vec::new(),
        }]
    }

    #[test]
    fn matches_models_with_harness_prefix_and_thinking_suffix() {
        let harnesses = sample_harnesses();
        let items = match_models(
            "claude/opus:hi",
            &harnesses,
            Some("claude"),
            &[],
            Some("opus"),
        );
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].label, "Opus 4.5");
        assert_eq!(items[0].matched_thinking, Some(1));
        assert_eq!(items[0].thinking_levels[1].value, "high");
    }

    #[test]
    fn encodes_all_four_mention_sigils_and_attachments() {
        let thread = ThreadId::from_u128(42);
        let mentions = vec![
            Mention {
                sigil: '@',
                text: "src/main.rs".into(),
                target: PromptRef::File {
                    path: "src/main.rs".into(),
                    directory: false,
                },
            },
            Mention {
                sigil: '$',
                text: "review".into(),
                target: PromptRef::Skill {
                    name: "review".into(),
                },
            },
            Mention {
                sigil: '^',
                text: "Opus 4.5 · High".into(),
                target: PromptRef::Model {
                    harness: Some("claude".into()),
                    model: "opus".into(),
                    thinking: Some("high".into()),
                },
            },
            Mention {
                sigil: '&',
                text: "Fix login".into(),
                target: PromptRef::Thread { thread },
            },
        ];
        let attachment = DraftAttachment {
            id: viz_client::core::RefId::new(),
            name: "shot.png".into(),
            mime: "image/png".into(),
            bytes: bytes::Bytes::from_static(b"png"),
        };
        let prompt = encode_prompt(
            "ask ^Opus 4.5 · High to $review @src/main.rs like &Fix login please",
            &mentions,
            &[attachment],
        );
        assert_eq!(prompt.refs.len(), 5);
        assert!(matches!(prompt.refs[0], PromptRef::Model { .. }));
        assert!(matches!(prompt.refs[1], PromptRef::Skill { .. }));
        assert!(matches!(prompt.refs[2], PromptRef::File { .. }));
        assert!(matches!(prompt.refs[3], PromptRef::Thread { thread: t } if t == thread));
        assert!(matches!(prompt.refs[4], PromptRef::Attachment { .. }));
    }

    #[test]
    fn matches_threads_and_tasks() {
        let t1 = ThreadId::from_u128(1);
        let t2 = ThreadId::from_u128(2);
        let task_id = viz_client::protocol::TaskId::from_u128(9);
        let workspace = WorkspaceSnapshot {
            projects: Vec::new(),
            threads: vec![
                ThreadSummary {
                    id: t1,
                    title: "Current".into(),
                    harness: "claude".into(),
                    harness_name: "Claude".into(),
                    model: None,
                    thinking: None,
                    project: None,
                    worktree: None,
                    parent: None,
                    parent_environment: None,
                    status: ThreadStatus::Idle,
                    shelf: Shelf::Active,
                    attention: None,
                    waiting_on: 0,
                    lifecycle: Lifecycle::default(),
                    last_input_at: None,
                    updated_at: 10,
                },
                ThreadSummary {
                    id: t2,
                    title: "Fix auth".into(),
                    harness: "claude".into(),
                    harness_name: "Claude".into(),
                    model: None,
                    thinking: None,
                    project: None,
                    worktree: None,
                    parent: None,
                    parent_environment: None,
                    status: ThreadStatus::Working,
                    shelf: Shelf::Working,
                    attention: None,
                    waiting_on: 0,
                    lifecycle: Lifecycle::default(),
                    last_input_at: None,
                    updated_at: 20,
                },
            ],
            tasks: vec![Task {
                id: task_id,
                parent: t1,
                title: "Audit auth".into(),
                environment: "local".into(),
                thread: Some(t2),
                run: None,
                status: TaskStatus::Running,
                reachable: true,
                result: None,
                error: None,
            }],
            drafts: Vec::new(),
        };
        let empty = match_threads_and_tasks("", Some(&workspace), Some(t1));
        assert_eq!(empty.len(), 2, "current thread excluded on empty query");
        let filtered = match_threads_and_tasks("auth", Some(&workspace), Some(t1));
        assert_eq!(filtered.len(), 2);
    }
}
