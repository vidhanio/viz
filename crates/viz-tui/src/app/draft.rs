use std::time::{Duration, Instant};

use viz_client::{
    Ticket,
    draft::{DraftAction, DraftReply, DraftSync, DraftWrite, decode, encode},
    protocol::{
        DraftBody, DraftId, DraftLaunch, DraftTarget, IdempotencyKey, Prompt, ReadDraft, ThreadId,
    },
    time::now_ms,
};

use super::{App, Update};

const SAVE_DELAY: Duration = Duration::from_millis(350);

#[derive(Debug)]
pub enum DraftOutcome {
    Read {
        draft: DraftId,
        body: Option<DraftBody>,
    },
    Saved {
        draft: DraftId,
        ticket: Ticket,
        reply: DraftReply,
    },
    Failed {
        draft: DraftId,
        ticket: Ticket,
        action: &'static str,
        error: String,
    },
}

#[derive(Debug, Default)]
pub struct DraftState {
    sync: DraftSync,
    pub(super) submissions: std::collections::HashMap<IdempotencyKey, super::Submitted>,
    pub(super) retry: Option<(IdempotencyKey, [u8; 32])>,
    pub(super) inherited: DraftLaunch,
    due: Option<Instant>,
}

pub const fn draft_due(app: &App) -> Option<Instant> {
    app.draft.due
}

pub fn track_draft(app: &mut App) {
    if app.draft.sync.open_id().is_none() && app.core.thread().is_none() {
        open_draft(app, DraftId::new());
    }
    app.draft.due = (!is_slash_command(app)).then(|| Instant::now() + SAVE_DELAY);
}

pub fn flush_draft(app: &mut App) {
    if let Some(write) = draft_write(app) {
        send_draft_write(app, write);
    }
}

impl DraftState {
    pub fn awaiting_save(&self) -> bool {
        self.sync
            .open_id()
            .is_some_and(|id| self.sync.local_draft(id).is_some())
    }
}

pub fn draft_write(app: &mut App) -> Option<DraftWrite> {
    app.draft.due = None;
    if is_slash_command(app) {
        return None;
    }
    let id = app.draft.sync.open_id()?;
    let target = match app.core.thread() {
        Some(thread) => DraftTarget::Thread { thread },
        None => DraftTarget::Launch(Box::new(app.settings.draft())),
    };
    debug_assert!(
        app.core
            .thread()
            .is_none_or(|thread| DraftId::for_thread(thread) == id)
    );
    let current = draft_prompt(app);
    match app.draft.sync.save(&current, target, now_ms())? {
        DraftAction::Write(write) => Some(write),
        DraftAction::Read(_) | DraftAction::Show(_) | DraftAction::Merge { .. } => None,
    }
}

pub(super) fn clear_launch_draft(app: &mut App) {
    if app.core.thread().is_none()
        && let Some(id) = app.draft.sync.open_id()
    {
        let write = app.draft.sync.write(id, None, app.core.workspace());
        app.draft.sync.close();
        app.draft.due = None;
        app.draft.inherited = DraftLaunch::default();
        if let Some(write) = write {
            send_draft_write(app, write);
        }
    }
}

pub(super) fn close_draft(app: &mut App) {
    app.draft.sync.close();
    app.draft.due = None;
    app.draft.inherited = DraftLaunch::default();
    app.editor.set_text("");
    app.attachments.clear();
    app.completion = None;
}

pub(super) fn load_draft(app: &mut App, thread: ThreadId) {
    let id = DraftId::for_thread(thread);
    if app.draft.sync.open_id() != Some(id) {
        open_draft(app, id);
    }
}

pub(super) fn load_launch_draft(app: &mut App) {
    if app.core.thread().is_some() || app.draft.sync.open_id().is_some() {
        return;
    }
    let project = app.settings.project.as_deref();
    let newest = app
        .core
        .workspace()
        .draft_summaries()
        .filter_map(|summary| {
            let DraftTarget::Launch(launch) = &summary.target else {
                return None;
            };
            (launch.placement.project.as_deref() == project)
                .then(|| (summary.updated_at, summary.id, (**launch).clone()))
        })
        .max_by_key(|(updated_at, ..)| *updated_at);
    match newest {
        Some((_, id, launch)) => {
            adopt_launch(app, launch);
            open_draft(app, id);
        }
        None => open_draft(app, DraftId::new()),
    }
}

pub(super) fn on_directory(app: &mut App) {
    if app.draft.sync.open_id().is_none() {
        load_launch_draft(app);
        return;
    }
    let workspace = app.core.workspace();
    let action = app.draft.sync.directory(workspace, &draft_prompt(app));
    act(app, action);
}

