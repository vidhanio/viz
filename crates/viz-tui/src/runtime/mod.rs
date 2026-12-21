//! Interactive terminal runtime: terminal ownership, fleet subscription loop,
//! and async job orchestration around the pure TEA [`App`].

mod attachments;
mod attachments_io;
mod commands;
mod jobs;
mod startup;
mod timers;
mod workflows;

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    io,
};

use crossterm::event::Event;
use futures_util::{Stream, StreamExt as _};
use ratatui::{Terminal, backend::Backend};
use tokio::task::JoinSet;
use viz_app::{Drafts, EnvId, ThreadKey, protocol::ThreadId};
use viz_client::FleetClient;
use viz_config::StateRoot;

pub use self::startup::{run, run_with, run_with_images};
use self::{jobs::Done, startup::EditorHost};
use crate::{
    App, Msg,
    images::{AttachmentKey, Images},
};

struct Runtime<B: Backend<Error = io::Error>> {
    fleet: FleetClient,
    drafts: Drafts,
    root: StateRoot,
    app: App,
    editor: EditorHost,
    terminal: Terminal<B>,
    jobs: JoinSet<Done>,
    images: Images,
    // An initial prompt retry must address the very same thread on the daemon.
    launch_ids: BTreeMap<EnvId, ThreadId>,
    // Tabs whose thread views should remain open.
    desired: BTreeSet<ThreadKey>,
    // Only the initial startup handoff may wait for a connection.
    handoff: bool,
    attachment_queue: VecDeque<(AttachmentKey, u64)>,
    attachment_pending: BTreeMap<AttachmentKey, u64>,
    attachment_failed: BTreeSet<AttachmentKey>,
    attachment_active: usize,
    attachment_next_token: u64,
    attachment_active_thread: Option<ThreadKey>,
    mention_inflight: Option<u64>,
    mention_pending: Option<commands::BrowseRequest>,
    search_inflight: Option<u64>,
    search_pending: Option<workflows::SearchRequest>,
}

impl<B: Backend<Error = io::Error>> Drop for Runtime<B> {
    fn drop(&mut self) {
        self.fleet.shutdown();
    }
}

impl<B: Backend<Error = io::Error> + Send + 'static> Runtime<B> {
    pub(super) fn startup(
        &mut self,
        env: EnvId,
        thread: Option<ThreadId>,
        prompt: Option<String>,
    ) -> anyhow::Result<()> {
        let prompt = prompt.filter(|text| !text.trim().is_empty());
        if let Some(id) = thread {
            let key = ThreadKey::new(env, id);
            let existing = self.drafts.text(&key).to_owned();
            if let Some(prompt) = prompt
                && let Some(merged) = startup::merge_prompt(&existing, &prompt)
            {
                let _revision = self.drafts.set_text(&key, merged);
                self.persist();
                if !existing.is_empty() {
                    self.app.notice = "CLI prompt merged with existing draft".into();
                }
            }
            self.handoff = true;
            let _quit = self.dispatch(Msg::Open(key))?;
            self.handoff = false;
            return Ok(());
        }
        let existing = self.drafts.new_text(&env).to_owned();
        let Some(prompt) = prompt else {
            let _quit = self.dispatch(Msg::Restore(existing))?;
            self.sync_attachments_to_app();
            return Ok(());
        };
        let fresh = !self.drafts.is_new_dirty(&env);
        let merged = if fresh {
            let _revision = self.drafts.set_new_text(&env, prompt.clone());
            self.persist();
            prompt
        } else if let Some(merged) = startup::merge_prompt(&existing, &prompt) {
            let _revision = self.drafts.set_new_text(&env, merged.clone());
            self.persist();
            self.app.notice = "CLI prompt merged with existing draft".into();
            merged
        } else {
            existing
        };
        let _quit = self.dispatch(Msg::Restore(merged))?;
        self.sync_attachments_to_app();
        if fresh {
            let _quit = self.dispatch(Msg::StartupLaunch)?;
        }
        Ok(())
    }

    pub(super) async fn listen<S>(&mut self, events: S) -> anyhow::Result<()>
    where
        S: Stream<Item = io::Result<Event>> + Send + 'static,
    {
        let mut events = Box::pin(events);
        let mut changes = self.fleet.subscribe();
        let mut notices = self.fleet.subscribe_notices();
        let mut notices_open = true;
        loop {
            let state = changes.borrow_and_update().clone();
            let effects = self.app.reduce(Msg::Refresh, &state);
            if self.apply_effects(effects)? {
                break;
            }
            let mut geometry = crate::Geometry::default();
            let app = &self.app;
            let drafts = &self.drafts;
            let images = &self.images;
            self.terminal
                .draw(|frame| geometry = app.view_with(frame, &state, drafts, images))?;
            self.sync_attachments(&geometry);
            let effects = self.app.reduce(Msg::Rendered(geometry), &state);
            if self.apply_effects(effects)? {
                break;
            }
            let msg = tokio::select! {
                event = events.next() => match event {
                    Some(event) => Msg::Input(event?),
                    None => break,
                },
                change = changes.changed() => {
                    change?;
                    continue;
                }
                notice = notices.recv(), if notices_open => match notice {
                    Ok(notice) => Msg::Notice(notice.notice.message),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => Msg::Refresh,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        notices_open = false;
                        Msg::Refresh
                    }
                },
                Some(result) = self.jobs.join_next() => match result {
                    Ok(done) => {
                        self.completed(done)?;
                        continue;
                    }
                    Err(error) => Msg::Notice(error.to_string()),
                },
            };
            if self.dispatch(msg)? {
                break;
            }
        }
        Ok(())
    }

    fn persist(&mut self) {
        if let Err(error) = self.drafts.save(&self.root) {
            self.app.notice = error.to_string();
        }
    }

    fn restore(&mut self) {
        let text = self.app.active().map_or_else(
            || self.drafts.new_text(&self.app.env),
            |key| self.drafts.text(key),
        );
        let effects = self
            .app
            .reduce(Msg::Restore(text.to_owned()), &self.fleet.state());
        if let Err(error) = self.apply_effects(effects) {
            self.app.notice = error.to_string();
        }
        self.sync_attachments_to_app();
    }
}
