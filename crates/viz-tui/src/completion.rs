use std::ops::Range;

pub use viz_client::completion::ModelThinkingChoice as ThinkingChoice;
use viz_client::{
    completion::{HarnessModels, ThreadMentionKind, rank_models, rank_threads},
    options::OptionRole,
    protocol::{
        ConfigOption, FileSearchKind, FileSearchMatch, Harness, OptionValue, PromptRef,
        SlashCommand, ThreadId,
    },
    workspace::WorkspaceReplica,
};

use crate::{
    commands::{self, Candidate},
    editor::Trigger,
};

const MAX_MODELS: usize = 32;
const MAX_THREADS: usize = 24;

#[derive(Debug, Clone)]
pub struct Completion {
    pub trigger: Trigger,
    pub range: Range<usize>,
    pub items: Vec<Suggestion>,
    pub selected: usize,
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

    pub fn cycle_thinking(&mut self, delta: isize) -> bool {
        let Some(item) = self.items.get(self.selected) else {
            return false;
        };
        let len = item.thinking_levels.len();
        if len == 0 {
            return false;
        }
        let total = len + 1;
        let current = item.effective_thinking(self.thinking).map_or(0, |i| i + 1);
        let next = (current.cast_signed() + delta).rem_euclid(total.cast_signed());
        self.thinking = usize::try_from(next)
            .ok()
            .and_then(|pos| pos.checked_sub(1));
        true
    }
}

#[derive(Debug, Clone)]
pub enum Action {
    Command(Candidate),
    Mention {
        target: PromptRef,
        label: String,
        directory: bool,
    },
    Model {
        harness_id: String,
        model_value: String,
        model_label: String,
    },
}

#[derive(Debug, Clone)]
pub struct Suggestion {
    pub label: String,
    pub detail: String,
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
        if let Action::Command(candidate) = &self.action {
            candidate.hint.as_deref()
        } else {
            None
        }
    }
}

pub fn match_commands(query: &str, harness_commands: &[SlashCommand]) -> Vec<Suggestion> {
    commands::complete(query, harness_commands)
        .into_iter()
        .map(|candidate| Suggestion {
            label: candidate.name.clone(),
            detail: candidate.description.clone(),
            action: Action::Command(candidate),
            thinking_levels: Vec::new(),
            matched_thinking: None,
        })
        .collect()
}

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
                action: Action::Mention {
                    target: PromptRef::File {
                        path: clean,
                        directory,
                    },
                    label: path,
                    directory,
                },
                thinking_levels: Vec::new(),
                matched_thinking: None,
            }
        })
        .collect()
}

pub fn match_skills(query: &str, commands: &[SlashCommand]) -> Vec<Suggestion> {
    commands::skills(query, commands)
        .into_iter()
        .map(|skill| Suggestion {
            label: skill.name.clone(),
            detail: skill.description.clone(),
            action: Action::Mention {
                target: PromptRef::Skill {
                    name: skill.name.clone(),
                },
                label: skill.name.clone(),
                directory: false,
            },
            thinking_levels: Vec::new(),
            matched_thinking: None,
        })
        .collect()
}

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

pub fn match_threads(
    query: &str,
    workspace: Option<&WorkspaceReplica>,
    current_thread: Option<ThreadId>,
) -> Vec<Suggestion> {
    let Some(workspace) = workspace else {
        return Vec::new();
    };
    rank_threads(workspace, current_thread, query, MAX_THREADS)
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
                        .map_or(harness_id.as_str(), |thread| thread.harness_name.as_str());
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
                ThreadMentionKind::ChildThread { environment, .. } => {
                    format!("subagent · {environment} · {}", entry.short_id)
                }
            };
            Suggestion {
                label: entry.title.clone(),
                detail,
                action: Action::Mention {
                    target,
                    label: entry.title,
                    directory: false,
                },
                thinking_levels: Vec::new(),
                matched_thinking: None,
            }
        })
        .collect()
}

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
