//! ACP sessions: open, configure, persist, and agent environment.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use sqlx::SqliteConnection;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use viz_protocol::{
    ConfigOption, DependentOption, OptionChange, OptionRole, OptionValue, SegmentId, SetupFailure,
    SetupFailureReason, ThreadId,
};

use super::{
    Workspace,
    broadcast::ThreadPresence,
    columns::{DesiredSession, ObservedSession},
    db::Tx,
    harnesses::Catalogs,
    runs::{Configuration, ControlRun, SwitchRun},
    segments::{OpenSegment, SegmentUse, Standing, Transition},
    threads::{self, Binding, SavedSession, StoredThread},
};
use crate::{
    acp::{
        Desired, FallbackInstructions, Housekeeping, OpenSession, Session, SessionSnapshot,
        housekeep,
    },
    error::Error,
    workspace::{
        StoredId,
        threads::{Labels, observed, on_run_end},
    },
};

/// Whether persisting a session snapshot also publishes its live presence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PresenceUpdate {
    /// The harness transport is connected; its work and subagents are live.
    Live,
    /// The harness transport closed; only durable state is saved and live
    /// presence is cleared.
    Disconnected,
}

impl PresenceUpdate {
    /// The update for `control`'s current transport state.
    #[must_use]
    pub(super) fn of_control(control: &viz_acp::SessionControl) -> Self {
        if control.is_closed() {
            Self::Disconnected
        } else {
            Self::Live
        }
    }

    /// The update for `session`'s current transport state.
    #[must_use]
    pub(super) fn of(session: &Session) -> Self {
        Self::of_control(&session.control())
    }
}

/// A session snapshot paired with whether its transport was connected.
#[derive(Debug, Clone)]
pub(super) struct ReportedSnapshot {
    pub(super) snapshot: SessionSnapshot,
    pub(super) presence: PresenceUpdate,
}

impl ReportedSnapshot {
    /// Applies this report's live presence to `thread`, returning the durable
    /// snapshot.
    fn commit_presence(self, tx: &mut Tx, thread: ThreadId) -> SessionSnapshot {
        let Self {
            mut snapshot,
            presence,
        } = self;
        match presence {
            PresenceUpdate::Live => {
                tx.set_presence(
                    thread,
                    ThreadPresence {
                        background: std::mem::take(&mut snapshot.work.background),
                        cancellable: std::mem::take(&mut snapshot.work.cancellable),
                        subagents: std::mem::take(&mut snapshot.subagents),
                    },
                );
            }
            PresenceUpdate::Disconnected => tx.clear_presence(thread),
        }
        snapshot
    }
}

/// A live ACP session and the segment it runs in, whose tools it was declared.
pub(super) struct BoundSession {
    pub(super) session: Session,
    pub(super) segment: SegmentId,
}

