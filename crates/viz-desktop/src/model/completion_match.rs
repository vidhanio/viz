//! Pure `nucleo-matcher` ranking and filtering for the composer's `/`, `@`,
//! `^`, `&`, `$`, and `#` completion drawers.

use nucleo_matcher::{
    Config, Matcher, Utf32Str,
    pattern::{CaseMatching, Normalization, Pattern},
};
use viz_client::protocol::{
    CommandSource, ConfigOption, FileSearchMatch, GitHubItem, GitHubItemKind, GitHubPullState,
    OptionKind, OptionValue, TaskStatus, ThreadStatus,
};

use super::{
    Model, ModelLevels, OptionRole, choice_group,
    completion::{
        BuiltinCommand, GitHubEntry, ModelEntry, ModelThinkingChoice, SkillEntry, SkillOrigin,
        SlashEntry, ThreadMentionEntry, ThreadMentionKind, available_commands,
    },
    model_menu::rail_harnesses,
    model_name, option_role, picker_scope, provider_name, thread_title,
};

/// Maximum items returned for empty-query `&` thread and task lists.
const MAX_THREAD_MENTIONS: usize = 32;
/// Maximum ranked models rendered in the `^` inline completion list.
const MAX_MODEL_RESULTS: usize = 40;

/// Local single-pass fuzzy ranker backed by `nucleo-matcher`.
///
/// Defers constructing `Matcher` (and its internal DP buffers) until a
/// non-empty query is actually scored.
struct FuzzyRanker {
    matcher: Option<Matcher>,
    pattern: Pattern,
    buf: Vec<char>,
    empty: bool,
}

impl FuzzyRanker {
    fn new(query: &str, match_paths: bool) -> Self {
        let trimmed = query.trim();
        let empty = trimmed.is_empty();
        let matcher = (!empty).then(|| {
            let config = if match_paths {
                Config::DEFAULT.match_paths()
            } else {
                Config::DEFAULT
            };
            Matcher::new(config)
        });
        Self {
            matcher,
            pattern: Pattern::parse(trimmed, CaseMatching::Smart, Normalization::Smart),
            buf: Vec::new(),
            empty,
        }
    }

    const fn is_empty(&self) -> bool {
        self.empty
    }

    fn score(&mut self, candidate: &str) -> Option<u32> {
        let matcher = self.matcher.as_mut()?;
        self.buf.clear();
        let haystack = Utf32Str::new(candidate, &mut self.buf);
        self.pattern.score(haystack, matcher)
    }
}

/// Ranked `/` slash commands (built-in commands at prompt start + ACP harness
/// commands + skills exposed as `/skill:<name>`).
#[must_use]
pub fn matching_commands(model: &Model, query: &str, at_start: bool) -> Vec<SlashEntry> {
    let mut ranker = FuzzyRanker::new(query, false);
    let mut out = Vec::new();
    let harness_commands = available_commands(model);
    if at_start {
        let builtins = [
            (
                "model",
                "Switch response model for this thread",
                BuiltinCommand::Model,
            ),
            (
                "new",
                "Start a new thread in the current project",
                BuiltinCommand::New,
            ),
            (
                "compact",
                "Summarize the conversation and reduce context usage",
                BuiltinCommand::Compact,
            ),
        ];
        for (name, description, builtin) in builtins {
            if let Some(score) = score_named_item(&mut ranker, name, description) {
                let is_harness_compact = builtin == BuiltinCommand::Compact
                    && harness_commands
                        .iter()
                        .any(|cmd| cmd.name.eq_ignore_ascii_case("compact"));
                out.push(SlashEntry {
                    name: name.to_owned(),
                    description: description.to_owned(),
                    hint: None,
                    builtin: (!is_harness_compact).then_some(builtin),
                    score: score.saturating_add(8),
                });
            }
        }
    }
    for command in harness_commands {
        let (display_name, desc) = match command.source {
            CommandSource::Skill => (
                format!("skill:{}", command.name),
                command.description.as_str(),
            ),
            CommandSource::Command | CommandSource::Mcp => {
                (command.name.clone(), command.description.as_str())
            }
        };
        if at_start
            && out
                .iter()
                .any(|existing| existing.name.eq_ignore_ascii_case(&display_name))
        {
            continue;
        }
        if let Some(score) = score_named_item(&mut ranker, &display_name, desc) {
            out.push(SlashEntry {
                name: display_name,
                description: command.description.clone(),
                hint: command.hint.clone(),
                builtin: None,
                score,
            });
        }
    }
    out.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.name.cmp(&b.name)));
    out
}

