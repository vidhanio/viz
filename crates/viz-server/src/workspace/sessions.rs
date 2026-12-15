//! ACP sessions: open, configure, persist, and agent environment.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use sqlx::SqliteConnection;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use viz_protocol::{
    ConfigOption, DependentOption, OptionChange, OptionRole, OptionValue, SetupFailure,
    SetupFailureReason, ThreadId,
};

use super::{
    Workspace,
    harnesses::Catalogs,
    runs::{Configuration, ControlRun, SwitchRun},
    segments,
    threads::{self, Binding, SavedSession, StoredThread},
};
use crate::{
    acp::{Desired, Housekeeping, OpenSession, Session, SessionSnapshot, housekeep},
    error::Error,
    workspace::{
        StoredId,
        threads::{Labels, observed, on_run_end},
    },
};

pub(super) struct SessionSlot {
    pub(super) current: Option<Session>,
    sent_title: Option<String>,
    updates: Option<watch::Receiver<()>>,
    control: watch::Sender<Option<viz_acp::SessionControl>>,
    events: viz_acp::ClientEvents,
}

impl SessionSlot {
    pub(super) fn new(
        events: viz_acp::ClientEvents,
    ) -> (Self, watch::Receiver<Option<viz_acp::SessionControl>>) {
        let (control, control_rx) = watch::channel(None);
        (
            Self {
                current: None,
                sent_title: None,
                updates: None,
                control,
                events,
            },
            control_rx,
        )
    }

    /// Releases the session, telling the harness it is closed here.
    pub(super) async fn close(&mut self) {
        self.sent_title = None;
        self.updates.take();
        self.control.send_replace(None);
        if let Some(session) = self.current.take() {
            session.close().await;
        }
    }

    pub(super) async fn changed(&mut self) -> bool {
        let (Some(updates), Some(session)) = (&mut self.updates, &self.current) else {
            return std::future::pending().await;
        };
        tokio::select! {
            () = session.closed() => {
                self.updates.take();
                true
            }
            changed = updates.changed() => changed.is_ok(),
        }
    }
}

/// What opening a session made of the thread's current segment.
#[derive(Debug, Clone, Copy)]
pub(super) enum Opened {
    /// The segment's own session, restored.
    Restored,
    /// A new session, which has not seen the thread's history.
    Fresh,
}

