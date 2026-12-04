//! Unified inline completion for `/command`, `@file`, `$skill`,
//! `^model[:thinking]`, and `&thread`/`&task` mentions.
//!
//! Fuzzy ranking and model/thread/task scoring live in
//! [`viz_client::completion`]; this module formats suggestions for the TUI
//! popup and encodes accepted mentions into wire [`Prompt`]s.

use std::ops::Range;

pub use viz_client::completion::ModelThinkingChoice as ThinkingChoice;
use viz_client::{
    completion::{HarnessModels, ThreadMentionKind, rank_models, rank_threads_and_tasks},
    core::DraftAttachment,
    options::OptionRole,
    protocol::{
        ConfigOption, FileSearchKind, FileSearchMatch, Harness, OptionValue, Prompt,
        PromptAttachment, PromptRef, SlashCommand, ThreadId,
    },
    workspace::WorkspaceReplica,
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
    let sources = harnesses.iter().map(|harness| {
        let own = active_harness == Some(harness.id.as_str());
        let options = if own && !active_options.is_empty() {
            active_options
        } else {
            harness.options.as_slice()
        };
        HarnessModels {
            id: &harness.id,
            name: &harness.name,
            options,
            own,
        }
    });
    let active = active_harness.zip(active_model);
    let (entries, _) = rank_models(sources, active, query, MAX_MODELS);
    entries
        .into_iter()
        .map(|entry| {
            let detail = [
                Some(entry.harness_name),
                entry.group,
                entry.is_current.then(|| "current".to_owned()),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ");
            Suggestion {
                label: entry.model_label.clone(),
                detail,
                insert: String::new(),
                action: Action::Model {
                    harness_id: entry.harness_id,
                    model_value: entry.model_value,
                    model_label: entry.model_label,
                },
                thinking_levels: entry.thinking_levels,
                matched_thinking: entry.matched_thinking,
            }
        })
        .collect()
}

/// Builds `&` thread and delegated-task suggestions from the workspace replica.
pub fn match_threads_and_tasks(
    query: &str,
    workspace: Option<&WorkspaceReplica>,
    current_thread: Option<ThreadId>,
) -> Vec<Suggestion> {
    let Some(workspace) = workspace else {
        return Vec::new();
    };
    rank_threads_and_tasks(workspace, current_thread, query, MAX_THREADS)
        .into_iter()
        .map(|entry| {
            let (target, _) = entry.prompt_ref();
            let detail = match &entry.kind {
                ThreadMentionKind::Thread {
                    id,
                    project,
                    harness_id,
                    ..
                } => {
                    let harness_name = workspace
                        .summary(*id)
                        .map_or(harness_id.as_str(), |t| t.harness_name.as_str());
                    [
                        project.clone(),
                        Some(harness_name.to_owned()),
                        Some(entry.short_id),
                    ]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(" · ")
                }
                ThreadMentionKind::Task { environment, .. } => {
                    format!("task · {environment} · {}", entry.short_id)
                }
            };
            Suggestion {
                label: entry.title.clone(),
                detail,
                insert: format!("&{} ", entry.title),
                action: Action::Mention {
                    target,
                    text: entry.title,
                    directory: false,
                },
                thinking_levels: Vec::new(),
                matched_thinking: None,
            }
        })
        .collect()
}

/// Byte ranges of recognized `@`, `$`, `^`, and `&` mentions inside `text`.
///
/// Used to mask mention tokens during live Markdown parsing so underscores or
/// punctuation in paths and identifiers do not trigger inline emphasis.
pub fn mention_ranges(text: &str, mentions: &[Mention]) -> Vec<Range<usize>> {
    if mentions.is_empty() || text.is_empty() {
        return Vec::new();
    }
    let mut ranges = Vec::new();
    let mut offset = 0;
    while let Some(rel) = text[offset..].find(['@', '$', '^', '&']) {
        let start = offset + rel;
        let sigil = text[start..].chars().next().unwrap_or('@');
        let after_start = start + sigil.len_utf8();
        let after = &text[after_start..];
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
            let slash = sigil == '@' && after[mention.text.len()..].starts_with('/');
            let end = after_start + mention.text.len() + usize::from(slash);
            ranges.push(start..end);
            offset = end;
        } else {
            offset = after_start;
        }
    }
    ranges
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

/// Decodes a saved [`Prompt`] into editor text and the mentions that
/// [`encode_prompt`] turns back into the same references.
///
/// Each reference's label gets its sigil in the editor (`@path`, `$skill`,
/// `^model`, `&thread`) so the encoder finds it again. References the editor
/// cannot type (links, environments, attachments, whose bytes stay with the
/// client that attached them) keep only their label: an explicit, visible
/// degradation rather than a silent one.
pub fn decode_prompt(prompt: &Prompt) -> (String, Vec<Mention>) {
    let draft = viz_client::core::codec::decode(prompt);
    let mut text = String::new();
    let mut mentions: Vec<Mention> = Vec::new();
    let mut end = 0;
    let mut pills: Vec<_> = draft.pills.iter().collect();
    pills.sort_by_key(|pill| pill.range.start);
    for pill in pills {
        let (Some(before), Some(label)) = (
            draft.text.get(end..pill.range.start),
            draft.text.get(pill.range.clone()),
        ) else {
            continue;
        };
        text.push_str(before);
        end = pill.range.end;
        let target = &pill.reference.target;
        let sigil = match target {
            PromptRef::File { .. } => '@',
            PromptRef::Skill { .. } => '$',
            PromptRef::Model { .. } => '^',
            PromptRef::Thread { .. } | PromptRef::Task { .. } => '&',
            _ => {
                text.push_str(label);
                continue;
            }
        };
        let name = label.strip_prefix(sigil).unwrap_or(label);
        text.push(sigil);
        text.push_str(name);
        let mention = Mention {
            sigil,
            text: name.to_owned(),
            target: target.clone(),
        };
        if !mentions.contains(&mention) {
            mentions.push(mention);
        }
    }
    text.push_str(draft.text.get(end..).unwrap_or_default());
    (text, mentions)
}

/// Current selected model wire value for a harness from its options or thread.
pub fn active_model_value<'a>(
    options: &'a [ConfigOption],
    override_model: Option<&'a str>,
) -> Option<&'a str> {
    override_model.or_else(|| {
        options
            .iter()
            .find(|opt| opt.role() == OptionRole::Model)
            .and_then(|opt| match &opt.value {
                OptionValue::Select(value) => Some(value.as_str()),
                OptionValue::Boolean(_) => None,
            })
    })
}

