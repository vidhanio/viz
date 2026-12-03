//! Thread state derived from committed runs, user metadata, and harness setup.

use viz_protocol::{Patch, RunStatus, ThreadStatus};

use super::titles;

/// A queued or running input takes precedence over setup and prior run
/// failures.
#[must_use]
pub(crate) const fn status(
    open_run: bool,
    setup_failed: bool,
    last_end: Option<RunStatus>,
) -> ThreadStatus {
    if open_run {
        ThreadStatus::Working
    } else if setup_failed || matches!(last_end, Some(RunStatus::Failed | RunStatus::Interrupted)) {
        ThreadStatus::Failed
    } else {
        ThreadStatus::Idle
    }
}

/// Why a thread's metadata cannot change.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum Rejection {
    #[error("thread title must not be empty")]
    EmptyTitle,
    #[error("move the thread out of its worktree before changing its project")]
    InWorktree,
    #[error("only a project thread can move to a worktree")]
    NoProject,
    #[error("the thread moved concurrently")]
    Moved,
}

/// Validate an explicit title before recording it as user-owned.
///
/// # Errors
/// An explicitly supplied empty title is rejected.
pub(crate) fn validate_title(title: Option<&str>) -> Result<(), Rejection> {
    if title == Some("") {
        Err(Rejection::EmptyTitle)
    } else {
        Ok(())
    }
}

/// A thread's title, and whose it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Title {
    /// From the first prompt or the harness, which may replace it.
    Derived(String),
    User(String),
}

/// What the user can say about a thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Metadata {
    pub(crate) title: Title,
    /// Where the thread is filed. Filing a thread does not move it: its
    /// directory changes only through a move (see [`super::placement`]).
    pub(crate) project: Option<String>,
}

impl Metadata {
    /// The title as shown.
    #[must_use]
    pub(crate) fn title(&self) -> &str {
        match &self.title {
            Title::Derived(title) | Title::User(title) => title,
        }
    }
}

/// Changes to [`Metadata`]. Clearing the title gives it back to the harness,
/// or else to the latest prompt.
#[derive(Debug, Default)]
pub(crate) struct Changes {
    pub(crate) title: Patch<String>,
    pub(crate) project: Patch<String>,
}

/// Where a cleared title comes from.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Derivable<'a> {
    /// The harness's latest title for the session.
    pub(crate) harness: Option<&'a str>,
    /// The latest prompt.
    pub(crate) prompt: Option<&'a str>,
}

/// Apply `changes` to a thread that may run in a linked worktree.
///
/// # Errors
/// Rejects an empty title, and filing a thread elsewhere than the project
/// whose worktree it runs in.
pub(crate) fn update(
    current: Metadata,
    in_worktree: bool,
    changes: Changes,
    derivable: Derivable<'_>,
) -> Result<Metadata, Rejection> {
    if in_worktree && !matches!(changes.project, Patch::Keep) {
        return Err(Rejection::InWorktree);
    }
    let title = match changes.title {
        Patch::Keep => current.title.clone(),
        Patch::Set(title) => {
            validate_title(Some(&title))?;
            Title::User(title)
        }
        Patch::Clear => Title::Derived(
            [derivable.harness, derivable.prompt]
                .into_iter()
                .flatten()
                .map(titles::from_prompt)
                .find(|title| !title.is_empty())
                .unwrap_or_else(|| current.title().to_owned()),
        ),
    };
    Ok(Metadata {
        title,
        project: changes.project.apply(current.project),
    })
}

/// The handoff a move leaves for the next prompt. One still waiting for its
/// prompt stays as it is.
#[must_use]
pub(crate) fn handoff<T>(
    has_history: bool,
    prior: Option<T>,
    moved: impl FnOnce() -> T,
) -> Option<T> {
    prior.or_else(|| has_history.then(moved))
}
