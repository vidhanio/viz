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
    sidebar::{ProjectFilter, effective_shelf},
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
    /// Stable key for listbox rows and active-descendant attributes.
    #[must_use]
    pub fn key(self) -> String {
        match self {
            Self::All { .. } => "project-filter-all".to_owned(),
            Self::Project { project, .. } => format!("project-filter-{}", project.path),
            Self::NoProject { .. } => "project-filter-none".to_owned(),
        }
    }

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
    /// Snoozed threads ordered soonest wake time first.
    pub snoozed: Vec<ThreadId>,
    /// Settled threads ordered most recently settled/updated first.
    pub settled: Vec<ThreadId>,
    /// Earliest Unix ms timestamp at which a snoozed thread wakes up and shifts
    /// shelves, used to skip clock-tick rebuilds when nothing can wake yet.
    pub next_snooze_wake: Option<i64>,
}

impl SidebarOutline {
    /// Derives the filtered triage shelves from `model` at timestamp `now`.
    #[must_use]
    pub fn derive(model: &Model, now: i64) -> Self {
        Self::with_draft(model, now, &model.composer.draft.text)
    }

    pub fn with_draft(model: &Model, now: i64, text: &str) -> Self {
        let cache = model.cache();
        let known_projects: HashSet<_> = cache.projects().map(|p| p.path.as_str()).collect();
        let filter = &model.sidebar.project_filter;
        let open = model.selection.selected();

        let mut working: Vec<&ThreadSummary> = Vec::new();
        let mut active: Vec<&ThreadSummary> = Vec::new();
        let mut snoozed: Vec<&ThreadSummary> = Vec::new();
        let mut settled: Vec<&ThreadSummary> = Vec::new();
        let mut next_snooze_wake: Option<i64> = None;

        for thread in cache.threads() {
            if open != Some(thread.id)
                && let Some(parent) = thread.parent.and_then(|id| cache.summary(id))
                && !parent.lifecycle.archived
                && thread
                    .parent_environment
                    .as_ref()
                    .is_none_or(|env| Some(env) == model.connection.environment.as_ref())
                && filter.accepts(parent.project.as_deref(), &known_projects)
            {
                continue;
            }
            if !filter.accepts(thread.project.as_deref(), &known_projects) {
                continue;
            }
            match effective_shelf(thread, now) {
                Shelf::Archived => {}
                Shelf::Working => working.push(thread),
                Shelf::Active => active.push(thread),
                Shelf::Snoozed => {
                    if let Some(until) = thread.lifecycle.snoozed_until {
                        next_snooze_wake =
                            Some(next_snooze_wake.map_or(until, |cur| cur.min(until)));
                    }
                    snoozed.push(thread);
                }
                Shelf::Settled => settled.push(thread),
            }
        }

        working.sort_by_key(|t| {
            let needs_user =
                !matches!(t.attention, Some(Attention::Approval | Attention::Question));
            (needs_user, Reverse(t.updated_at), Reverse(t.id))
        });
        active.sort_by_key(|t| (Reverse(t.updated_at), Reverse(t.id)));
        snoozed.sort_by_key(|t| (t.lifecycle.snoozed_until.unwrap_or(i64::MAX), Reverse(t.id)));
        settled.sort_by_key(|t| {
            let at = match t.lifecycle.standing {
                Standing::Settled { at, .. } => at,
                Standing::Open | Standing::Kept => t.updated_at,
            };
            (Reverse(at), Reverse(t.id))
        });

        Self {
            open,
            drafts: derive_drafts(model, text, filter, &known_projects),
            working: working.into_iter().map(|t| t.id).collect(),
            active: active.into_iter().map(|t| t.id).collect(),
            snoozed: snoozed.into_iter().map(|t| t.id).collect(),
            settled: settled.into_iter().map(|t| t.id).collect(),
            next_snooze_wake,
        }
    }