pub(super) fn on_draft(app: &mut App, outcome: DraftOutcome) {
    let current = draft_prompt(app);
    let action = match outcome {
        DraftOutcome::Read { draft, body } => app.draft.sync.loaded(draft, body, &current),
        DraftOutcome::Saved {
            draft,
            ticket,
            reply,
        } => app.draft.sync.saved(draft, ticket, reply, &current),
        DraftOutcome::Failed {
            draft,
            ticket,
            action,
            error,
        } => {
            if app.draft.sync.failed(draft, ticket) {
                app.on_failed(action, &error);
            }
            None
        }
    };
    act(app, action);
}

pub(super) fn retry_draft_writes(app: &mut App) {
    let writes: Vec<_> = app.draft.sync.reconnect().collect();
    for action in writes {
        act(app, Some(action));
    }
}

pub(super) fn open_draft(app: &mut App, id: DraftId) {
    if app.core.thread().is_none() {
        app.update_core(viz_client::core::Msg::Launch(id));
    }
    let workspace = app.core.workspace();
    let action = app.draft.sync.open(id, workspace, &draft_prompt(app));
    act(app, action);
}

pub(super) fn act(app: &mut App, action: Option<DraftAction>) {
    match action {
        Some(DraftAction::Read(draft)) => read_draft(app, draft),
        Some(DraftAction::Write(write)) => send_draft_write(app, write),
        Some(DraftAction::Show(prompt)) => {
            if app.core.thread().is_none()
                && let Some(DraftTarget::Launch(launch)) = app
                    .draft
                    .sync
                    .open_id()
                    .and_then(|id| app.core.workspace().draft_summary(id))
                    .map(|summary| summary.target.clone())
            {
                adopt_launch(app, *launch);
            }
            show_prompt(app, &prompt);
        }
        Some(DraftAction::Merge { show, write }) => {
            show_prompt(app, &show);
            send_draft_write(app, write);
        }
        None => {}
    }
}

fn show_prompt(app: &mut App, prompt: &Prompt) {
    app.editor.set_draft(decode(prompt));
    app.completion = None;
}

pub(super) fn read_draft(app: &mut App, draft: DraftId) {
    app.fetch("load the draft", move |client| async move {
        let body = client.request(&ReadDraft { draft }).await?;
        Ok(Update::Draft(DraftOutcome::Read { draft, body }))
    });
}

pub(super) fn send_draft_write(app: &App, write: DraftWrite) {
    let (draft, ticket) = (write.id, write.ticket);
    let action = if write.draft.is_none() {
        "discard the draft"
    } else {
        "save the draft"
    };
    let attachments = app.attachments.clone();
    app.fetch_quiet(move |client| async move {
        let outcome = match viz_client::draft::write_draft(&client, write, &attachments).await {
            Ok(reply) => DraftOutcome::Saved {
                draft,
                ticket,
                reply,
            },
            Err(viz_client::Error::Closed(_)) => return Ok(Update::Done),
            Err(error) => DraftOutcome::Failed {
                draft,
                ticket,
                action,
                error: viz_client::report(&error),
            },
        };
        Ok(Update::Draft(outcome))
    });
}

pub(super) fn adopt_launch(app: &mut App, launch: DraftLaunch) {
    let settings = &mut app.settings;
    let inherited = &mut app.draft.inherited;
    let placement = launch.placement;
    let prior = &mut inherited.placement;
    inherit(&mut settings.harness, &mut prior.harness, placement.harness);
    inherit(&mut settings.model, &mut prior.model, placement.model);
    inherit(
        &mut settings.thinking,
        &mut prior.thinking,
        placement.thinking,
    );
    inherit(
        &mut settings.worktree,
        &mut prior.worktree,
        placement.worktree,
    );
    settings.remote_base = launch.remote_base && settings.worktree == inherited.placement.worktree;
    for (id, old) in std::mem::take(&mut inherited.options) {
        if settings.options.get(&id) == Some(&old) {
            settings.options.remove(&id);
        }
    }
    for (id, value) in launch.options {
        if let std::collections::btree_map::Entry::Vacant(slot) = settings.options.entry(id.clone())
        {
            slot.insert(value.clone());
            inherited.options.insert(id, value);
        }
    }
}

pub(super) fn is_slash_command(app: &App) -> bool {
    app.editor.text().trim_start().starts_with('/')
}

pub(super) fn draft_prompt(app: &App) -> Prompt {
    encode(&app.editor.draft())
}

fn inherit<T: Clone + PartialEq>(value: &mut Option<T>, previous: &mut Option<T>, next: Option<T>) {
    if value.is_none() || value == previous {
        value.clone_from(&next);
        *previous = next;
    } else {
        *previous = None;
    }
}
