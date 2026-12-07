//! Pure unified triage shelf derivation, project filter option listing, and
//! thread-switch positioning.

use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet},
};

use viz_client::protocol::{
    Attention, DraftId, Project, Shelf, Standing, ThreadId, ThreadSummary, WorktreeTarget,
};

use super::{
    Model, NewThread,
    cache::EnvState,
    filter::{FuzzyRanker, cmp_ignore_case},
    sidebar::ProjectFilter,
    timeline::first_non_empty_line,
};

/// Preview card metadata for an unsent draft thread at top of sidebar.
#[derive(Debug, Clone)]
pub struct DraftPreview {
    /// The draft's id.
    pub id: DraftId,
    /// Whether it is open in the composer.
    pub open: bool,
    /// Assigned project path, if any.
    pub project_path: Option<String>,
    /// First non-empty line of the unsent prompt, or `"New thread"`.
    pub title: String,
    /// Selected worktree branch hint, if configured.
    pub branch: Option<String>,
    /// Selected harness id, if resolved.
    pub harness_id: Option<String>,
    /// Selected harness display name, if resolved.
    pub harness_name: Option<String>,
}

/// One selectable option in the Project Filter Combobox.
#[derive(Debug, Clone, Copy)]
pub enum ProjectFilterOption<'a> {
    /// Clear filter and show threads from all projects.
    All {
        /// Total non-archived, non-settled thread count.
        count: usize,
    },
    /// Filter to one registered project.
    Project {
        /// Project record.
        project: &'a Project,
        /// Non-archived, non-settled thread count in this project.
        count: usize,
    },
    /// Filter to projectless threads.
    NoProject {
        /// Non-archived, non-settled projectless thread count.
        count: usize,
    },
}

impl ProjectFilterOption<'_> {
    /// Filter value applied when this option is chosen.
    #[must_use]
    pub fn to_filter(self) -> ProjectFilter {
        match self {
            Self::All { .. } => ProjectFilter::All,
            Self::Project { project, .. } => ProjectFilter::Project(project.path.clone()),
            Self::NoProject { .. } => ProjectFilter::NoProject,
        }
    }
}

/// Owned unified triage shelves synced on sidebar-affecting state transitions
/// rather than rebuilt and re-sorted on every render frame.
#[derive(Debug, Default)]
pub struct SidebarOutline {
    /// Currently selected thread id (parent or delegated child).
    pub open: Option<ThreadId>,
    /// Unlaunched threads' drafts at the top of the list, newest first.
    pub drafts: Vec<DraftPreview>,
    /// Running, waiting-on-children, or attention-awaiting top-level threads.
    pub working: Vec<ThreadId>,
    /// Main unsettled triage queue, most recently used first.
    pub active: Vec<ThreadId>,
    /// Settled threads ordered most recently settled/updated first.
    pub settled: Vec<ThreadId>,
}

impl SidebarOutline {
    /// Derives the filtered triage shelves, previewing the open draft with
    /// `text`.
    ///
    /// The app derives this once per mutation into its widget cache; the
    /// sidebar renders that cache and navigation reads it, so motion,
    /// quick-jump, and triage follow the order the user sees.
    #[must_use]
    pub fn with_draft(model: &Model, text: &str) -> Self {
        let cache = model.cache();
        let known_projects: HashSet<_> = cache
            .projects()
            .map(|project| project.path.as_str())
            .collect();
        let filter = &model.sidebar.project_filter;
        let open = model.selection.selected();

        let mut working: Vec<&ThreadSummary> = Vec::new();
        let mut active: Vec<&ThreadSummary> = Vec::new();
        let mut settled: Vec<&ThreadSummary> = Vec::new();

        let environment = model.connection.environment.as_deref();
        for thread in cache.threads() {
            // A nested child shows under its parent, unless it is open or the
            // filter hides the parent.
            if open != Some(thread.id)
                && cache
                    .workspace
                    .nesting_parent(thread, environment)
                    .is_some_and(|parent| {
                        filter.accepts(parent.project.as_deref(), &known_projects)
                    })
            {
                continue;
            }
            if !filter.accepts(thread.project.as_deref(), &known_projects) {
                continue;
            }
            match thread.shelf {
                Shelf::Archived => {}
                Shelf::Working => working.push(thread),
                Shelf::Active => active.push(thread),
                Shelf::Settled => settled.push(thread),
            }
        }

        working.sort_by_key(|thread| {
            let needs_user = !matches!(thread.attention, Some(Attention::Question));
            (needs_user, Reverse(thread.updated_at), Reverse(thread.id))
        });
        active.sort_by_key(|thread| (Reverse(thread.updated_at), Reverse(thread.id)));
        settled.sort_by_key(|thread| {
            let at = match thread.lifecycle.standing {
                Standing::Settled { at } => at,
                Standing::Open => thread.updated_at,
            };
            (Reverse(at), Reverse(thread.id))
        });

        Self {
            open,
            drafts: derive_drafts(model, text, filter, &known_projects),
            working: working.into_iter().map(|thread| thread.id).collect(),
            active: active.into_iter().map(|thread| thread.id).collect(),
            settled: settled.into_iter().map(|thread| thread.id).collect(),
        }
    }

