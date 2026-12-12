//! Direct Git watch, branch search, and worktree actions on [`Desktop`].

use rune::Tx;
use viz_client::protocol::{
    GitBranch, GitObservation, ListBranches, ListWorktrees, MoveThread, ThreadId, WorktreeTarget,
};

use crate::{
    app::Desktop,
    state::{
        AsyncSlot, Checkouts,
        git::{GitState, Popup},
    },
};

/// Element key of the Git branch picker search input.
pub const GIT_BRANCH_SEARCH: &str = "git-branch-search";

impl Desktop {
    /// Aligns the active Git watch with the currently selected Git project
    /// thread.
    pub(crate) fn reconcile_git(&mut self) {
        let (next, had_watch, branches_rev) = {
            let model = &mut self.model;
            let next = model
                .selection
                .selected()
                .filter(|_| model.connected())
                .and_then(|id| {
                    let project = model.project().filter(|project| project.head.is_git())?;
                    let checkout = model
                        .thread_state()
                        .map(|state| state.cwd.as_str())
                        .or_else(|| {
                            model
                                .summary(id)?
                                .worktree
                                .as_ref()
                                .map(|worktree| worktree.path.as_str())
                        })
                        .unwrap_or(&project.path);
                    Some((id, checkout.to_owned()))
                });
            let unchanged = match (&model.git.watch, &next) {
                (Some(watch), Some((thread, checkout))) => {
                    watch.thread == *thread && watch.checkout == *checkout
                }
                (None, None) => true,
                _ => false,
            };
            if unchanged {
                return;
            }
            let had_watch = model.git.watch.is_some();
            let branches_rev = model.git.branches_rev.wrapping_add(1);
            (next, had_watch, branches_rev)
        };
        let request = next
            .as_ref()
            .map(|(thread, _)| self.session().watch_git(*thread));
        self.model.git = GitState {
            watch: next.and_then(|(thread, checkout)| {
                request.map(|request| crate::state::git::GitWatch {
                    request,
                    thread,
                    checkout,
                })
            }),
            branches_rev,
            ..GitState::default()
        };
        if self.model.git.watch.is_none() && had_watch {
            self.session().unwatch_git();
        }
    }

    pub fn git_set_popup(&mut self, popup: Option<Popup>, tx: Option<&mut Tx>) {
        if popup.is_some() {
            self.model.composer.open_picker = None;
        }
        self.model.git.popup = popup;
        self.model.git.error = None;
        if popup == Some(Popup::Branch) {
            self.open_git_branch_picker(tx);
        } else {
            self.model.git.query.clear();
            self.model.git.branch_highlight = None;
            self.model.git.bump_branches_rev();
            self.widgets.git_query.clear();
            self.finish_mutation(tx, true);
        }
    }

    pub fn git_new_worktree(&mut self, tx: &mut Tx) {
        self.model.composer.open_picker = None;
        self.model.git.popup = Some(Popup::Branch);
        self.open_git_branch_picker(Some(tx));
    }

    pub fn git_highlight_branch(&mut self, key: String, tx: &mut Tx) {
        if self.model.git.branch_highlight.as_ref() != Some(&key) {
            self.model.git.branch_highlight = Some(key);
            self.model.git.bump_branches_rev();
            self.finish_mutation(Some(tx), true);
        }
    }

    pub fn git_search(&mut self, query: String, tx: &mut Tx) {
        self.model.git.branch_highlight = None;
        self.model.git.query = query;
        self.model.git.branches = None;
        self.model.git.bump_branches_rev();
        self.fetch_git_branches(None);
        self.finish_mutation(Some(tx), true);
    }

    pub fn git_more_branches(&mut self, tx: Option<&mut Tx>) {
        if self.model.git.branch_request.is_none()
            && let Some(offset) = self.model.git.branches.as_ref().and_then(|page| page.next)
        {
            self.model.git.bump_branches_rev();
            self.fetch_git_branches(Some(offset));
            self.finish_mutation(tx, true);
        }
    }