impl Workspace {
    /// Opens the thread's ACP session and records a durable setup failure when
    /// preparation fails. Prompt launches and background preparation share
    /// this boundary, so both leave the same actionable state.
    pub(super) async fn session<'slot>(
        self: &Arc<Self>,
        thread: ThreadId,
        slot: &'slot mut SessionSlot,
        cancel: &CancellationToken,
    ) -> Result<Bound<'slot>, Error> {
        match self.open_session(thread, slot, cancel).await {
            Ok(bound) => Ok(bound),
            Err(error) => {
                if !cancel.is_cancelled() {
                    tracing::warn!(
                        %thread,
                        error = %viz_rpc::Report(&error),
                        "ACP thread setup failed"
                    );
                    // The durable failure is the actionable outcome; if
                    // recording it fails, log and report that failure instead
                    // of the setup error.
                    if let Err(record) = self
                        .record_setup_failure(thread, setup_failure(&error))
                        .await
                    {
                        tracing::error!(
                            %thread,
                            error = %viz_rpc::Report(&record),
                            "recording ACP setup failure"
                        );
                        return Err(record);
                    }
                }
                Err(error)
            }
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "opening a session handles restore, spawn, fallback, and adoption"
    )]
    async fn open_session<'slot>(
        self: &Arc<Self>,
        thread: ThreadId,
        slot: &'slot mut SessionSlot,
        cancel: &CancellationToken,
    ) -> Result<Bound<'slot>, Error> {
        let Binding {
            harness,
            checkout,
            additional_directories,
            session,
            ..
        } = self
            .db
            .read(async move |db| Ok(StoredThread::require(db, thread).await?.into_binding()))
            .await?;
        if slot.current.as_ref().is_some_and(Session::is_alive) {
            return Ok(Bound {
                session: slot.current.as_mut().expect("checked live session"),
                harness,
                desired: session.desired,
            });
        }
        if let Some(session) = &slot.current
            && session.has_idle_updates().await
        {
            return Err(Error::unavailable(
                "ACP output must settle before reopening the session",
            ));
        }
        slot.close().await;
        let (_, config) = self.harness(Some(&harness))?;
        let mut setup = self.tools.setup(thread, Path::new(&checkout.cwd));
        setup.additional_directories = additional_directories
            .into_iter()
            .map(PathBuf::from)
            .collect();
        let operation = session
            .restorable
            .as_deref()
            .map_or(OpenSession::New, |id| OpenSession::Restore { id });
        let running = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(Error::from(viz_acp::Error::Cancelled)),
            result = Session::open(viz_acp::SessionLaunch {
                harnesses: &self.harness_processes,
                config,
                setup,
                operation,
                events: slot.events.clone(),
            }) => result?,
        };
        let setup = async {
            let fell_back = running.fell_back();
            tracing::info!(%thread, session = running.id(), ?operation, fell_back, "opened ACP session");
            let restorable = running.is_restorable().then(|| running.id().to_owned());
            let opened = match operation {
                OpenSession::Restore { .. } if !fell_back => Opened::Restored,
                OpenSession::Restore { .. } | OpenSession::New => Opened::Fresh,
            };
            if matches!(opened, Opened::Fresh) || restorable != session.restorable {
                self.record_session(thread, opened, restorable).await?;
            }
            let desired = running
                .restore(&session.desired, session.selection.as_ref())
                .await?;
            let updates = running.watch();
            self.persist_configured_session(thread, &harness, &running, &desired)
                .await?;
            Ok((desired, updates))
        };
        let result = tokio::select! {
            biased;
            () = cancel.cancelled() => Err(Error::from(viz_acp::Error::Cancelled)),
            result = setup => result,
        };
        let (desired, updates) = match result {
            Ok(setup) => setup,
            Err(error) => {
                running.disconnect().await;
                return Err(error);
            }
        };
        slot.updates = Some(updates);
        slot.control.send_replace(Some(running.control()));
        slot.current = Some(running);
        self.title_session(thread, slot).await?;
        let session_ref = slot.current.as_mut().expect("installed session");
        Ok(Bound {
            session: session_ref,
            harness,
            desired,
        })
    }

    /// Records the session that opened for `thread`, restorable under
    /// `restorable` when the harness can restore it.
    pub(super) async fn record_session(
        &self,
        thread: ThreadId,
        opened: Opened,
        restorable: Option<String>,
    ) -> Result<(), Error> {
        self.db
            .write(async move |tx| match opened {
                Opened::Fresh => segments::fresh(tx, thread, restorable.as_deref()).await,
                Opened::Restored => segments::rebind(tx, thread, restorable.as_deref()).await,
            })
            .await
    }

    /// Moves `thread` to the switch's harness: its session ends, and the next
    /// one starts there with the switch's changes, as a launch would start it.
    /// Returns whether the switch applied: `false` when it was no longer
    /// queued, as when its thread was deleted.
    pub(super) async fn switch_harness(
        self: &Arc<Self>,
        thread: ThreadId,
        slot: &mut SessionSlot,
        switch: SwitchRun,
    ) -> Result<bool, Error> {
        slot.close().await;
        self.db
            .write(async move |tx| {
                let SwitchRun {
                    run,
                    harness,
                    changes,
                } = switch;
                if !run.complete(tx).await? {
                    return Ok(false);
                }
                let thread_key = thread.stored();
                sqlx::query!(
                    "UPDATE threads SET harness = ?2, setup_failure_reason = NULL,
                        setup_failure_detail = NULL
                     WHERE id = ?1",
                    thread_key,
                    harness,
                )
                .execute(&mut **tx)
                .await?;
                segments::end(tx, thread).await?;
                let session = SavedSession {
                    desired: changes
                        .into_iter()
                        .map(|change| (change.option, change.value))
                        .collect(),
                    ..SavedSession::default()
                };
                session.relabel(tx, thread).await?;
                threads::save_session(tx, thread, &session).await?;
                Ok(true)
            })
            .await
    }

    /// Applies a configure run's changes to the thread's session, returning
    /// what to persist with the run's outcome.
    pub(super) async fn configure_session(
        self: &Arc<Self>,
        thread: ThreadId,
        slot: &mut SessionSlot,
        cancel: &CancellationToken,
        configuration: Configuration,
    ) -> Result<Configured, Error> {
        let bound = self.session(thread, slot, cancel).await;
        let (snapshot, outcome) = match bound {
            Ok(Bound {
                session,
                harness,
                desired,
            }) => {
                let outcome = tokio::select! {
                    biased;
                    () = cancel.cancelled() => Err(Error::unavailable("ACP configuration cancelled")),
                    result = session.configure(&configuration.changes, desired) => result.map_err(Error::from),
                };
                match session.snapshot().await {
                    Ok(snapshot) => (Some((harness, snapshot)), outcome),
                    Err(error) => (None, outcome.and(Err(error.into()))),
                }
            }
            Err(error) => (None, Err(error)),
        };
        if let Some((harness, snapshot)) = &snapshot {
            self.catalog.learn(harness, snapshot).await?;
        }
        let desired = outcome.as_ref().ok().cloned();
        Ok(Configured {
            outcome: outcome.map(|_| ()),
            session: ConfiguredSession { snapshot, desired },
        })
    }

    async fn persist_configured_session(
        self: &Arc<Self>,
        thread: ThreadId,
        harness: &str,
        session: &Session,
        desired: &Desired,
    ) -> Result<(), Error> {
        let snapshot = session.snapshot().await?;
        self.catalog.learn(harness, &snapshot).await?;
        let desired = desired.clone();
        let ws = Arc::clone(self);
        self.db
            .write(async move |tx| {
                persist_snapshot(tx, thread, snapshot, Some(&desired), &ws.catalog).await?;
                Ok(())
            })
            .await
    }

    /// Publishes a setup failure durably and reflects it in the thread's
    /// lifecycle.
    async fn record_setup_failure(
        self: &Arc<Self>,
        thread: ThreadId,
        failure: SetupFailure,
    ) -> Result<(), Error> {
        self.db
            .write(async move |tx| {
                threads::record_setup_failure(tx, thread, &failure).await?;
                let (current, _) = threads::lifecycle(tx, thread).await?;
                let next = on_run_end(&current, tx.is_watched(thread));
                threads::save_lifecycle(tx, thread, &next).await?;
                Ok(())
            })
            .await
    }

    pub(super) async fn refresh_session(
        self: &Arc<Self>,
        thread: ThreadId,
        slot: &SessionSlot,
    ) -> Result<(), Error> {
        let Some(session) = slot.current.as_ref() else {
            return Ok(());
        };
        let snapshot = session.snapshot().await?;
        let ws = Arc::clone(self);
        self.db
            .write(async move |tx| {
                persist_snapshot(tx, thread, snapshot, None, &ws.catalog).await?;
                Ok(())
            })
            .await
    }
}