pub(super) struct SessionSlot {
    pub(super) bound: Option<BoundSession>,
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
                bound: None,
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
        if let Some(bound) = self.bound.take() {
            bound.session.close().await;
        }
    }

    /// How the live session and open segment transition for `session`'s
    /// saved ACP state: reuse, resume, open, hand off, or reject a stale slot.
    fn transition(&self, open: &OpenSegment, session: &SavedSession) -> Transition {
        let standing = match self.bound.as_ref() {
            Some(bound) if bound.session.is_alive() && bound.segment == open.id => Standing::Live,
            Some(bound) if bound.session.is_alive() => Standing::Stale,
            _ => match (session.restorable.clone(), open.used) {
                (Some(restorable), _) => Standing::Restorable(restorable),
                (None, SegmentUse::Unused) => Standing::Fresh,
                (None, SegmentUse::Used) => Standing::Used,
            },
        };
        Transition::classify(standing)
    }

    /// Whether the bound session has unsent output that must settle before
    /// the session reopens.
    pub(super) async fn has_idle_updates(&self) -> bool {
        match &self.bound {
            Some(bound) => bound.session.has_idle_updates().await,
            None => false,
        }
    }

    pub(super) async fn changed(&mut self) -> bool {
        let (Some(bound), Some(updates)) = (&self.bound, &mut self.updates) else {
            return std::future::pending().await;
        };
        tokio::select! {
            () = bound.session.closed() => {
                self.updates.take();
                true
            }
            changed = updates.changed() => changed.is_ok(),
        }
    }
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
        reason = "opening a session resolves its binding, open segment, transition, and launch in one flow"
    )]
    async fn open_session<'slot>(
        self: &Arc<Self>,
        thread: ThreadId,
        slot: &'slot mut SessionSlot,
        cancel: &CancellationToken,
    ) -> Result<Bound<'slot>, Error> {
        self.resolve_home_harness(thread).await?;
        let (binding, open) = self.opening_facts(thread).await?;
        let Binding {
            harness,
            checkout,
            additional_directories,
            session,
            ..
        } = binding;
        let harness = harness
            .ok_or_else(|| Error::unavailable("no harness is configured for this thread"))?;
        // A live session serves only the segment it was opened in.
        let transition = slot.transition(&open, &session);
        if !matches!(&transition, Transition::Reuse) && slot.has_idle_updates().await {
            return Err(Error::unavailable(
                "ACP output must settle before reopening the session",
            ));
        }
        let (segment, operation) = match &transition {
            Transition::Reuse => {
                let bound = slot.bound.as_mut().expect("checked live session");
                return Ok(Bound {
                    session: &mut bound.session,
                    segment: bound.segment,
                    harness,
                    desired: session.desired.options,
                    cwd: checkout.cwd,
                    saved: session.restorable,
                });
            }
            Transition::Reject => {
                return Err(Error::unavailable(
                    "the thread's live session belongs to another segment",
                ));
            }
            Transition::RestartAndResume { session } => {
                (open.id, OpenSession::Restore { id: session })
            }
            Transition::Open => (open.id, OpenSession::New),
            Transition::CreateWithHandoff => (self.next_segment(thread).await?, OpenSession::New),
        };
        self.close_session(thread, slot).await;
        let directories: Vec<PathBuf> = additional_directories
            .into_iter()
            .map(PathBuf::from)
            .collect();
        let events = slot.events.clone();
        let opening = Opening {
            thread,
            harness: &harness,
            cwd: Path::new(&checkout.cwd),
            directories: &directories,
            cancel,
            saved: &session,
            events: &events,
        };
        let launched = self
            .launch_session(&opening, segment, operation, &transition)
            .await?;
        self.install_session(&opening, slot, launched).await
    }

    /// The thread's binding and open segment, as opening its session reads
    /// them.
    async fn opening_facts(&self, thread: ThreadId) -> Result<(Binding, OpenSegment), Error> {
        self.db
            .read(async move |db| {
                let binding = StoredThread::require(db, thread).await?.into_binding();
                Ok((binding, OpenSegment::of(db, thread).await?))
            })
            .await
    }

    /// Starts the session for `segment` as `operation` says, handing off to a
    /// new segment when a restore falls back to a fresh one.
    async fn launch_session(
        &self,
        opening: &Opening<'_>,
        segment: SegmentId,
        operation: OpenSession<'_>,
        transition: &Transition,
    ) -> Result<Launched, Error> {
        let Opening {
            thread,
            harness,
            cwd,
            directories,
            cancel,
            events,
            ..
        } = *opening;
        let (_, config) = self.harness(Some(harness))?;
        let fallback_instructions = if matches!(operation, OpenSession::Restore { .. }) {
            self.db
                .read(async move |db| OpenSegment::fallback_instructions(db, segment).await)
                .await?
        } else {
            FallbackInstructions::Owed
        };
        let launch = |segment, operation, fallback_instructions| {
            let mut setup = self.tools.bound_setup(thread, segment, cwd);
            setup.additional_directories = directories.to_vec();
            Session::open(viz_acp::SessionLaunch {
                harnesses: &self.harness_processes,
                config,
                setup,
                operation,
                fallback_instructions,
                events: events.clone(),
            })
        };
        let mut running = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(Error::from(viz_acp::Error::Cancelled)),
            result = launch(segment, operation, fallback_instructions) => result?,
        };
        // The segment's own session is gone, and the new one the harness
        // opened instead was declared the tools of a segment whose history
        // it lacks. It hands off to a new segment, with tools of its own.
        let (segment, known) = if running.fell_back() {
            running.disconnect().await;
            let segment = self.next_segment(thread).await?;
            running = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(Error::from(viz_acp::Error::Cancelled)),
                result = launch(segment, OpenSession::New, FallbackInstructions::Owed) => result?,
            };
            (segment, None)
        } else {
            let known = match transition {
                Transition::RestartAndResume { session } => Some(session.clone()),
                Transition::Reuse
                | Transition::Open
                | Transition::CreateWithHandoff
                | Transition::Reject => None,
            };
            (segment, known)
        };
        Ok(Launched {
            segment,
            session: running,
            known,
        })
    }

    /// Restores the launch's desired options and installs its session in
    /// `slot`.
    async fn install_session<'slot>(
        self: &Arc<Self>,
        opening: &Opening<'_>,
        slot: &'slot mut SessionSlot,
        launched: Launched,
    ) -> Result<Bound<'slot>, Error> {
        let Opening {
            thread,
            harness,
            cwd,
            cancel,
            saved,
            ..
        } = *opening;
        let Launched {
            segment,
            session,
            known,
        } = launched;
        let setup = async {
            tracing::info!(%thread, %segment, session = session.id(), "opened ACP session");
            let restorable = session.is_restorable().then(|| session.id().to_owned());
            if restorable != known {
                self.record_session(segment, restorable).await?;
            }
            let desired = session
                .restore(&saved.desired.options, saved.desired.selection.as_ref())
                .await?;
            let updates = session.watch();
            self.persist_configured_session(thread, harness, &session, &desired)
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
                session.disconnect().await;
                return Err(error);
            }
        };
        slot.updates = Some(updates);
        slot.control.send_replace(Some(session.control()));
        slot.bound = Some(BoundSession { session, segment });
        self.title_session(thread, slot).await?;
        let session_ref = slot.bound.as_mut().expect("installed session");
        Ok(Bound {
            session: &mut session_ref.session,
            segment,
            harness: harness.to_owned(),
            desired,
            cwd: cwd.to_string_lossy().into_owned(),
            saved: saved.restorable.clone(),
        })
    }

    /// Closes `thread`'s open segment and opens the one its next session
    /// runs in, returning its id.
    async fn next_segment(&self, thread: ThreadId) -> Result<SegmentId, Error> {
        self.db
            .write(move |mut tx| async move {
                let value = OpenSegment::end(&mut tx, thread).await?;
                tx.commit(value)
            })
            .await
    }

    /// Records that open `segment`'s session can be restored under
    /// `restorable`, or no longer can.
    pub(super) async fn record_session(
        &self,
        segment: SegmentId,
        restorable: Option<String>,
    ) -> Result<(), Error> {
        self.db
            .write(move |mut tx| async move {
                OpenSegment::rebind(&mut tx, segment, restorable.as_deref()).await?;
                tx.commit(())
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
        self.close_session(thread, slot).await;
        self.db
            .write(move |mut tx| async move {
                let SwitchRun {
                    run,
                    harness,
                    changes,
                } = switch;
                if !run.complete(&mut tx).await? {
                    return tx.commit(false);
                }
                let thread_key = thread.stored();
                sqlx::query!(
                    "UPDATE threads SET harness = ?2, setup_failure_reason = NULL,
                        setup_failure_detail = NULL
                     WHERE id = ?1",
                    thread_key,
                    harness,
                )
                .execute(&mut *tx)
                .await?;
                tx.dirty.thread(thread);
                OpenSegment::end(&mut tx, thread).await?;
                let session = SavedSession {
                    desired: DesiredSession::new(
                        changes
                            .into_iter()
                            .map(|change| (change.option, change.value))
                            .collect(),
                        None,
                    ),
                    ..SavedSession::default()
                };
                session.save(&mut tx, thread).await?;
                session.relabel(&mut tx, thread).await?;
                tx.commit(true)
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
        let (snapshot, outcome, presence) = match bound {
            Ok(Bound {
                session,
                harness,
                desired,
                ..
            }) => {
                let outcome = tokio::select! {
                    biased;
                    () = cancel.cancelled() => Err(Error::unavailable("ACP configuration cancelled")),
                    result = session.configure(&configuration.changes, desired) => result.map_err(Error::from),
                };
                let snapshot = session.snapshot().await;
                let presence = PresenceUpdate::of(session);
                let (snapshot, outcome) = match snapshot {
                    Ok(snapshot) => (Some((harness, snapshot)), outcome),
                    Err(error) => (None, outcome.and(Err(error.into()))),
                };
                (snapshot, outcome, presence)
            }
            Err(error) => (None, Err(error), PresenceUpdate::Disconnected),
        };
        if let Some((harness, snapshot)) = &snapshot {
            self.catalog.learn(harness, snapshot).await?;
        }
        let desired = outcome.as_ref().ok().cloned();
        Ok(Configured {
            outcome: outcome.map(|_| ()),
            session: ConfiguredSession {
                snapshot,
                desired,
                presence,
            },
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
        let report = ReportedSnapshot {
            presence: PresenceUpdate::of(session),
            snapshot,
        };
        self.catalog.learn(harness, &report.snapshot).await?;
        let desired = desired.clone();
        let ws = Arc::clone(self);
        self.db
            .write(move |mut tx| async move {
                persist_snapshot(&mut tx, thread, report, Some(&desired), &ws.catalog).await?;
                tx.commit(())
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
            .write(move |mut tx| async move {
                threads::record_setup_failure(&mut tx, thread, &failure).await?;
                let (current, _) = threads::lifecycle(&mut tx, thread).await?;
                let watched = super::runs::Watched::of(tx.is_watched(thread));
                let next = on_run_end(&current, watched);
                threads::save_lifecycle(&mut tx, thread, &next).await?;
                tx.commit(())
            })
            .await
    }

    pub(super) async fn refresh_session(
        self: &Arc<Self>,
        thread: ThreadId,
        slot: &SessionSlot,
    ) -> Result<(), Error> {
        let Some(bound) = slot.bound.as_ref() else {
            return Ok(());
        };
        let report = ReportedSnapshot {
            snapshot: bound.session.snapshot().await?,
            presence: PresenceUpdate::of(&bound.session),
        };
        let ws = Arc::clone(self);
        self.db
            .write(move |mut tx| async move {
                persist_snapshot(&mut tx, thread, report, None, &ws.catalog).await?;
                tx.commit(())
            })
            .await
    }
}

impl Workspace {
    /// Closes `slot`'s session and clears the live work and subagents it
    /// reported for `thread`.
    pub(super) async fn close_session(&self, thread: ThreadId, slot: &mut SessionSlot) {
        slot.close().await;
        self.clear_presence(thread).await;
    }

    /// Clears the live work and subagents shown for `thread` once its session
    /// ends.
    pub(super) async fn clear_presence(&self, thread: ThreadId) {
        if self.closing.is_cancelled() || self.db.live().presence(thread).is_none() {
            return;
        }
        if let Err(error) = self
            .db
            .write(move |mut tx| async move {
                tx.clear_presence(thread);
                tx.commit(())
            })
            .await
        {
            tracing::error!(%thread, error = %viz_rpc::Report(&error), "clearing thread presence");
        }
    }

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
        let Some(bound) = slot.bound.as_ref().filter(|bound| bound.session.is_alive()) else {
            return Ok(());
        };
        let session = &bound.session;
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

/// The thread facts and request context opening its session needs.
struct Opening<'a> {
    thread: ThreadId,
    harness: &'a str,
    cwd: &'a Path,
    directories: &'a [PathBuf],
    cancel: &'a CancellationToken,
    saved: &'a SavedSession,
    events: &'a viz_acp::ClientEvents,
}

/// A session launched for a segment, with the native session id the thread's
/// open segment held before, when it was resumed.
struct Launched {
    segment: SegmentId,
    session: Session,
    known: Option<String>,
}

pub(super) struct Bound<'slot> {
    pub(super) session: &'slot mut Session,
    pub(super) segment: SegmentId,
    pub(super) harness: String,
    pub(super) desired: Desired,
    /// The thread's checkout directory, where its prompt files resolve.
    pub(super) cwd: String,
    /// The thread's saved restorable session id before this session ran.
    pub(super) saved: Option<String>,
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
    /// Whether the snapshot came from a connected session.
    presence: PresenceUpdate,
}

impl ConfiguredSession {
    /// Settles `run`, failed with `error` if it has one, and saves the
    /// session it left in the same commit. Returns whether `run` was still
    /// queued; a run already settled or deleted saves nothing.
    pub(super) async fn settle(
        self,
        tx: &mut Tx,
        run: ControlRun,
        error: Option<&str>,
        catalogs: &Catalogs,
    ) -> Result<bool, Error> {
        let settled = match error {
            None => run.complete(tx).await?,
            Some(error) => run.fail(tx, error).await?,
        };
        let Some(record) = StoredThread::find(tx, run.thread())
            .await?
            .filter(|_| settled)
        else {
            return Ok(settled);
        };
        let mut saved = record.saved_session();
        if let Some(desired) = &self.desired {
            saved.adopt(desired);
        }
        if let Some((_, snapshot)) = self.snapshot {
            saved
                .save_snapshot(
                    tx,
                    &record,
                    ReportedSnapshot {
                        snapshot,
                        presence: self.presence,
                    },
                    catalogs,
                )
                .await?;
        } else {
            if self.presence == PresenceUpdate::Disconnected {
                tx.clear_presence(record.id);
            }
            saved.relabel(tx, run.thread()).await?;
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
        let mut options = self.observed.options.clone();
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
        Labels::from_options(&self.observed.options).model
    }

    /// Writes the labels of [`Self::shown_options`] to `threads.model` and
    /// `threads.thinking`, which summaries read. Every commit that changes
    /// the session's options or the thread's pending configure runs calls
    /// this, so a summary and the detailed state always agree.
    pub(super) async fn relabel(&self, tx: &mut Tx, thread: ThreadId) -> Result<(), Error> {
        let pending = Configuration::pending(tx, thread).await?;
        let shown = self.shown_options(&pending);
        let Labels { model, thinking } = Labels::from_options(&shown);
        let thread_key = thread.stored();
        let changed = sqlx::query!(
            "UPDATE threads SET model = ?2, thinking = ?3
             WHERE id = ?1 AND (model IS NOT ?2 OR thinking IS NOT ?3)",
            thread_key,
            model,
            thinking,
        )
        .execute(&mut **tx)
        .await?
        .rows_affected();
        if changed != 0 {
            tx.dirty.thread_summary(thread);
        }
        Ok(())
    }

    /// Recomputes `thread`'s summary labels from its open segment and queued
    /// configure runs.
    pub(super) async fn relabel_open(tx: &mut Tx, thread: ThreadId) -> Result<(), Error> {
        let observed = ObservedSession::load(tx, thread).await?;
        Self {
            observed,
            ..Self::default()
        }
        .relabel(tx, thread)
        .await
    }

    /// Saves what the harness last reported about this session of `record`,
    /// installing live presence when the session is connected and clearing it
    /// otherwise.
    pub(super) async fn save_snapshot(
        mut self,
        tx: &mut Tx,
        record: &StoredThread,
        report: ReportedSnapshot,
        catalogs: &Catalogs,
    ) -> Result<(), Error> {
        let snapshot = report.commit_presence(tx, record.id);
        let SessionSnapshot {
            options,
            commands,
            images,
            audio,
            can_fork,
            usage,
            title: reported_title,
            ..
        } = snapshot;
        let title = observed(
            record.title.clone(),
            record.user_title,
            reported_title
                .as_deref()
                .filter(|_| reported_title != self.observed.title),
        );
        self.observed.options = match record
            .harness
            .as_deref()
            .and_then(|harness| catalogs.catalog(harness))
        {
            Some(catalog) => catalog.annotate(options),
            None => options,
        };
        self.observed.commands = commands;
        self.observed.attachments = viz_protocol::AttachmentCapabilities { images, audio };
        self.observed.can_fork = can_fork;
        self.observed.usage = usage.map(|usage| viz_protocol::ContextUsage {
            used: usage.used,
            size: usage.size,
        });
        if reported_title.is_some() {
            self.observed.title = reported_title;
        }
        if record.setup_failed() {
            tx.dirty.thread(record.id);
        } else if title != record.title {
            tx.dirty.thread_summary(record.id);
        }
        let record_key = record.id.stored();
        sqlx::query!(
            "UPDATE threads SET title = ?2, setup_failure_reason = NULL,
                setup_failure_detail = NULL
             WHERE id = ?1",
            record_key,
            title,
        )
        .execute(&mut **tx)
        .await?;
        self.relabel(tx, record.id).await?;
        self.save(tx, record.id).await
    }
}

/// Saves what the harness last reported about the session.
pub(super) async fn persist_snapshot(
    tx: &mut Tx,
    thread: ThreadId,
    report: ReportedSnapshot,
    desired: Option<&Desired>,
    catalogs: &Catalogs,
) -> Result<(), Error> {
    let Some(record) = StoredThread::find(tx, thread).await? else {
        return Ok(());
    };
    let mut session = record.saved_session();
    if let Some(desired) = desired {
        session.adopt(desired);
    }
    session.save_snapshot(tx, &record, report, catalogs).await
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
            harness: binding.harness.clone()?,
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
