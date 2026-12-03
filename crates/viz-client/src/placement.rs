//! Where a new thread runs, from the directory viz was started in.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use viz_protocol::{Harness, OptionValue, Project, ThreadId, ThreadSummary, WorktreeTarget};

/// Choices for a thread that has not been launched yet.
#[derive(Debug, Clone, Default)]
pub struct LaunchSettings {
    /// The project directory new threads run in.
    pub project: Option<String>,
    /// Whether `project` must be registered before the first launch.
    pub register: bool,
    pub harness: Option<String>,
    pub model: Option<String>,
    pub thinking: Option<String>,
    pub title: Option<String>,
    /// The checkout to run in; `None` uses the workspace default.
    pub worktree: Option<WorktreeTarget>,
    /// Other harness options by id.
    pub options: BTreeMap<String, OptionValue>,
}

/// The harness a new thread launches with, as the server chooses it.
///
/// The explicit choice wins, then the project's default, then the server's
/// default (the only harness when just one is configured). `None` when none
/// applies: the server refuses that launch, so the user must choose.
#[must_use]
pub fn launch_harness<'a>(
    chosen: Option<&str>,
    project: Option<&Project>,
    harnesses: &'a [Harness],
) -> Option<&'a Harness> {
    chosen
        .or_else(|| project?.settings.default_harness.as_deref())
        .map_or_else(
            || harnesses.iter().find(|harness| harness.default),
            |id| harnesses.iter().find(|harness| harness.id == id),
        )
}

/// Chooses the project for new threads and whether it must be registered.
///
/// An explicit project is matched by path, name, or id. Otherwise, when the
/// server shares this machine, the innermost registered project containing
/// `cwd` is used; failing that, the enclosing Git checkout (or `cwd` itself)
/// is registered on the first launch, so `cd repo && viz` works like any
/// local coding agent. The home and root directories are never registered;
/// threads started there get the server's private scratch folder. A remote
/// server's paths are unrelated to `cwd`, so only an explicit project applies.
#[must_use]
pub fn resolve(
    projects: &[Project],
    cwd: &Path,
    explicit: Option<&str>,
    same_host: bool,
) -> (Option<String>, bool) {
    if let Some(explicit) = explicit {
        if let Some(project) = projects.iter().find(|project| {
            project.path == explicit
                || project.name == explicit
                || project.id.to_string() == explicit
        }) {
            return (Some(project.path.clone()), false);
        }
        let path = same_host
            .then(|| std::fs::canonicalize(explicit).ok())
            .flatten()
            .map_or_else(|| explicit.to_owned(), |path| path.display().to_string());
        return (Some(path), true);
    }
    if !same_host {
        return (None, false);
    }
    let cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    if let Some(project) = projects
        .iter()
        .filter(|project| cwd.starts_with(&project.path))
        .max_by_key(|project| project.path.len())
    {
        return (Some(project.path.clone()), false);
    }
    let root = git_root(&cwd).unwrap_or(cwd);
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|home| std::fs::canonicalize(&home).unwrap_or(home));
    if root.parent().is_none() || home.is_some_and(|home| home == root) {
        return (None, false);
    }
    (Some(root.display().to_string()), true)
}

/// The most recently updated top-level thread in `project`.
#[must_use]
pub fn latest(threads: &[ThreadSummary], project: Option<&str>) -> Option<ThreadId> {
    threads
        .iter()
        .filter(|thread| {
            thread.parent.is_none()
                && !thread.lifecycle.archived
                && thread.project.as_deref() == project
        })
        .max_by_key(|thread| thread.updated_at)
        .map(|thread| thread.id)
}

fn git_root(path: &Path) -> Option<PathBuf> {
    path.ancestors()
        .find(|dir| dir.join(".git").exists())
        .map(Path::to_path_buf)
}