    /// Threads in display order: Working, Active, then Settled.
    fn ordered(&self) -> impl Iterator<Item = ThreadId> {
        self.working
            .iter()
            .chain(&self.active)
            .chain(&self.settled)
            .copied()
    }

    /// Where `from` and `to` sit in display order, for spatial thread-switch
    /// motion. Both should already be [`top_level`] ids.
    #[must_use]
    pub fn positions(&self, from: ThreadId, to: ThreadId) -> (Option<usize>, Option<usize>) {
        let position = |target| self.ordered().position(|id| id == target);
        (position(from), position(to))
    }

    /// The `index`-th (0-based) Working or Active thread, for the
    /// `mod+1`..`mod+9` quick-jump.
    #[must_use]
    pub fn nth_primary(&self, index: usize) -> Option<ThreadId> {
        self.working.iter().chain(&self.active).nth(index).copied()
    }

    /// The Working or Active thread after `id`, or the one before it when
    /// `id` is last: where selection goes when `id` is settled.
    #[must_use]
    pub fn neighbor_of(&self, id: ThreadId) -> Option<ThreadId> {
        let visible: Vec<ThreadId> = self.working.iter().chain(&self.active).copied().collect();
        let Some(index) = visible.iter().position(|&other| other == id) else {
            return visible.first().copied();
        };
        visible
            .get(index + 1)
            .or_else(|| index.checked_sub(1).and_then(|prev| visible.get(prev)))
            .copied()
    }

    /// Whether all primary shelves above Settled are empty.
    #[must_use]
    pub const fn primary_empty(&self) -> bool {
        self.drafts.is_empty() && self.working.is_empty() && self.active.is_empty()
    }
}

fn derive_drafts(
    model: &Model,
    text: &str,
    filter: &ProjectFilter,
    known_projects: &HashSet<&str>,
) -> Vec<DraftPreview> {
    let open = model
        .selection
        .new_thread()
        .map(|thread| (thread, text, model.composer.draft.attachments.len(), true));
    let waiting = model.waiting_launches();
    let waiting = waiting.iter().map(|waiting| {
        (
            &waiting.thread,
            waiting.preview.as_str(),
            waiting.attachments,
            false,
        )
    });
    let mut drafts: Vec<_> = open
        .into_iter()
        .chain(waiting)
        .filter(|(thread, ..)| filter.accepts(thread.launch.project.as_deref(), known_projects))
        .map(|(thread, text, attachments, open)| {
            draft_preview(model, thread, text, attachments, open)
        })
        .collect();
    drafts.sort_by_key(|draft| Reverse(draft.id));
    drafts
}

