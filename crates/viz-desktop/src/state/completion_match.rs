//! Thin desktop adapters binding [`Model`] state onto
//! [`viz_client::completion`] ranking for `/`, `@`, `^`, `&`, and `$`
//! completion drawers.

use viz_client::{
    commands::{self, Surface},
    completion::{
        HarnessModels, ModelEntry, SkillEntry, ThreadMentionEntry, rank_files, rank_models,
        rank_skills, rank_threads, score_named_item,
    },
    filter::FuzzyRanker,
    protocol::{CommandSource, FileSearchMatch},
};

use super::{
    Model,
    completion::{SlashEntry, available_commands},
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
    let context = at_start.then(|| super::palette::command_context(model));
    if let Some(cx) = &context {
        for spec in commands::on(Surface::DesktopSlash) {
            let Some(name) = spec.slash else { continue };
            if !spec.id.available(cx) {
                continue;
            }
            if let Some(score) = score_named_item(&ranker, name, spec.description) {
                out.push(SlashEntry {
                    name: name.to_owned(),
                    description: spec.description.to_owned(),
                    hint: spec.args.map(str::to_owned),
                    command: Some(spec.id),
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
        if command.source != CommandSource::Skill
            && context.as_ref().is_some_and(|cx| {
                commands::lookup(&command.name, Surface::DesktopSlash)
                    .is_some_and(|spec| spec.id.available(cx))
            })
        {
            continue;
        }
        if let Some(score) = score_named_item(&ranker, &display_name, desc) {
            out.push(SlashEntry {
                name: display_name,
                description: command.description.clone(),
                hint: command.hint.clone(),
                command: None,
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
    let active_harness = scope.map(|scope| scope.harness);
    let active_model = scope.and_then(|scope| scope.selected());

    let mut sources: Vec<HarnessModels<'_>> = rail_harnesses(model.harnesses())
        .into_iter()
        .map(|harness| {
            let own = active_harness == Some(harness.id.as_str());
            let options = if own {
                scope.map_or(harness.options.as_slice(), |scope| scope.options)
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
pub fn matching_threads(model: &Model, query: &str) -> Vec<ThreadMentionEntry> {
    rank_threads(
        &model.cache().workspace,
        model.selection.selected(),
        query,
        MAX_THREAD_MENTIONS,
    )
}
