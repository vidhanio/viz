//! Thin desktop adapters binding [`Model`] state onto
//! [`viz_client::completion`] ranking for `/`, `@`, `^`, `&`, and `$`
//! completion drawers.

use viz_client::{
    completion::{
        HarnessModels, ModelEntry, SkillEntry, ThreadMentionEntry, rank_files, rank_models,
        rank_skills, rank_threads_and_tasks, score_named_item,
    },
    filter::FuzzyRanker,
    protocol::{CommandSource, FileSearchMatch},
};

use super::{
    Model,
    completion::{BuiltinCommand, SlashEntry, available_commands},
    model_menu::rail_harnesses,
    picker_scope,
};

/// Maximum items returned for empty-query `&` thread and task lists.
const MAX_THREAD_MENTIONS: usize = 32;
/// Maximum ranked models rendered in the `^` inline completion list.
const MAX_MODEL_RESULTS: usize = 40;

/// Ranked `/` slash commands (built-in commands at prompt start + ACP harness
/// commands + skills exposed as `/skill:<name>`).
#[must_use]
pub fn matching_commands(model: &Model, query: &str, at_start: bool) -> Vec<SlashEntry> {
    let ranker = FuzzyRanker::new(query, false);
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
            if builtin == BuiltinCommand::Model && super::picker_scope(model).is_none() {
                continue;
            }
            if let Some(score) = score_named_item(&ranker, name, description) {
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
        if let Some(score) = score_named_item(&ranker, &display_name, desc) {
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
    rank_skills(available_commands(model), query)
}

/// Ranked `@` workspace files and directories only.
#[must_use]
pub fn matching_files(model: &Model, query: &str) -> Vec<FileSearchMatch> {
    let completion = &model.composer.completion;
    let Some(Ok(files)) = &completion.files else {
        return Vec::new();
    };
    if completion.files_query.as_deref() == Some(query) {
        return files.clone();
    }
    rank_files(files, query)
}

/// Ranked `^` harness + model + optional thinking-level entries across every
/// configured harness, capped to [`MAX_MODEL_RESULTS`] items.
#[must_use]
pub fn matching_models(model: &Model, query: &str) -> Vec<ModelEntry> {
    matching_models_counted(model, query).0
}

/// Ranked `^` model entries capped to [`MAX_MODEL_RESULTS`] paired with the
/// total match count prior to truncation.
#[must_use]
pub fn matching_models_counted(model: &Model, query: &str) -> (Vec<ModelEntry>, usize) {
    let scope = picker_scope(model);
    let active_harness = scope.map(|s| s.harness);
    let active_model = scope.and_then(|s| s.selected());

    let mut sources: Vec<HarnessModels<'_>> = rail_harnesses(model.harnesses())
        .into_iter()
        .map(|harness| {
            let own = active_harness == Some(harness.id.as_str());
            let options = if own {
                scope.map_or(harness.options.as_slice(), |s| s.options)
            } else {
                harness.options.as_slice()
            };
            HarnessModels {
                id: &harness.id,
                name: &harness.name,
                options,
                own,
            }
        })
        .collect();

    if let Some(scope) = scope
        && !model
            .harnesses()
            .iter()
            .any(|harness| harness.id == scope.harness)
    {
        sources.push(HarnessModels {
            id: scope.harness,
            name: scope.harness_name(),
            options: scope.options,
            own: true,
        });
    }

    let active = active_model
        .as_ref()
        .map(|cur| (cur.harness.as_str(), cur.value.as_str()));
    rank_models(sources, active, query, MAX_MODEL_RESULTS)
}

/// Ranked `&` references spanning non-archived threads and delegated tasks.
#[must_use]
pub fn matching_threads_and_tasks(model: &Model, query: &str) -> Vec<ThreadMentionEntry> {
    rank_threads_and_tasks(
        &model.cache().workspace,
        model.selection.selected(),
        query,
        MAX_THREAD_MENTIONS,
    )
}
