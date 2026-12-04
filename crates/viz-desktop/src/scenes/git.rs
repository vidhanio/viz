//! Deterministic source-control surfaces for headless visual review.

use viz_client::protocol::{
    BranchList, ContextUsage, GitBranch, GitChanges, GitChangesFile, GitFileKind, GitLineStats,
    GitStatus,
};

use super::{
    data::THREAD,
    fixtures::{seed_checkouts, seed_workspace},
};
use crate::{app::Desktop, state::git::Popup};

pub fn full(s: &mut Desktop) {
    seed_workspace(&mut s.model);
    seed_checkouts(&mut s.model);
    let (path, head) = s
        .model
        .summary(THREAD)
        .and_then(|thread| thread.worktree.as_ref())
        .map_or_else(
            || ("/work/workbench".into(), "feature/export".into()),
            |w| {
                (
                    w.path.clone(),
                    w.branch.clone().unwrap_or_else(|| "feature/export".into()),
                )
            },
        );
    let cache = s.model.cache_mut();
    if let Some(state) = &mut cache.open_thread_mut(THREAD).state {
        state.usage = Some(ContextUsage {
            used: 28_400,
            size: 128_000,
        });
    }
    s.model.git.watch = Some((THREAD, path.clone()));
    s.model.git.status = Some(GitStatus {
        checkout: path,
        branch: Some(head),
        changes: GitChanges {
            stats: GitLineStats {
                added: 48,
                removed: 14,
            },
            incomplete: false,
            staged: vec![
                GitChangesFile {
                    old_path: Some("src/export.rs".into()),
                    new_path: Some("src/export/report.rs".into()),
                    kind: GitFileKind::Renamed,
                    incomplete: false,
                    stats: Some(GitLineStats {
                        added: 12,
                        removed: 4,
                    }),
                },
                GitChangesFile {
                    old_path: None,
                    new_path: Some("src/export/mod.rs".into()),
                    kind: GitFileKind::Added,
                    incomplete: false,
                    stats: Some(GitLineStats {
                        added: 18,
                        removed: 0,
                    }),
                },
            ],
            unstaged: vec![
                GitChangesFile {
                    old_path: Some("src/export/report.rs".into()),
                    new_path: Some("src/export/report.rs".into()),
                    kind: GitFileKind::Modified,
                    incomplete: false,
                    stats: Some(GitLineStats {
                        added: 6,
                        removed: 2,
                    }),
                },
                GitChangesFile {
                    old_path: Some("src/legacy.rs".into()),
                    new_path: None,
                    kind: GitFileKind::Deleted,
                    incomplete: false,
                    stats: Some(GitLineStats {
                        added: 0,
                        removed: 8,
                    }),
                },
                GitChangesFile {
                    old_path: None,
                    new_path: Some("docs/export-notes.md".into()),
                    kind: GitFileKind::Untracked,
                    incomplete: false,
                    stats: Some(GitLineStats {
                        added: 12,
                        removed: 0,
                    }),
                },
            ],
        },
    });
    s.sync_widgets_from_model();
    s.widgets.inspector_pane.set_open(true);
}

pub fn branch(s: &mut Desktop) {
    full(s);
    s.model.git.popup = Some(Popup::Branch);
    s.model.git.query = "export".into();
    s.model.git.branches = Some(BranchList {
        branches: ["feature/export", "origin/feature/export", "export-reader"]
            .into_iter()
            .map(|name| GitBranch {
                name: name.into(),
                remote: name.starts_with("origin/"),
                upstream: None,
                checked_out_elsewhere: false,
            })
            .collect(),
        default: Some("main".into()),
        next: Some(50),
    });
    s.sync_widgets_from_model();
}