impl Workspace {
    /// Deletes the saved harness session after its owning task has closed it.
    pub(super) fn housekeep(self: &Arc<Self>, binding: &Binding, command: Housekeeping) {
        let Some(saved) = SavedRef::of(binding) else {
            return;
        };
        let ws = Arc::clone(self);
        self.jobs
            .spawn(async move { ws.housekeep_saved(&saved, command).await });
    }

    /// Applies `command` to the thread's saved session through a short-lived
    /// harness process.
    pub(super) async fn housekeep_now(&self, binding: &Binding, command: Housekeeping) {
        if let Some(saved) = SavedRef::of(binding) {
            self.housekeep_saved(&saved, command).await;
        }
    }

    async fn housekeep_saved(&self, saved: &SavedRef, command: Housekeeping) {
        let Some(config) = self.harnesses.get(&saved.harness) else {
            return;
        };
        let id = &saved.session;
        match housekeep(&self.harness_processes, config, &saved.cwd, id, command).await {
            Ok(done) => {
                tracing::debug!(session = %id, ?command, done, "ACP session housekeeping");
            }
            Err(error) => {
                tracing::warn!(session = %id, ?command, error = &error as &dyn std::error::Error, "ACP session housekeeping");
            }
        }
    }

    /// Names the thread's open session after the user's title.
    pub(super) async fn title_session(
        &self,
        thread: ThreadId,
        slot: &mut SessionSlot,
    ) -> Result<(), Error> {
        let Some(session) = slot.current.as_ref().filter(|session| session.is_alive()) else {
            return Ok(());
        };
        let title = self
            .db
            .read(async move |db| {
                let id = thread.stored();
                Ok(sqlx::query_scalar!(
                    "SELECT title FROM threads WHERE id = ?1 AND user_title = 1",
                    id
                )
                .fetch_optional(db)
                .await?)
            })
            .await?;
        if title != slot.sent_title {
            if let Some(title) = &title
                && let Err(error) = session.set_title(title).await
            {
                tracing::warn!(%thread, error = &error as &dyn std::error::Error, "naming the ACP session");
                return Ok(());
            }
            slot.sent_title = title;
        }
        Ok(())
    }
}

