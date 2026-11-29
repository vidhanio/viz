//! Pure Git interaction and request coordination.

use viz_client::protocol::{GitStatus, ThreadId, WorktreeTarget};

use crate::{
    effects::{
        EditSync, EditTarget, Effect, ServerEffect,
        git::{Reply, Request},
    },
    model::{
        Model,
        git::{GitState, Popup},
    },
};

/// Element key of the Git branch picker search input.
pub const GIT_BRANCH_SEARCH: &str = "git-branch-search";

#[derive(Debug, Clone)]
pub enum GitMsg {
    ToggleDetails,
    Popup(Option<Popup>),
    Search(String),
    MoreBranches,
    HighlightBranch(String),
    NewWorktree,
    RemoteBase,
    ChooseBranch {
        name: String,
        upstream: Option<String>,
        create: bool,
    },
    Request(Request),
    Status(crate::model::Ticket, ThreadId, Option<GitStatus>),
    Reply {
        thread: ThreadId,
        serial: crate::model::Ticket,
        result: Result<Reply, String>,
    },
}

pub(super) fn reconcile(model: &mut Model, effects: &mut Vec<Effect>) {
    let next = model
        .selection
        .selected()
        .filter(|_| model.connected())
        .and_then(|id| {
            let project = model.project().filter(|project| project.git)?;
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
    if next == model.git.watch {
        return;
    }
    let thread = next
        .as_ref()
        .or(model.git.watch.as_ref())
        .map(|(id, _)| *id);
    let serial = model.ticket();
    let branches_rev = model.git.branches_rev.wrapping_add(1);
    model.git = GitState {
        generation: next.as_ref().map(|_| serial),
        watch: next,
        branches_rev,
        ..GitState::default()
    };
    if let Some(thread) = thread.filter(|_| model.connected()) {
        effects.push(Effect::Server(ServerEffect::Git {
            thread,
            serial,
            request: Request::Watch(model.git.watch.as_ref().map(|(id, _)| *id)),
        }));
    }
}

fn send(model: &mut Model, request: Request, effects: &mut Vec<Effect>) {
    let Some(thread) = model.selection.selected().filter(|_| model.connected()) else {
        return;
    };
    let serial = model.ticket();
    match &request {
        Request::Watch(_) => unreachable!("watch is reconciled separately"),
        Request::Branches { .. } => model.git.branch_request = Some(serial),
        Request::Init(_) => {
            if model.busy() || model.git.mutation_request.is_some() {
                return;
            }
            model.git.mutation_request = Some(serial);
            model.git.error = None;
        }
    }
    effects.push(Effect::Server(ServerEffect::Git {
        thread,
        serial,
        request,
    }));
}

fn branches(model: &mut Model, offset: Option<usize>, effects: &mut Vec<Effect>) {
    if let Some(project) = model.project() {
        send(
            model,
            Request::Branches {
                project: project.path.clone(),
                query: model.git.query.clone(),
                offset,
            },
            effects,
        );
    }
}

fn choose_branch(
    model: &mut Model,
    name: String,
    upstream: Option<&str>,
    create: bool,
    effects: &mut Vec<Effect>,
) {
    let Some(thread) = model
        .selection
        .selected()
        .filter(|_| model.connected() && !model.busy() && model.git.mutation_request.is_none())
    else {
        return;
    };
    let remote_base = model.git.remote_base;
    model.git.popup = None;
    model.git.query.clear();
    model.git.branch_highlight = None;
    effects.push(Effect::SyncEdit(EditSync::Clear(EditTarget::GitQuery)));
    effects.push(super::selection::focus_draft());
    let base = if create {
        model
            .git
            .status
            .as_ref()
            .and_then(|status| status.branch.clone())
    } else if remote_base {
        let branches = model
            .git
            .branches
            .as_ref()
            .map_or(&[][..], |page| page.branches.as_slice());
        let Some(remote) = crate::model::git::remote_branch_counterpart(&name, upstream, branches)
        else {
            effects.push(Effect::Toast {
                title: format!("No remote branch for {name}"),
                detail: Some("Turn off Start from remote or pick a tracked branch.".into()),
                tone: crate::ui::Tone::Neutral,
            });
            return;
        };
        Some(remote)
    } else {
        Some(name.clone())
    };
    effects.push(Effect::Server(ServerEffect::Move {
        thread,
        worktree: WorktreeTarget::New {
            base,
            branch: create.then_some(name),
        },
    }));
}

fn accept_reply(
    model: &mut Model,
    serial: crate::model::Ticket,
    result: Result<Reply, String>,
    effects: &mut Vec<Effect>,
) {
    let current = [model.git.branch_request, model.git.mutation_request];
    if !current.contains(&Some(serial)) {
        return;
    }
    if model.git.mutation_request == Some(serial) {
        model.git.mutation_request = None;
    } else {
        model.git.branch_request = None;
    }
    match result {
        Ok(Reply::Branches { mut page, append }) => {
            if append && let Some(previous) = model.git.branches.take() {
                let mut all = previous.branches;
                all.append(&mut page.branches);
                page.branches = all;
            }
            model.git.branches = Some(page);
            model.git.bump_branches_rev();
        }
        Ok(Reply::Done) => {
            model.git.error = None;
            effects.push(Effect::Toast {
                title: "Git repository initialized".into(),
                detail: None,
                tone: crate::ui::Tone::Neutral,
            });
        }
        Err(error) => {
            model.git.error = Some(error.clone());
            effects.push(Effect::Toast {
                title: "Git request failed".into(),
                detail: Some(error),
                tone: crate::ui::Tone::Danger,
            });
        }
    }
}

pub(super) fn update(model: &mut Model, msg: GitMsg) -> Vec<Effect> {
    let mut effects = Vec::new();
    match msg {
        GitMsg::ToggleDetails => {
            model.panels.details_open = !model.panels.details_open;
            model.git.popup = None;
        }
        GitMsg::Popup(popup) => {
            if popup.is_some() {
                model.composer.open_picker = None;
            }
            model.git.popup = popup;
            model.git.error = None;
            if popup == Some(Popup::Branch) {
                open_branch_picker(model, &mut effects);
            } else {
                model.git.query.clear();
                model.git.branch_highlight = None;
                model.git.bump_branches_rev();
                effects.push(Effect::SyncEdit(EditSync::Clear(EditTarget::GitQuery)));
            }
        }
        GitMsg::HighlightBranch(key) => {
            if model.git.branch_highlight.as_ref() != Some(&key) {
                model.git.branch_highlight = Some(key);
                model.git.bump_branches_rev();
            }
        }
        GitMsg::Search(query) => {
            model.git.branch_highlight = None;
            model.git.query = query;
            model.git.branches = None;
            model.git.bump_branches_rev();
            branches(model, None, &mut effects);
        }
        GitMsg::MoreBranches => {
            if model.git.branch_request.is_none()
                && let Some(offset) = model.git.branches.as_ref().and_then(|page| page.next)
            {
                model.git.bump_branches_rev();
                branches(model, Some(offset), &mut effects);
            }
        }
        GitMsg::NewWorktree => {
            model.composer.open_picker = None;
            model.git.popup = Some(Popup::Branch);
            open_branch_picker(model, &mut effects);
        }
        GitMsg::RemoteBase => model.git.remote_base = !model.git.remote_base,
        GitMsg::ChooseBranch {
            name,
            upstream,
            create,
        } => choose_branch(model, name, upstream.as_deref(), create, &mut effects),
        GitMsg::Request(request) => send(model, request, &mut effects),
        GitMsg::Status(generation, thread, status)
            if model.git.generation == Some(generation)
                && model
                    .git
                    .watch
                    .as_ref()
                    .is_some_and(|(id, _)| *id == thread) =>
        {
            let initial = model.git.status.is_none() && status.is_some();
            let branch_changed = model.git.status.as_ref().and_then(|s| s.branch.as_deref())
                != status.as_ref().and_then(|s| s.branch.as_deref());
            model.git.status = status;
            if branch_changed {
                model.git.bump_branches_rev();
            }
            if initial {
                branches(model, None, &mut effects);
                if let Some(project) = model.project() {
                    super::load_checkouts(model, project.path.clone(), &mut effects);
                }
            }
        }
        GitMsg::Reply {
            thread,
            serial,
            result,
        } if model.selection.selected() == Some(thread) => {
            accept_reply(model, serial, result, &mut effects);
        }
        GitMsg::Reply { .. } | GitMsg::Status(..) => {}
    }
    effects
}

fn open_branch_picker(model: &mut Model, effects: &mut Vec<Effect>) {
    model.git.query.clear();
    model.git.branch_highlight = None;
    model.git.branches = None;
    model.git.bump_branches_rev();
    effects.push(Effect::SyncEdit(EditSync::Clear(EditTarget::GitQuery)));
    effects.push(Effect::Focus {
        key: GIT_BRANCH_SEARCH,
        select_all: false,
        when_shown: true,
    });
    branches(model, None, effects);
}
