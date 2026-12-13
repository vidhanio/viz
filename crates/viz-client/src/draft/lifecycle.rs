//! Editor placement, local attachments and asynchronous draft work.
use std::{collections::BTreeMap, time::Duration};

use viz_protocol::{DraftBody, DraftId, DraftWritten, ReadDraft};

use super::{DraftData, DraftWrite, write_draft};
use crate::{
    LiveConnection, SessionId, Ticket, commands,
    placement::{LaunchOverrides, LaunchSettings},
};

/// The visible editor snapshot with its wall-clock timestamp.
#[derive(Debug)]
pub struct Edit {
    /// Text, marks and attachment bytes.
    pub data: DraftData,
    /// Settings for a launch composer.
    pub launch: Option<Box<LaunchSettings>>,
    /// Unix milliseconds of the edit.
    pub now: i64,
    /// Command parsing surface for this editor.
    pub surface: commands::Surface,
}

/// Input from the visible editor or completion of a draft effect.
#[derive(Debug)]
pub enum DraftMsg {
    /// Local storage completed, even if the connection has gone away.
    Local(Box<super::LocalReply>),
    /// The requested pane is now visible.
    Present,
    /// Resume the newest launch for this project, falling back to a fresh id.
    Resume {
        project: Option<String>,
        fresh: DraftId,
        overrides: Box<LaunchOverrides>,
    },
    /// The editor snapshot and launch choices at the time of an edit.
    Edit(Edit),
    /// A debounce timer elapsed.
    Due(DraftId, Ticket),
    /// Clear a discarded or submitted launch.
    Discard(DraftId),
    /// A read completed.
    Loaded {
        draft: DraftId,
        ticket: Ticket,
        session: SessionId,
        result: crate::Result<Option<DraftBody>>,
    },
    /// A write completed.
    Saved {
        draft: DraftId,
        ticket: Ticket,
        session: SessionId,
        result: crate::Result<DraftWritten>,
    },
    /// Finish all outstanding writes before closing.
    Quit,
}

/// Work performed by the frontend.
#[derive(Debug)]
pub enum DraftEffect {
    /// Run on the client machine, independent of the session.
    Local(Box<super::LocalJob>),
    /// Replace the editor contents.
    Show(DraftData),
    /// Apply inherited settings to the displayed launch.
    Launch(Box<LaunchSettings>),
    /// Run a request against the issuing connection.
    Run(Box<Job>),
    /// Wake the fold after the debounce interval.
    Schedule {
        draft: DraftId,
        ticket: Ticket,
        delay: Duration,
    },
    /// Release the previous timer.
    Cancel(DraftId, Ticket),
    /// Display a rejected request.
    Failed(String),
    /// All changes have been acknowledged.
    Exit,
}

/// An issued draft request.
#[derive(Debug)]
pub enum Job {
    /// Fetch a saved prompt.
    Read(DraftId, Ticket),
    /// Persist a prompt or delete it.
    Write(DraftWrite),
}
impl Job {
    /// Return the result to the fold, including the actual connection identity.
    pub async fn run(self, live: LiveConnection) -> DraftMsg {
        let session = live.session;
        match self {
            Self::Read(draft, ticket) => DraftMsg::Loaded {
                draft,
                ticket,
                session,
                result: live.client.request(&ReadDraft { draft }).await,
            },
            Self::Write(write) => DraftMsg::Saved {
                draft: write.id,
                ticket: write.ticket,
                session,
                result: write_draft(&live.client, write).await,
            },
        }
    }
}

/// Timer handles owned by the frontend runtime.
#[derive(Debug, Default)]
pub struct DraftTasks {
    timers: BTreeMap<(DraftId, Ticket), tokio::task::AbortHandle>,
    store: Option<super::Store>,
}
impl DraftTasks {
    /// Attach the local database to this frontend's task runner.
    #[must_use]
    pub const fn new(store: super::Store) -> Self {
        Self {
            timers: BTreeMap::new(),
            store: Some(store),
        }
    }

    /// Run draft requests and timers on the frontend session runtime.
    pub fn perform(
        &mut self,
        effect: DraftEffect,
        handle: &crate::SessionHandle,
        core: &crate::core::Core,
        send: impl FnOnce(DraftMsg) + Send + 'static,
    ) {
        match effect {
            DraftEffect::Local(job) => {
                if let (Some(rt), Some(store)) = (handle.runtime(), self.store.clone()) {
                    rt.spawn(async move {
                        send(job.run(&store).await);
                    });
                }
            }
            DraftEffect::Schedule {
                draft,
                ticket,
                delay,
            } => {
                let Some(rt) = handle.runtime() else { return };
                self.timers.insert(
                    (draft, ticket),
                    rt.spawn(async move {
                        tokio::time::sleep(delay).await;
                        send(DraftMsg::Due(draft, ticket));
                    })
                    .abort_handle(),
                );
            }
            DraftEffect::Cancel(id, ticket) => {
                if let Some(task) = self.timers.remove(&(id, ticket)) {
                    task.abort();
                }
            }
            DraftEffect::Run(job) => {
                if let (Some(rt), Some(live)) = (
                    handle.runtime(),
                    handle.live().filter(|live| core.is_current(live.session)),
                ) {
                    rt.spawn(async move {
                        send(job.run(live).await);
                    });
                }
            }
            DraftEffect::Exit
            | DraftEffect::Launch(_)
            | DraftEffect::Failed(_)
            | DraftEffect::Show(_) => {}
        }
    }
}