    /// Whether all primary shelves above Settled are empty.
    #[must_use]
    pub const fn primary_empty(&self) -> bool {
        self.drafts.is_empty()
            && self.working.is_empty()
            && self.active.is_empty()
            && self.snoozed.is_empty()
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
    let waiting = model.cache().launch_drafts.iter().map(|waiting| {
        (
            &waiting.thread,
            waiting.draft.text.as_str(),
            waiting.draft.attachments.len(),
            false,
        )
    });
    let mut drafts: Vec<_> = open
        .into_iter()
        .chain(waiting)
        .filter(|(thread, ..)| filter.accepts(thread.project.as_deref(), known_projects))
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
    let branch = match &new_thread.worktree {
        Some(WorktreeTarget::New { branch, base }) => branch
            .clone()
            .or_else(|| base.clone())
            .or_else(|| Some("new worktree".into())),
        Some(WorktreeTarget::Existing { path }) => cache
            .checkouts
            .get(new_thread.project.as_deref().unwrap_or_default())
            .and_then(super::AsyncSlot::as_ready)
            .and_then(|c| c.worktrees.iter().find(|w| w.path == *path))
            .and_then(|w| w.branch.clone())
            .or_else(|| Some("worktree".into())),
        Some(WorktreeTarget::Local) | None => project.and_then(|p| p.branch.clone()),
    };
    let harness = model.resolve_launch_harness(Some(new_thread));
    DraftPreview {
        id: new_thread.id,
        open,
        project_path: project.map(|p| p.path.clone()),
        title,
        branch,
        harness_id: harness.map(|h| h.id.clone()),
        harness_name: harness.map(|h| h.name.clone()),
    }
}

/// Derives searchable options for the Project Filter Combobox: `"All
/// projects"`, pinned projects alphabetically, other projects alphabetically,
/// and `"No project"`.
#[must_use]
pub fn project_filter_options(model: &Model, now: i64) -> Vec<ProjectFilterOption<'_>> {
    let cache = model.cache();
    let known: HashSet<_> = cache.projects().map(|p| p.path.as_str()).collect();

    let mut total = 0usize;
    let mut no_project = 0usize;
    let mut by_project: HashMap<&str, usize> = HashMap::new();
    for thread in cache.threads() {
        if thread.parent.is_some() {
            continue;
        }
        if matches!(
            effective_shelf(thread, now),
            Shelf::Archived | Shelf::Settled
        ) {
            continue;
        }
        total += 1;
        match thread.project.as_deref().filter(|p| known.contains(p)) {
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
        .filter(|p| !p.settings.archived)
        .filter_map(|p| Some((ranker.best([p.name.as_str(), p.path.as_str()])?, p)))
        .collect();
    projects.sort_by(|(a_score, a), (b_score, b)| {
        b_score
            .cmp(a_score)
            .then_with(|| b.settings.pinned.cmp(&a.settings.pinned))
            .then_with(|| cmp_ignore_case(&a.name, &b.name))
            .then_with(|| a.path.cmp(&b.path))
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

/// Compares where `from` and `to`'s top-level threads sit in one single-pass
/// sidebar triage outline derivation, for spatial thread-switch motion.
#[must_use]
pub fn sidebar_positions(
    model: &Model,
    from: ThreadId,
    to: ThreadId,
) -> (Option<usize>, Option<usize>) {
    let from_top = top_level(model.cache(), from, model.connection.environment.as_deref());
    let to_top = top_level(model.cache(), to, model.connection.environment.as_deref());
    let outline = SidebarOutline::derive(model, model.disclosure.tool_clock);
    let mut from_pos = None;
    let mut to_pos = None;
    for (index, &id) in outline
        .working
        .iter()
        .chain(&outline.active)
        .chain(&outline.snoozed)
        .chain(&outline.settled)
        .enumerate()
    {
        if from_pos.is_none() && id == from_top {
            from_pos = Some(index);
        }
        if to_pos.is_none() && id == to_top {
            to_pos = Some(index);
        }
        if from_pos.is_some() && to_pos.is_some() {
            break;
        }
    }
    (from_pos, to_pos)
}

/// Returns the `index`-th visible primary thread (`0`-based) for
/// `Cmd/Ctrl+1..9` quick-jump shortcuts.
#[must_use]
pub fn nth_visible_thread(model: &Model, index: usize, now: i64) -> Option<ThreadId> {
    let outline = SidebarOutline::derive(model, now);
    outline
        .working
        .iter()
        .chain(&outline.active)
        .nth(index)
        .copied()
}