pub(super) struct Bound<'slot> {
    pub(super) session: &'slot mut Session,
    harness: String,
    desired: Desired,
}

/// The result of applying a configure run's changes, before their outcome
/// and snapshot commit together with the run's settlement.
pub(super) struct Configured {
    pub(super) outcome: Result<(), Error>,
    pub(super) session: ConfiguredSession,
}

/// What a configure run left its session holding.
pub(super) struct ConfiguredSession {
    snapshot: Option<(String, SessionSnapshot)>,
    /// What the session now holds, when the changes applied.
    desired: Option<Desired>,
}

impl ConfiguredSession {
    /// Settles `run`, failed with `error` if it has one, and saves the
    /// session it left in the same commit. Returns whether `run` was still
    /// queued; a run already settled or deleted saves nothing.
    pub(super) async fn settle(
        self,
        db: &mut SqliteConnection,
        run: ControlRun,
        error: Option<&str>,
        catalogs: &Catalogs,
    ) -> Result<bool, Error> {
        let settled = match error {
            None => run.complete(db).await?,
            Some(error) => run.fail(db, error).await?,
        };
        let Some(record) = StoredThread::find(db, run.thread())
            .await?
            .filter(|_| settled)
        else {
            return Ok(settled);
        };
        let mut saved = record.saved_session();
        if let Some(desired) = &self.desired {
            saved.adopt(desired);
        }
        match self.snapshot {
            Some((_, snapshot)) => saved.save_snapshot(db, &record, snapshot, catalogs).await?,
            None => saved.relabel(db, run.thread()).await?,
        }
        Ok(true)
    }
}

impl Configuration {
    /// Validates this configuration against the options at its position in
    /// the queue. A configure request behind a pending harness switch is
    /// refused: the new harness's session has not reported its options yet.
    pub(super) async fn validate(
        &self,
        db: &mut SqliteConnection,
        record: &StoredThread,
    ) -> Result<(), Error> {
        if self.harness.is_none() {
            let pending = Self::pending(db, record.id).await?;
            if pending.iter().any(|batch| batch.harness.is_some()) {
                return Err(Error::invalid(
                    "the thread is switching harness; configure it once the switch applies",
                ));
            }
            let session = record.saved_session();
            let mut options = session.shown_options(&pending);
            for change in &self.changes {
                if !project_option(&mut options, change) {
                    return Err(Error::invalid(format!(
                        "invalid value for option {}",
                        change.option
                    )));
                }
            }
        }
        Ok(())
    }
}

/// Applies `change` to `options`. A new model brings the thinking levels its
/// choice carries in the stored options, so the projection reads only rows.
fn project_option(options: &mut Vec<ConfigOption>, change: &OptionChange) -> bool {
    let Some(option) = options.iter_mut().find(|option| option.id == change.option) else {
        return false;
    };
    let model_changed = option.role() == OptionRole::Model && !option.holds(&change.value);
    if option.set_value(&change.value).is_err() {
        return false;
    }
    if model_changed && let OptionValue::Select(model) = &change.value {
        let thinking = option
            .choices()
            .iter()
            .find(|choice| choice.value == *model)
            .and_then(|choice| choice.thinking.as_ref())
            .map(DependentOption::option);
        options.retain(|option| option.role() != OptionRole::Thinking);
        options.extend(thinking);
    }
    true
}

impl SavedSession {
    /// The options clients see: those the session holds with every pending
    /// configure run before a harness switch applied. `threads.model` and
    /// `threads.thinking` label these.
    pub(super) fn shown_options(&self, pending: &[Configuration]) -> Vec<ConfigOption> {
        let mut options = self.options.clone();
        for batch in pending {
            if batch.harness.is_some() {
                break;
            }
            for change in &batch.changes {
                let _ = project_option(&mut options, change);
            }
        }
        options
    }

    /// The label of the model the session holds now, before any run still
    /// waiting: what a run starting now runs with.
    pub(super) fn held_model(&self) -> Option<&str> {
        Labels::from_options(&self.options).model
    }

    /// Writes the labels of [`Self::shown_options`] to `threads.model` and
    /// `threads.thinking`, which summaries read. Every commit that changes
    /// the session's options or the thread's pending configure runs calls
    /// this, so a summary and the detailed state always agree.
    pub(super) async fn relabel(
        &self,
        db: &mut SqliteConnection,
        thread: ThreadId,
    ) -> Result<(), Error> {
        let pending = Configuration::pending(db, thread).await?;
        let shown = self.shown_options(&pending);
        let Labels { model, thinking } = Labels::from_options(&shown);
        let thread_key = thread.stored();
        sqlx::query!(
            "UPDATE threads SET model = ?2, thinking = ?3 WHERE id = ?1",
            thread_key,
            model,
            thinking,
        )
        .execute(db)
        .await?;
        Ok(())
    }

