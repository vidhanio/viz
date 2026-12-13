//! Pure unified triage shelf derivation, project filter option listing, and
//! thread-switch positioning.

use std::{cmp::Reverse, collections::HashMap};

use viz_client::{
    protocol::{DraftId, ThreadId, WorktreeTarget},
    triage::{Shelf, ThreadQuery, ThreadTriage as _},
    workspace::{Owner, ThreadTarget},
};

use super::{
    Model, NewThread,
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
#[derive(Debug, Clone)]
pub struct ProjectFilterOption {
    /// Scope applied when chosen.
    pub filter: ProjectFilter,
    /// Unsettled top-level threads in this scope.
    pub count: usize,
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
    pub working: Vec<ThreadTarget>,
    /// Main unsettled triage queue, most recently used first.
    pub active: Vec<ThreadTarget>,
    /// Settled threads ordered most recently settled/updated first.
    pub settled: Vec<ThreadTarget>,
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
        let filter = &model.sidebar.project_filter;
        let open = model.selection.selected();
        let mut outline = Self {
            open,
            drafts: derive_drafts(model, text, filter),
            ..Self::default()
        };
        for (owner, thread) in model
            .core
            .list_threads(ThreadQuery::Triage { filter, open })
        {
            match thread.shelf() {
                Shelf::Archived => {}
                Shelf::Working => outline.working.push((owner.clone(), thread.id)),
                Shelf::Active => outline.active.push((owner.clone(), thread.id)),
                Shelf::Settled => outline.settled.push((owner.clone(), thread.id)),
            }
        }
        outline
    }

    /// Position in display order for spatial thread-switch motion.
    pub(super) fn position(&self, target: (&Owner, ThreadId)) -> Option<usize> {
        self.working
            .iter()
            .chain(&self.active)
            .chain(&self.settled)
            .position(|(owner, id)| (owner, *id) == target)
    }

    /// The `index`-th (0-based) Working or Active thread, for the
    /// `mod+1`..`mod+9` quick-jump.
    #[must_use]
    pub fn nth_primary(&self, index: usize) -> Option<&ThreadTarget> {
        self.working.iter().chain(&self.active).nth(index)
    }

    /// The Working or Active thread after `id`, or the one before it when
    /// `id` is last: where selection goes when `id` is settled.
    #[must_use]
    pub fn neighbor_of(&self, id: &ThreadTarget) -> Option<ThreadTarget> {
        let visible: Vec<_> = self.working.iter().chain(&self.active).collect();
        let Some(index) = visible.iter().position(|&other| other == id) else {
            return visible.first().copied().cloned();
        };
        visible
            .get(index + 1)
            .or_else(|| index.checked_sub(1).and_then(|prev| visible.get(prev)))
            .copied()
            .cloned()
    }

    /// Whether all primary shelves above Settled are empty.
    #[must_use]
    pub const fn primary_empty(&self) -> bool {
        self.drafts.is_empty() && self.working.is_empty() && self.active.is_empty()
    }
}

fn derive_drafts(model: &Model, text: &str, filter: &ProjectFilter) -> Vec<DraftPreview> {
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
        .filter(|(thread, ..)| {
            filter.accepts(
                thread.launch.project.as_deref(),
                model.core.owner(),
                &model.core,
            )
        })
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
    let project = new_thread
        .launch
        .project
        .as_deref()
        .and_then(|path| model.core.workspace().project(path));
    let title = first_non_empty_line(text).map_or_else(
        || match attachments {
            0 => "New thread".to_owned(),
            1 => "1 attachment".to_owned(),
            files => format!("{files} attachments"),
        },
        str::to_owned,
    );
    let checkout = project.map(|_| new_thread.launch.checkout());
    let branch = match &checkout {
        Some(WorktreeTarget::New { branch, base }) => branch
            .clone()
            .or_else(|| base.clone())
            .or_else(|| Some("new worktree".into())),
        Some(WorktreeTarget::Existing { path }) => project
            .and_then(|project| model.checkouts(&project.path))
            .and_then(|checkouts| {
                checkouts
                    .worktrees
                    .iter()
                    .find(|worktree| worktree.path == *path)
            })
            .and_then(|worktree| worktree.branch.clone())
            .or_else(|| Some("worktree".into())),
        Some(WorktreeTarget::Local) | None => {
            project.and_then(|project| project.head.branch().map(str::to_owned))
        }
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
/// projects"`, registered projects alphabetically, and `"No project"`.
#[must_use]
pub fn project_filter_options(model: &Model) -> Vec<ProjectFilterOption> {
    let mut counts = HashMap::<_, usize>::new();
    for (owner, thread) in model.core.threads() {
        if matches!(thread.shelf(), Shelf::Archived | Shelf::Settled)
            || model.core.nesting_parent(owner, thread).is_some()
        {
            continue;
        }
        let path = thread
            .project
            .as_deref()
            .filter(|path| model.core.replica(owner).project(path).is_some());
        *counts.entry((owner, path)).or_default() += 1;
    }
    let mut options = Vec::new();
    let ranker = FuzzyRanker::new(&model.sidebar.filter_query, true);
    if ranker.score("All projects").is_some() {
        options.push(ProjectFilterOption {
            filter: ProjectFilter::All,
            count: counts.values().sum(),
        });
    }
    let mut projects: Vec<_> = model
        .core
        .projects()
        .filter_map(|(owner, project)| {
            let score = ranker.best([project.name.as_str(), project.path.as_str()])?;
            Some((score, owner, project))
        })
        .collect();
    projects.sort_by(
        |(a_score, left_owner, left), (b_score, right_owner, right)| {
            b_score
                .cmp(a_score)
                .then_with(|| cmp_ignore_case(&left.name, &right.name))
                .then_with(|| left.path.cmp(&right.path))
                .then_with(|| left_owner.cmp(right_owner))
        },
    );
    for (_, owner, project) in projects {
        let count = counts
            .get(&(owner, Some(project.path.as_str())))
            .copied()
            .unwrap_or(0);
        options.push(ProjectFilterOption {
            filter: ProjectFilter::Project(owner.clone(), project.path.clone()),
            count,
        });
    }
    if ranker.score("No project").is_some() {
        for owner in model.core.owners() {
            let count = counts.get(&(owner, None)).copied().unwrap_or(0);
            options.push(ProjectFilterOption {
                filter: ProjectFilter::NoProject(owner.clone()),
                count,
            });
        }
    }
    options
}