fn draft_preview(
    model: &Model,
    new_thread: &NewThread,
    text: &str,
    attachments: usize,
    open: bool,
) -> DraftPreview {
    let cache = model.cache();
    let project = new_thread
        .launch
        .project
        .as_deref()
        .and_then(|path| cache.project(path));
    let title = first_non_empty_line(text).map_or_else(
        || match attachments {
            0 => "New thread".to_owned(),
            1 => "1 attachment".to_owned(),
            files => format!("{files} attachments"),
        },
        str::to_owned,
    );
    let checkout = project.map(|project| {
        project
            .settings
            .checkout(new_thread.launch.worktree.as_ref())
    });
    let branch = match &checkout {
        Some(WorktreeTarget::New { branch, base }) => branch
            .clone()
            .or_else(|| base.clone())
            .or_else(|| Some("new worktree".into())),
        Some(WorktreeTarget::Existing { path }) => cache
            .checkouts
            .get(new_thread.launch.project.as_deref().unwrap_or_default())
            .and_then(super::AsyncSlot::as_ready)
            .and_then(|checkouts| {
                checkouts
                    .worktrees
                    .iter()
                    .find(|worktree| worktree.path == *path)
            })
            .and_then(|worktree| worktree.branch.clone())
            .or_else(|| Some("worktree".into())),
        Some(WorktreeTarget::Local) | None => project.and_then(|project| project.branch.clone()),
    };
    let harness = model.resolve_launch_harness(Some(new_thread));
    DraftPreview {
        id: new_thread.id,
        open,
        project_path: project.map(|project| project.path.clone()),
        title,
        branch,
        harness_id: harness.map(|harness| harness.id.clone()),
        harness_name: harness.map(|harness| harness.name.clone()),
    }
}

/// Derives searchable options for the Project Filter Combobox: `"All
/// projects"`, pinned projects alphabetically, other projects alphabetically,
/// and `"No project"`.
#[must_use]
pub fn project_filter_options(model: &Model) -> Vec<ProjectFilterOption<'_>> {
    let cache = model.cache();
    let known: HashSet<_> = cache
        .projects()
        .map(|project| project.path.as_str())
        .collect();

    let mut total = 0usize;
    let mut no_project = 0usize;
    let mut by_project: HashMap<&str, usize> = HashMap::new();
    let environment = model.connection.environment.as_deref();
    for thread in cache.threads() {
        if !cache.workspace.is_top_level(thread, environment) {
            continue;
        }
        if matches!(thread.shelf, Shelf::Archived | Shelf::Settled) {
            continue;
        }
        total += 1;
        match thread
            .project
            .as_deref()
            .filter(|project| known.contains(project))
        {
            Some(path) => *by_project.entry(path).or_default() += 1,
            None => no_project += 1,
        }
    }

    let mut options = Vec::new();
    let ranker = FuzzyRanker::new(&model.sidebar.filter_query, true);
    if ranker.score("All projects").is_some() {
        options.push(ProjectFilterOption::All { count: total });
    }
    let mut projects: Vec<(u32, &Project)> = cache
        .projects()
        .filter(|project| !project.settings.archived)
        .filter_map(|project| {
            Some((
                ranker.best([project.name.as_str(), project.path.as_str()])?,
                project,
            ))
        })
        .collect();
    projects.sort_by(|(a_score, left), (b_score, right)| {
        b_score
            .cmp(a_score)
            .then_with(|| cmp_ignore_case(&left.name, &right.name))
            .then_with(|| left.path.cmp(&right.path))
    });
    for (_, project) in projects {
        let count = by_project.get(project.path.as_str()).copied().unwrap_or(0);
        options.push(ProjectFilterOption::Project { project, count });
    }
    if ranker.score("No project").is_some() {
        options.push(ProjectFilterOption::NoProject { count: no_project });
    }
    options
}

/// The topmost parent available in this environment.
#[must_use]
pub fn top_level(cache: &EnvState, id: ThreadId, environment: Option<&str>) -> ThreadId {
    let mut top = id;
    while let Some(parent) = cache
        .summary(top)
        .and_then(|thread| {
            thread.parent.filter(|_| {
                thread
                    .parent_environment
                    .as_deref()
                    .is_none_or(|parent| Some(parent) == environment)
            })
        })
        .filter(|parent| *parent < top && cache.summary(*parent).is_some())
    {
        top = parent;
    }
    top
}