/// Ranked `$` skills advertised by the active thread or harness.
#[must_use]
pub fn matching_skills(model: &Model, query: &str) -> Vec<SkillEntry> {
    let mut ranker = FuzzyRanker::new(query, false);
    let mut out = Vec::new();
    for command in available_commands(model) {
        if command.source != CommandSource::Skill {
            continue;
        }
        if let Some(score) = score_named_item(&mut ranker, &command.name, &command.description) {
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

/// Ranked `@` workspace files and directories only.
#[must_use]
pub fn matching_files(model: &Model, query: &str) -> Vec<FileSearchMatch> {
    let completion = &model.composer.completion;
    let Some(Ok(files)) = &completion.files else {
        return Vec::new();
    };
    let trimmed = query.trim();
    if trimmed.is_empty() || completion.files_query.as_deref() == Some(query) {
        return files.clone();
    }
    let mut ranker = FuzzyRanker::new(trimmed, true);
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

/// Ranked `^` harness + model + optional thinking-level entries across every
/// configured harness, capped to [`MAX_MODEL_RESULTS`] items.
///
/// Supports `^opus`, `^claude/opus`, and `^opus:high` / `^claude/opus:high`.
#[must_use]
pub fn matching_models(model: &Model, query: &str) -> Vec<ModelEntry> {
    matching_models_counted(model, query).0
}

/// Ranked `^` model entries capped to [`MAX_MODEL_RESULTS`] paired with the
/// total match count prior to truncation.
#[must_use]
pub fn matching_models_counted(model: &Model, query: &str) -> (Vec<ModelEntry>, usize) {
    let trimmed = query.trim();
    let (model_query, thinking_query) = split_model_query(trimmed);
    let mut model_ranker = FuzzyRanker::new(model_query, false);
    let mut thinking_ranker = thinking_query
        .filter(|q| !q.is_empty())
        .map(|q| FuzzyRanker::new(q, false));

    let scope = picker_scope(model);
    let active_harness = scope.map(|s| s.harness);
    let active_model = scope.and_then(|s| s.selected());

    let mut out = Vec::new();
    for harness in rail_harnesses(model.harnesses()) {
        let own = active_harness == Some(harness.id.as_str());
        let options = if own {
            scope.map_or(harness.options.as_slice(), |s| s.options)
        } else {
            harness.options.as_slice()
        };
        collect_harness_models(
            &harness.id,
            &harness.name,
            options,
            own,
            active_model.as_ref(),
            &mut model_ranker,
            thinking_query,
            thinking_ranker.as_mut(),
            &mut out,
        );
    }

    if let Some(scope) = scope
        && !model
            .harnesses()
            .iter()
            .any(|harness| harness.id == scope.harness)
    {
        collect_harness_models(
            scope.harness,
            scope.harness_name(),
            scope.options,
            true,
            active_model.as_ref(),
            &mut model_ranker,
            thinking_query,
            thinking_ranker.as_mut(),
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
    out.truncate(MAX_MODEL_RESULTS);
    (out, total)
}

#[expect(
    clippy::too_many_arguments,
    reason = "single helper collecting models for one harness catalog"
)]
fn collect_harness_models(
    harness_id: &str,
    harness_name: &str,
    options: &[ConfigOption],
    own_harness: bool,
    active_model: Option<&super::ModelRef>,
    model_ranker: &mut FuzzyRanker,
    thinking_query: Option<&str>,
    mut thinking_ranker: Option<&mut FuzzyRanker>,
    out: &mut Vec<ModelEntry>,
) {
    let Some(model_opt) = options
        .iter()
        .find(|opt| option_role(opt) == OptionRole::Model && opt.kind == OptionKind::Select)
    else {
        return;
    };
    let shared_thinking = options
        .iter()
        .find(|opt| option_role(opt) == OptionRole::Thinking && opt.kind == OptionKind::Select)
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
        let is_current =
            active_model.is_some_and(|cur| cur.harness == harness_id && cur.value == choice.value);

        let mut base_score = if model_ranker.is_empty() {
            let mut rank = 100u32;
            if is_current {
                rank += 40;
            }
            if own_harness {
                rank += 20;
            }
            rank
        } else {
            let combined = format!("{harness_id}/{label} {harness_name} {}", choice.value);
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
            } else if own_harness {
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

        let matched_thinking = if let Some(ranker) = thinking_ranker.as_deref_mut() {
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
            harness_id: harness_id.to_owned(),
            harness_name: harness_name.to_owned(),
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
    choice: &viz_client::protocol::OptionChoice,
    shared_thinking: Option<&ConfigOption>,
    is_harness_default_model: bool,
    any_per_model_thinking: bool,
) -> Vec<ModelThinkingChoice> {
    let levels = choice
        .thinking
        .as_ref()
        .filter(|dep| dep.choices.len() > 1)
        .map_or_else(
            || {
                (is_harness_default_model || !any_per_model_thinking)
                    .then_some(shared_thinking)
                    .flatten()
                    .map(ModelLevels::Current)
            },
            |dependent| Some(ModelLevels::Model(dependent)),
        );
    let Some(levels) = levels else {
        return Vec::new();
    };
    levels
        .choices()
        .map(|(value, name)| ModelThinkingChoice {
            value: value.to_owned(),
            label: levels.choice_label(value, name).into_owned(),
        })
        .collect()
}

fn split_model_query(query: &str) -> (&str, Option<&str>) {
    match query.rsplit_once(':') {
        Some((model_part, thinking_part)) => (model_part.trim(), Some(thinking_part.trim())),
        None => (query, None),
    }
}

/// Ranked `&` references spanning non-archived threads and delegated tasks.
#[expect(
    clippy::too_many_lines,
    reason = "single pass collecting and scoring threads and delegated tasks together"
)]
#[must_use]
pub fn matching_threads_and_tasks(model: &Model, query: &str) -> Vec<ThreadMentionEntry> {
    let mut ranker = FuzzyRanker::new(query, false);
    let mut out = Vec::new();

    for thread in model.cache().threads() {
        if thread.lifecycle.archived {
            continue;
        }
        if ranker.is_empty() && Some(thread.id) == model.selection.selected {
            continue;
        }
        let title = thread_title(thread);
        let short_id = thread.id.short();
        let full_id = thread.id.to_string();
        let project = thread
            .project
            .as_deref()
            .and_then(|path| model.cache().project(path))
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
            let Some(best) = title_score
                .into_iter()
                .chain(id_score)
                .chain(project_score)
                .chain(combined_score)
                .max()
            else {
                continue;
            };
            best
        };

        out.push(ThreadMentionEntry {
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
        });
    }

    for task in model.tasks() {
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
                TaskStatus::Queued => 15,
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
            let Some(best) = title_score
                .into_iter()
                .chain(id_score)
                .chain(env_score)
                .max()
            else {
                continue;
            };
            best
        };

        let updated_at = task
            .thread
            .and_then(|id| model.summary(id))
            .map_or(0, |summary| summary.updated_at);
        out.push(ThreadMentionEntry {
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
        });
    }

    out.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| b.updated_at().cmp(&a.updated_at()))
            .then_with(|| a.title.cmp(&b.title))
    });
    if ranker.is_empty() {
        out.truncate(MAX_THREAD_MENTIONS);
    }
    out
}