    pub fn git_toggle_remote_base(&mut self, tx: &mut Tx) {
        self.model.git.remote_base = !self.model.git.remote_base;
        self.finish_mutation(Some(tx), true);
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one branch-choice handler keeps highlighting, confirmation, and RPC in order"
    )]
    pub fn git_choose_branch(
        &mut self,
        name: String,
        upstream: Option<&str>,
        create: bool,
        tx: &mut Tx,
    ) {
        let Some(thread) = self.model.selection.selected().filter(|_| {
            self.model.connected()
                && !self.model.busy()
                && self.model.git.mutation_request.is_none()
        }) else {
            return;
        };
        let remote_base = self.model.git.remote_base;
        self.model.git.popup = None;
        self.model.git.query.clear();
        self.model.git.branch_highlight = None;
        self.widgets.git_query.clear();
        tx.focus_when_shown("draft", false);

        let base = if create {
            self.model
                .git
                .status
                .as_ref()
                .and_then(|status| status.branch.clone())
        } else if remote_base {
            let branches = self
                .model
                .git
                .branches
                .as_ref()
                .map_or(&[][..], |page| page.branches.as_slice());
            let Some(remote) =
                crate::state::git::remote_branch_counterpart(&name, upstream, branches)
            else {
                self.show_toast(
                    tx,
                    format!("No remote branch for {name}"),
                    Some("Turn off Start from remote or pick a tracked branch.".into()),
                    crate::ui::Tone::Neutral,
                );
                self.finish_mutation(Some(tx), true);
                return;
            };
            Some(remote)
        } else {
            Some(name.clone())
        };

        let worktree = WorktreeTarget::New {
            base,
            branch: create.then_some(name),
        };
        let ticket = self.model.tickets.next();
        let sent = self.spawn_rpc(
            move |live| async move { live.client.request(&MoveThread { thread, worktree }).await },
            move |desktop, tx, result| {
                if desktop.model.git.mutation_request == Some(ticket) {
                    desktop.model.git.mutation_request = None;
                }
                if let Err(error) = result
                    && !matches!(error, viz_client::Error::Closed(_))
                {
                    desktop.show_toast(
                        tx,
                        "Request failed",
                        Some(viz_client::report(&error)),
                        crate::ui::Tone::Warning,
                    );
                }
                desktop.finish_mutation(Some(tx), true);
            },
        );
        if sent {
            self.model.git.mutation_request = Some(ticket);
        } else {
            self.show_toast(tx, "Offline", None, crate::ui::Tone::Warning);
        }
        self.finish_mutation(Some(tx), true);
    }

    pub(crate) fn on_git_status(
        &mut self,
        request: viz_client::WatchId,
        thread: ThreadId,
        status: GitObservation,
        tx: &mut Tx,
    ) {
        if self
            .model
            .git
            .watch
            .as_ref()
            .is_none_or(|watch| watch.request != request || watch.thread != thread)
        {
            return;
        }
        let status = match status {
            GitObservation::Status(status) => Some(status),
            GitObservation::Stopped => None,
            GitObservation::Failed(error) => {
                self.show_toast(
                    tx,
                    "Git status unavailable",
                    Some(error),
                    crate::ui::Tone::Warning,
                );
                None
            }
        };
        let initial = self.model.git.status.is_none() && status.is_some();
        let branch_changed = self
            .model
            .git
            .status
            .as_ref()
            .and_then(|status| status.branch.as_deref())
            != status.as_ref().and_then(|status| status.branch.as_deref());
        self.model.git.status = status;
        if branch_changed {
            self.model.git.bump_branches_rev();
        }
        if initial {
            self.fetch_git_branches(None);
            if let Some(project) = self.model.project().map(|project| project.path.clone()) {
                self.load_project_checkouts(project);
            }
        }
        self.finish_mutation(Some(tx), true);
    }

    pub(crate) fn apply_git_failed(
        &mut self,
        request: viz_client::WatchId,
        thread: ThreadId,
        error: &viz_client::Error,
        tx: Option<&mut Tx>,
    ) {
        if self
            .model
            .git
            .watch
            .as_ref()
            .is_none_or(|watch| watch.request != request || watch.thread != thread)
        {
            return;
        }
        self.model.git.watch = None;
        self.model.git.status = None;
        // The session keeps the previous checkout watch installed when the
        // replacement is not found. The UI has abandoned that checkout, so
        // release it explicitly instead of leaking a subscription.
        self.session().unwatch_git();
        if let Some(tx) = tx {
            self.show_toast(
                tx,
                "Git status unavailable",
                Some(viz_client::report(error)),
                crate::ui::Tone::Warning,
            );
        }
    }

    /// Loads branches and worktrees for `project` directly over `viz-client`.
    #[expect(
        clippy::too_many_lines,
        reason = "one checkout load fetches branch pages and worktrees as a single snapshot"
    )]
    pub(crate) fn load_project_checkouts(&mut self, project: String) {
        let ticket = self.model.tickets.next();
        self.model
            .cache
            .insert_checkout(project.clone(), AsyncSlot::Loading(ticket));
        let proj = project.clone();
        let proj_done = project.clone();
        let sent = self.spawn_rpc(
            move |live| async move {
                let env = live.environment.clone();
                let res = async {
                    let branches = list_branches(&live.client, &proj).await?;
                    let worktrees = live
                        .client
                        .request(&ListWorktrees {
                            project: proj.clone(),
                        })
                        .await?;
                    Ok::<_, viz_client::Error>(Checkouts {
                        branches,
                        worktrees: worktrees.worktrees,
                    })
                }
                .await
                .map_err(|err| viz_client::report(&err));
                (env, res)
            },
            move |desktop, tx, (env, res)| {
                if desktop.model.connection.environment.as_deref() != Some(env.as_str()) {
                    return;
                }
                if desktop
                    .model
                    .cache
                    .checkouts
                    .get(&proj_done)
                    .and_then(AsyncSlot::ticket)
                    != Some(ticket)
                {
                    return;
                }
                match res {
                    Ok(checkouts) => {
                        desktop
                            .model
                            .cache
                            .insert_checkout(proj_done, AsyncSlot::Ready(checkouts));
                    }
                    Err(error) => {
                        desktop
                            .model
                            .cache
                            .insert_checkout(proj_done, AsyncSlot::Error(error.clone()));
                        desktop.show_toast(
                            tx,
                            "Couldn’t list branches",
                            Some(error),
                            crate::ui::Tone::Danger,
                        );
                    }
                }
            },
        );
        if !sent {
            self.model
                .cache
                .insert_checkout(project, AsyncSlot::Error("Offline".into()));
        }
    }

    fn open_git_branch_picker(&mut self, tx: Option<&mut Tx>) {
        self.model.git.query.clear();
        self.model.git.branch_highlight = None;
        self.model.git.branches = None;
        self.model.git.bump_branches_rev();
        self.widgets.git_query.clear();
        if let Some(tx) = tx {
            tx.focus_when_shown(GIT_BRANCH_SEARCH, false);
            self.fetch_git_branches(None);
            self.finish_mutation(Some(tx), true);
        } else {
            self.fetch_git_branches(None);
            self.finish_mutation(None, true);
        }
    }

    fn fetch_git_branches(&mut self, offset: Option<usize>) {
        let Some(thread) = self
            .model
            .selection
            .selected()
            .filter(|_| self.model.connected())
        else {
            return;
        };
        let Some(project) = self.model.project().map(|project| project.path.clone()) else {
            return;
        };
        let query = self.model.git.query.clone();
        let serial = self.model.tickets.next();
        self.model.git.branch_request = Some(serial);
        let append = offset.is_some();
        let sent = self.spawn_rpc(
            move |live| async move {
                live.client
                    .request(&ListBranches {
                        project,
                        query: Some(query),
                        offset,
                        limit: Some(50),
                    })
                    .await
                    .map_err(|err| viz_client::report(&err))
            },
            move |desktop, tx, res| {
                if desktop.model.selection.selected() != Some(thread)
                    || desktop.model.git.branch_request != Some(serial)
                {
                    return;
                }
                desktop.model.git.branch_request = None;
                match res {
                    Ok(mut page) => {
                        if append && let Some(previous) = desktop.model.git.branches.take() {
                            let mut all = previous.branches;
                            all.append(&mut page.branches);
                            page.branches = all;
                        }
                        desktop.model.git.branches = Some(page);
                        desktop.model.git.bump_branches_rev();
                    }
                    Err(error) => {
                        desktop.model.git.error = Some(error.clone());
                        desktop.show_toast(
                            tx,
                            "Git request failed",
                            Some(error),
                            crate::ui::Tone::Danger,
                        );
                    }
                }
            },
        );
        if !sent {
            self.model.git.branch_request = None;
            self.model.git.error = Some("Offline".into());
        }
    }
}

/// Requests every branch page for `project`.
async fn list_branches(
    client: &viz_client::Client,
    project: &str,
) -> Result<Vec<GitBranch>, viz_client::Error> {
    let mut branches = Vec::new();
    let mut offset = None;
    loop {
        let page = client
            .request(&ListBranches {
                project: project.to_owned(),
                query: None,
                offset,
                limit: None,
            })
            .await?;
        branches.extend(page.branches);
        let Some(next) = page.next else {
            break;
        };
        offset = Some(next);
    }
    Ok(branches)
}
