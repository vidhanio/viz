//! Pure command-palette filtering and result-row derivations.

use std::cmp::Reverse;

use viz_client::{
    commands::{self, CommandContext, CommandId, Surface},
    protocol::{Project, SearchHit, ThreadSummary},
};

use super::{Model, PaletteChoice, filter::FuzzyRanker, thread_title};

const RECENT_LIMIT: usize = 12;
const CHAT_LIMIT: usize = 24;

/// What the client reports to [`CommandId::available`].
#[must_use]
pub fn command_context(model: &Model) -> CommandContext<'_> {
    let selected = model.selection.selected();
    CommandContext {
        connected: model.connected(),
        selected: selected.is_some(),
        drafting: model.selection.new_thread().is_some(),
        thread: selected.and_then(|id| model.summary(id)),
        busy: model.busy(),
        project: model.project().is_some(),
        has_projects: model.cache.has_projects(),
        has_harnesses: !model.harnesses().is_empty(),
        can_pick_model: super::picker_scope(model).is_some(),
        environments: model.connection.environments.len(),
    }
}

/// One row derived for the command palette result list.
#[derive(Debug, Clone, Copy)]
pub enum PaletteRow<'a> {
    /// Viz command row.
    Command(CommandId),
    /// Existing thread row.
    Thread(&'a ThreadSummary),
    /// Transcript full-text search hit.
    Message(&'a SearchHit),
    Project(usize, &'a Project),
}

impl PaletteRow<'_> {
    /// Choice key emitted when this row is highlighted or activated.
    #[must_use]
    pub const fn choice(self) -> PaletteChoice {
        match self {
            Self::Project(index, _) => PaletteChoice::Project(index),
            Self::Command(command) => PaletteChoice::Command(command),
            Self::Thread(thread) => PaletteChoice::Thread(thread.id),
            Self::Message(hit) => PaletteChoice::Message {
                thread: hit.thread,
                entry: hit.entry,
            },
        }
    }

    /// Section heading for this row.
    #[must_use]
    pub const fn group(self, recent: bool) -> &'static str {
        match self {
            Self::Command(_) => "Commands",
            Self::Thread(_) if recent => "Recent threads",
            Self::Thread(_) => "Threads",
            Self::Message(_) => "In messages",
            Self::Project(..) => "Projects",
        }
    }
}

/// Derives all visible palette rows for the current filter and connection.
#[expect(
    clippy::too_many_lines,
    reason = "palette rows derive every section in one pass so global ordering stays consistent"
)]
pub fn palette_rows(model: &Model, recent: bool) -> Vec<PaletteRow<'_>> {
    let raw = model.palette.filter.as_str();
    let actions_only = raw.starts_with('>');
    let filter = raw.strip_prefix('>').unwrap_or(raw).trim_start();
    let ranker = FuzzyRanker::new(filter, false);
    let cx = command_context(model);
    let mut commands: Vec<_> = commands::on(Surface::DesktopPalette)
        .map(|spec| spec.id)
        .filter(|command| command.available(&cx))
        .filter_map(|command| {
            Some((
                Reverse(ranker.score(command.title(cx.thread))?),
                PaletteRow::Command(command),
            ))
        })
        .collect();
    commands.sort_by_key(|(score, _)| *score);
    let mut rows: Vec<_> = commands.into_iter().map(|(_, row)| row).collect();
    if model.connected() && !actions_only {
        let mut threads: Vec<_> = model
            .cache
            .threads()
            // Recent threads is a list, so nested children stay under their
            // parent there; a query searches every thread.
            .filter(|thread| {
                !recent
                    || !thread.lifecycle.archived
                        && model
                            .cache
                            .workspace
                            .is_top_level(thread, model.connection.environment.as_deref())
            })
            .filter_map(|thread| {
                let title = thread_title(thread);
                let path = thread.project.as_deref().unwrap_or_default();
                let project = model.cache.project(path);
                let name = project.map_or("", |project| project.name.as_str());
                let branch = thread
                    .worktree
                    .as_ref()
                    .and_then(|checkout| checkout.branch.as_deref())
                    .or_else(|| project.and_then(|project| project.branch.as_deref()))
                    .unwrap_or_default();
                let context = format!("{title} {name} {branch} {path}");
                Some((
                    Reverse(ranker.best([title, context.as_str()])?),
                    PaletteRow::Thread(thread),
                ))
            })
            .collect();
        threads.sort_by_key(|(score, row)| {
            let updated_at = match row {
                PaletteRow::Thread(thread) => thread.updated_at,
                PaletteRow::Command(_) | PaletteRow::Message(_) | PaletteRow::Project(..) => 0,
            };
            (*score, Reverse(updated_at))
        });
        rows.extend(
            threads
                .into_iter()
                .take(if recent { RECENT_LIMIT } else { CHAT_LIMIT })
                .map(|(_, row)| row),
        );
        let mut projects: Vec<_> = model
            .cache
            .projects()
            .enumerate()
            .filter_map(|(index, project)| {
                Some((
                    Reverse(ranker.best([project.name.as_str(), project.path.as_str()])?),
                    PaletteRow::Project(index, project),
                ))
            })
            .collect();
        projects.sort_by_key(|(score, _)| *score);
        rows.extend(projects.into_iter().map(|(_, row)| row));
        rows.extend(model.palette.hits().iter().map(PaletteRow::Message));
    }
    rows
}
