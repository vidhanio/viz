//! Repository worktree and branch listings for new-thread/worktree flows.

use viz_app::{
    EnvId, FleetState, ThreadKey,
    protocol::{GitBranch, GitWorktree, ThreadSummary},
};

use crate::{
    App, Effect,
    dialog::{Dialog, GitKind, GitLoading, GitOrigin, Item, WorkflowChoice, WorkflowDialog},
};

impl App {
    pub(crate) fn begin_load_worktrees(
        &mut self,
        env: EnvId,
        path: String,
        origin: GitOrigin,
        title: &'static str,
    ) -> Vec<Effect> {
        self.workflow.git_next = self.workflow.git_next.saturating_add(1);
        let request_id = self.workflow.git_next;
        let loading = GitLoading {
            request_id,
            kind: GitKind::Worktrees,
            origin,
            env: env.clone(),
            path: path.clone(),
        };
        self.dialogs.pop();
        self.dialogs
            .push(Dialog::Workflow(WorkflowDialog::loading(title, loading)));
        vec![Effect::LoadWorktrees {
            request_id,
            env,
            path,
        }]
    }

    pub(crate) fn begin_load_branches(
        &mut self,
        env: EnvId,
        path: String,
        origin: GitOrigin,
    ) -> Vec<Effect> {
        self.workflow.git_next = self.workflow.git_next.saturating_add(1);
        let request_id = self.workflow.git_next;
        let loading = GitLoading {
            request_id,
            kind: GitKind::Branches,
            origin,
            env: env.clone(),
            path: path.clone(),
        };
        self.dialogs.pop();
        self.dialogs.push(Dialog::Workflow(WorkflowDialog::loading(
            "New worktree",
            loading,
        )));
        vec![Effect::LoadBranches {
            request_id,
            env,
            path,
        }]
    }

    pub(crate) fn worktrees_loaded(
        &mut self,
        request_id: u64,
        result: Result<Vec<GitWorktree>, String>,
        fleet: &FleetState,
    ) -> Vec<Effect> {
        let Some(Dialog::Workflow(dialog)) = self.dialogs.current() else {
            return vec![];
        };
        let matches_request = dialog.loading.as_ref().is_some_and(|loading| {
            loading.request_id == request_id && loading.kind == GitKind::Worktrees
        });
        if !matches_request {
            return vec![];
        }
        let pending = dialog
            .loading
            .take()
            .expect("matched request identity is present");
        let worktrees = match result {
            Ok(worktrees) => worktrees,
            Err(error) => {
                self.notice = format!("Couldn't list worktrees: {error}");
                if matches!(pending.origin, GitOrigin::WorktreePicker) {
                    self.dialogs.pop();
                    return vec![];
                }
                return self.open_worktree_mode(pending.env, pending.path, "Worktree");
            }
        };
        match &pending.origin {
            GitOrigin::NewThread => {
                let items = new_thread_worktree_items(&worktrees, fleet, &pending.env);
                self.replace_dialog_workflow("Existing worktree", items);
            }
            GitOrigin::WorktreePicker => {
                let items = picker_worktree_items(&worktrees, fleet, &pending.env, &pending.path);
                self.replace_dialog_workflow("Worktrees", items);
            }
        }
        vec![]
    }

    pub(crate) fn branches_loaded(
        &mut self,
        request_id: u64,
        result: Result<Vec<GitBranch>, String>,
        _fleet: &FleetState,
    ) -> Vec<Effect> {
        let Some(Dialog::Workflow(dialog)) = self.dialogs.current() else {
            return vec![];
        };
        let matches_request = dialog.loading.as_ref().is_some_and(|loading| {
            loading.request_id == request_id && loading.kind == GitKind::Branches
        });
        if !matches_request {
            return vec![];
        }
        let pending = dialog
            .loading
            .take()
            .expect("matched request identity is present");
        let branches = match result {
            Ok(branches) => branches,
            Err(error) => {
                self.notice = format!("Couldn't list branches: {error}");
                return self.open_worktree_mode(pending.env, pending.path, "Worktree");
            }
        };
        let mut items = vec![Item::new(
            "",
            "New branch…",
            WorkflowChoice::EnterNewThreadBranch {
                env: pending.env.clone(),
                cwd: pending.path.clone(),
            },
        )];
        for branch in branches
            .into_iter()
            .filter(|branch| !branch.remote && !branch.current)
        {
            items.push(Item::new(
                "",
                branch.name.clone(),
                WorkflowChoice::LaunchIn {
                    env: pending.env.clone(),
                    cwd: pending.path.clone(),
                    worktree_branch: Some(branch.name),
                },
            ));
        }
        self.replace_dialog_workflow("New worktree", items);
        vec![]
    }

    pub(crate) fn thread_for_worktree<'a>(
        fleet: &'a FleetState,
        env: &EnvId,
        path: &str,
    ) -> Option<&'a ThreadSummary> {
        fleet
            .env(env)?
            .workspace
            .threads()
            .iter()
            .find(|summary| summary.cwd == path || summary.worktree.as_deref() == Some(path))
    }
}

fn new_thread_worktree_items(
    worktrees: &[GitWorktree],
    fleet: &FleetState,
    env: &EnvId,
) -> Vec<Item<WorkflowChoice>> {
    worktrees
        .iter()
        .filter(|worktree| {
            !worktree.bare && App::thread_for_worktree(fleet, env, &worktree.path).is_none()
        })
        .map(|worktree| worktree_launch_item(env, worktree))
        .collect()
}

fn picker_worktree_items(
    worktrees: &[GitWorktree],
    fleet: &FleetState,
    env: &EnvId,
    path: &str,
) -> Vec<Item<WorkflowChoice>> {
    let mut items = Vec::new();
    for worktree in worktrees.iter().filter(|worktree| !worktree.bare) {
        let Some(thread) = App::thread_for_worktree(fleet, env, &worktree.path) else {
            items.push(worktree_launch_item(env, worktree));
            continue;
        };
        let title = crate::threads::title(thread);
        items.push(
            Item::new(
                "",
                worktree_label(worktree),
                WorkflowChoice::OpenThread(ThreadKey::new(env.clone(), thread.id.clone())),
            )
            .hint(title),
        );
    }
    items.push(Item::new(
        "",
        "New worktree…",
        WorkflowChoice::WorktreeNewBranch {
            env: env.clone(),
            cwd: path.to_owned(),
        },
    ));
    items
}

fn worktree_label(worktree: &GitWorktree) -> String {
    worktree.branch.clone().unwrap_or_else(|| {
        worktree
            .path
            .rsplit('/')
            .next()
            .unwrap_or(&worktree.path)
            .to_owned()
    })
}

fn worktree_launch_item(env: &EnvId, worktree: &GitWorktree) -> Item<WorkflowChoice> {
    let marker = if worktree.main { "main checkout" } else { "" };
    Item::new(
        "",
        worktree_label(worktree),
        WorkflowChoice::LaunchIn {
            env: env.clone(),
            cwd: worktree.path.clone(),
            worktree_branch: None,
        },
    )
    .hint(marker)
}