    /// Saves what the harness last reported about this session of `record`.
    pub(super) async fn save_snapshot(
        mut self,
        db: &mut SqliteConnection,
        record: &StoredThread,
        snapshot: SessionSnapshot,
        catalogs: &Catalogs,
    ) -> Result<(), Error> {
        let title = observed(
            record.title.clone(),
            record.user_title,
            snapshot
                .title
                .as_deref()
                .filter(|_| snapshot.title != self.title),
        );
        self.options = match catalogs.catalog(&record.harness) {
            Some(catalog) => catalog.annotate(snapshot.options),
            None => snapshot.options,
        };
        self.commands = snapshot.commands;
        self.subagents = snapshot.subagents;
        self.work = snapshot.work;
        self.attachments = viz_protocol::AttachmentCapabilities {
            images: snapshot.images,
            audio: snapshot.audio,
        };
        self.can_fork = snapshot.can_fork;
        self.usage = snapshot.usage.map(|usage| viz_protocol::ContextUsage {
            used: usage.used,
            size: usage.size,
        });
        if snapshot.title.is_some() {
            self.title = snapshot.title;
        }
        let record_key = record.id.stored();
        sqlx::query!(
            "UPDATE threads SET title = ?2, setup_failure_reason = NULL,
                setup_failure_detail = NULL
             WHERE id = ?1",
            record_key,
            title,
        )
        .execute(&mut *db)
        .await?;
        self.relabel(db, record.id).await?;
        threads::save_session(db, record.id, &self).await
    }
}

/// Saves what the harness last reported about the session.
pub(super) async fn persist_snapshot(
    db: &mut SqliteConnection,
    thread: ThreadId,
    snapshot: SessionSnapshot,
    desired: Option<&Desired>,
    catalogs: &Catalogs,
) -> Result<(), Error> {
    let Some(record) = StoredThread::find(db, thread).await? else {
        return Ok(());
    };
    let mut session = record.saved_session();
    if let Some(desired) = desired {
        session.adopt(desired);
    }
    session.save_snapshot(db, &record, snapshot, catalogs).await
}

/// A thread's saved harness session, as housekeeping addresses it.
struct SavedRef {
    harness: String,
    session: String,
    cwd: PathBuf,
}

impl SavedRef {
    fn of(binding: &Binding) -> Option<Self> {
        Some(Self {
            harness: binding.harness.clone(),
            session: binding.session.restorable.clone()?,
            cwd: PathBuf::from(&binding.checkout.cwd),
        })
    }
}

/// Classifies a session setup error. A spawn failure with a permanent OS cause
/// is a configuration error: retrying it cannot help until the user fixes it.
fn setup_failure(error: &Error) -> SetupFailure {
    let reason = match error {
        Error::Harness(acp) => acp.setup_failure_reason(),
        Error::Invalid(_) => SetupFailureReason::InvalidOption,
        Error::NoThread(_)
        | Error::NoRun { .. }
        | Error::NoChild(_)
        | Error::NoProject(_)
        | Error::NoBot(_)
        | Error::NoReminder(_)
        | Error::NotFound(_)
        | Error::Busy(_)
        | Error::Thread(_)
        | Error::Placement(_)
        | Error::Reservation(_)
        | Error::Triage(_)
        | Error::Project(_)
        | Error::Answer(_)
        | Error::Unavailable(_)
        | Error::Request(_)
        | Error::Peer { .. }
        | Error::PeerTransport { .. }
        | Error::Database(_)
        | Error::WriterStopped
        | Error::WriterPanicked
        | Error::Corrupt(_)
        | Error::Json(_)
        | Error::Io(_)
        | Error::Storage(..)
        | Error::Blob { .. }
        | Error::MissingBlob(_)
        | Error::BlobTooLarge(_)
        | Error::EntryPayload(_)
        | Error::Worker(..)
        | Error::File(..)
        | Error::Directory { .. }
        | Error::NotADirectory(_)
        | Error::Params(_)
        | Error::Encode(_)
        | Error::Key(_)
        | Error::Git(_) => SetupFailureReason::Unknown,
    };
    SetupFailure {
        reason,
        detail: viz_rpc::report(error),
    }
}