#[cfg(test)]
mod tests {
    use viz_client::protocol::{
        DependentChoice, DependentOption, HarnessIcon, Lifecycle, OptionChoice, OptionKind, Shelf,
        Task, TaskStatus, ThreadStatus, ThreadSummary, WorkspaceSnapshot,
    };

    use super::*;

    fn sample_harnesses() -> Vec<Harness> {
        vec![Harness {
            id: "claude".into(),
            name: "Claude Code".into(),
            icon: HarnessIcon::Claude,
            default: true,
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
        let workspace = WorkspaceReplica::from_snapshot(
            1,
            WorkspaceSnapshot {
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
                    status: TaskStatus::Running,
                    reachable: true,
                    result: None,
                    error: None,
                }],
                drafts: Vec::new(),
            },
        );
        let empty = match_threads_and_tasks("", Some(&workspace), Some(t1));
        assert_eq!(empty.len(), 2, "current thread excluded on empty query");
        let filtered = match_threads_and_tasks("auth", Some(&workspace), Some(t1));
        assert_eq!(filtered.len(), 2);
    }

    #[test]
    fn decoded_drafts_encode_back_to_their_references() {
        let thread = viz_client::protocol::ThreadId::from_u128(7);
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
                sigil: '&',
                text: "Fix export".into(),
                target: PromptRef::Thread { thread },
            },
        ];
        let saved = encode_prompt(
            "fix @src/main.rs with $review like &Fix export does",
            &mentions,
            &[],
        );
        let (text, decoded) = decode_prompt(&saved);
        assert_eq!(text, "fix @src/main.rs with $review like &Fix export does");
        let again = encode_prompt(&format!("{text} now"), &decoded, &[]);
        assert_eq!(again.refs, saved.refs);
        assert_eq!(again.text, format!("{} now", saved.text));
    }
}