/// Ranked `#` GitHub pull requests and issues, placing any PR linked to the
/// active thread first.
#[must_use]
pub fn matching_github(model: &Model, query: &str) -> Vec<GitHubEntry> {
    let mut out = Vec::new();
    let trimmed = query.trim().trim_start_matches('#');
    let mut ranker = FuzzyRanker::new(trimmed, false);

    if let Some(pr) = model
        .selection
        .selected
        .and_then(|id| model.summary(id))
        .and_then(|summary| summary.pull_request.as_ref())
    {
        let number_str = pr.number.to_string();
        let matched = ranker.is_empty()
            || ranker.score(&number_str).is_some()
            || ranker.score(&pr.title).is_some();
        if matched {
            let state = if pr.draft {
                "draft"
            } else {
                match pr.state {
                    GitHubPullState::Open => "open",
                    GitHubPullState::Merged => "merged",
                    GitHubPullState::Closed => "closed",
                }
            };
            out.push(GitHubEntry {
                item: GitHubItem {
                    kind: GitHubItemKind::PullRequest,
                    number: pr.number,
                    title: pr.title.clone(),
                    url: pr.url.clone(),
                    state: state.to_owned(),
                },
                linked: true,
            });
        }
    }
    if let Some(Ok(items)) = &model.composer.completion.github {
        for item in items {
            if out.iter().any(|existing| {
                existing.item.number == item.number && existing.item.kind == item.kind
            }) {
                continue;
            }
            out.push(GitHubEntry {
                item: item.clone(),
                linked: false,
            });
        }
    }
    out
}

fn infer_skill_origin(name: &str, description: &str) -> SkillOrigin {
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

fn score_named_item(ranker: &mut FuzzyRanker, name: &str, description: &str) -> Option<u32> {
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
