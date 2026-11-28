//! Apply project RPC results while rejecting stale palette responses.

use viz_client::protocol::CloneState;

use super::{CLONE_INTERVAL, back, browse, open_project, page, page_mut};
use crate::{
    effects::Effect,
    model::{
        Model,
        projects::{Destination, PagePhase, ProjectReply, ProjectView},
    },
    update::{palette, selection::select_thread},
};

pub(in crate::update) fn reply(
    model: &mut Model,
    request: crate::model::Ticket,
    result: Result<ProjectReply, String>,
    effects: &mut Vec<Effect>,
) {
    let valid = if let Some(current) = page_mut(model)
        .filter(|page| matches!(page.phase, PagePhase::Request { ticket, .. } if ticket == request))
    {
        current.phase = PagePhase::Idle;
        true
    } else {
        model.palette.open
            && model.palette.pages.stack.is_empty()
            && Some(request) == model.palette.pages.request
            && model.palette.pages.request.take().is_some()
    };
    if !valid {
        return;
    }
    let result = match result {
        Ok(result) => result,
        Err(error) => {
            if let Some(current) = page_mut(model) {
                current.error = Some(error);
            } else {
                effects.push(Effect::Toast {
                    title: "Project request failed".into(),
                    detail: Some(error),
                    tone: crate::ui::Tone::Danger,
                });
            }
            return;
        }
    };
    match result {
        ProjectReply::Added(project) => {
            effects.push(Effect::Animate);
            open_project(model, &project, effects);
        }
        ProjectReply::Updated(project) => match page(model).map(|page| &page.view) {
            Some(ProjectView::Folders(Destination::Add)) => {
                effects.push(Effect::Animate);
                open_project(model, &project, effects);
            }
            Some(
                ProjectView::Edit { .. }
                | ProjectView::Folders(Destination::Additional(_))
                | ProjectView::Color { .. },
            ) => {
                effects.push(Effect::Animate);
                back(model, effects);
            }
            _ => {}
        },
        ProjectReply::Removed | ProjectReply::Promoted => {
            effects.push(Effect::Animate);
            palette::close(model, effects);
        }
        ProjectReply::Imported(thread) => {
            effects.push(Effect::Animate);
            palette::close(model, effects);
            select_thread(model, thread, effects);
        }
        ProjectReply::Directory(path) => {
            if page(model).is_some_and(|page| page.view == ProjectView::NewFolder) {
                effects.push(Effect::Animate);
                back(model, effects);
            }
            browse(model, path, effects);
        }
        ProjectReply::Clone(status) => {
            let due = model.palette.pages.clock + CLONE_INTERVAL.as_secs_f64();
            if let Some(page) = page_mut(model) {
                if matches!(status.state, CloneState::Running { .. }) {
                    page.phase = PagePhase::Polling(due);
                    effects.push(Effect::WakeAfter(CLONE_INTERVAL));
                }
                page.data = Some(ProjectReply::Clone(status));
            }
        }
        ProjectReply::Sessions(reply) => merge_sessions(model, reply),
        result @ ProjectReply::Folders(_) => {
            if let Some(page) = page_mut(model) {
                page.data = Some(result);
            }
        }
    }
}

fn merge_sessions(model: &mut Model, mut reply: viz_client::protocol::HarnessSessions) {
    if let Some(page) = page_mut(model) {
        if let Some(ProjectReply::Sessions(previous)) = &mut page.data {
            previous
                .sessions
                .retain(|session| !reply.sessions.iter().any(|next| next.id == session.id));
            previous.sessions.append(&mut reply.sessions);
            previous.next = reply.next;
        } else {
            page.data = Some(ProjectReply::Sessions(reply));
        }
    }
}
