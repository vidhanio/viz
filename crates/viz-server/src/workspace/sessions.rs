//! ACP sessions: open, configure, persist, import, and agent environment.

use std::{
    ffi::OsString,
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
};

use sqlx::SqliteConnection;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use viz_acp::schema::{ContentBlock, SystemPrompt};
use viz_protocol::{
    ConfigOption, HarnessSession, HarnessSessions, ImportSession, Launched, ListHarnessSessions,
    OptionChange, OptionRole, OptionValue, Prompt, RunFailureReason, SetupFailure,
    SetupFailureReason, ThreadId,
};

use super::{
    Workspace, projects, runs,
    threads::{
        self, Binding, Checkout, Configuration, Handoff, NewThread, SavedSession, StoredThread,
    },
    transcript,
    transcript::{PreparedEntry, Publication, Publisher},
};
use crate::{
    acp::{self, Catalog, Desired, Housekeeping, OpenSession, Session, SessionSnapshot, housekeep},
    error::Error,
    wire::NewEntry,
    workspace::{
        StoredId,
        runs::Settlement,
        threads::{Labels, observed, on_run_end},
    },
};

pub(super) struct SessionSlot {
    pub(super) current: Option<Session>,
    updates: Option<watch::Receiver<()>>,
    events: viz_acp::ClientEvents,
}

impl SessionSlot {
    pub(super) const fn new(events: viz_acp::ClientEvents) -> Self {
        Self {
            current: None,
            updates: None,
            events,
        }
    }

    /// Releases the session, telling the harness it is closed here.
    pub(super) async fn close(&mut self) {
        self.updates.take();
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

/// What the attempt learned about an earlier session and the thread's history.
#[derive(Clone, Copy)]
struct HandoffInputs {
    fell_back: bool,
    has_history: bool,
}

fn resolved_handoff(
    operation: OpenSession<'_>,
    current: Option<&Handoff>,
    inputs: HandoffInputs,
) -> Option<Handoff> {
    match operation {
        OpenSession::Restore { .. } if inputs.fell_back => Some(Handoff::Reopened),
        OpenSession::New if inputs.has_history && current.is_none() => Some(Handoff::Reopened),
        OpenSession::Restore { .. } | OpenSession::New => current.cloned(),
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
        reason = "opening a session handles restore, spawn, fallback, and adoption"
    )]
    async fn open_session<'slot>(
        self: &Arc<Self>,
        thread: ThreadId,
        slot: &'slot mut SessionSlot,
        cancel: &CancellationToken,
    ) -> Result<Bound<'slot>, Error> {
        let (
            Binding {
                harness,
                checkout,
                session,
                project,
                ..
            },
            has_history,
        ) = self
            .db
            .read(async move |db| {
                let binding = StoredThread::require(db, thread).await?.into_binding();
                super::git::admit_checkout(db, &binding.checkout).await?;
                let has_history = !runs::replay_prompts(db, thread, true).await?.is_empty();
                Ok((binding, has_history))
            })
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
        let mut setup = self.session_setup(&checkout.cwd, project).await?;
        setup.system_prompt = Some(self.agent.system_prompt(thread));
        let env = self.agent.env(thread);
        let operation = session
            .session_id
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
                env: &env,
                events: slot.events.clone(),
            }) => result?,
        };
        let setup = async {
            let fell_back = running.fell_back();
            tracing::info!(%thread, session = running.id(), ?operation, fell_back, "opened ACP session");
            let handoff = resolved_handoff(
                operation,
                session.handoff.as_ref(),
                HandoffInputs {
                    fell_back,
                    has_history,
                },
            );
            let running_id = running.is_restorable().then(|| running.id().to_owned());
            if session.session_id != running_id || handoff != session.handoff {
                self.persist_session_binding(thread, running_id, handoff)
                    .await?;
            }
            let desired = running
                .restore(
                    &session.desired,
                    session.selection.as_ref(),
                    session.default_model.as_deref(),
                )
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
        let session_ref = slot.current.insert(running);
        Ok(Bound {
            session: session_ref,
            harness,
            desired,
        })
    }

    pub(super) async fn persist_session_binding(
        &self,
        thread: ThreadId,
        running_id: Option<String>,
        handoff: Option<Handoff>,
    ) -> Result<(), Error> {
        self.db
            .write(async move |tx| {
                let mut session = StoredThread::require(tx, thread).await?.saved_session();
                session.session_id = running_id;
                session.handoff = handoff;
                threads::save_session(tx, thread, &session).await
            })
            .await
    }

    async fn session_setup(
        &self,
        cwd: &str,
        project: Option<String>,
    ) -> Result<viz_acp::SessionSetup, Error> {
        let mut setup = viz_acp::SessionSetup::new(cwd);
        if let Some(project) = project {
            let prefs = self
                .db
                .read(async move |db| {
                    Ok(projects::StoredProject::require(db, &project)
                        .await?
                        .settings)
                })
                .await?;
            setup.additional_directories = prefs
                .additional_directories
                .into_iter()
                .map(Into::into)
                .collect();
        }
        Ok(setup)
    }

    pub(super) async fn configure_session(
        self: &Arc<Self>,
        thread: ThreadId,
        slot: &mut SessionSlot,
        cancel: &CancellationToken,
        configuration: Configuration,
    ) -> Result<(), Error> {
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
                (Some((harness, session.snapshot().await)), outcome)
            }
            Err(error) => (None, Err(error)),
        };
        if cancel.is_cancelled() {
            return Err(Error::unavailable("ACP configuration cancelled"));
        }
        let (desired, result) = match outcome {
            Ok(desired) => (Some(desired), Ok(())),
            Err(error) => (None, Err(error)),
        };
        let ws = Arc::clone(self);
        self.db
            .write(async move |tx| {
                let record = StoredThread::require(tx, thread).await?;
                let mut saved = record.saved_session();
                saved
                    .configurations
                    .retain(|batch| batch.id != configuration.id);
                let relist = if let Some((harness, snapshot)) = snapshot {
                    update_catalog(tx, &harness, &snapshot).await?;
                    save_snapshot(tx, &record, saved, snapshot, desired.as_ref()).await?
                } else {
                    save_configuration_queue(tx, &record, &saved).await?
                };
                tx.after(move || ws.session_changed(thread, relist));
                Ok(())
            })
            .await?;
        result
    }

    async fn persist_configured_session(
        self: &Arc<Self>,
        thread: ThreadId,
        harness: &str,
        session: &Session,
        desired: &Desired,
    ) -> Result<(), Error> {
        let snapshot = session.snapshot().await;
        let harness = harness.to_owned();
        let desired = desired.clone();
        let ws = Arc::clone(self);
        self.db
            .write(async move |tx| {
                update_catalog(tx, &harness, &snapshot).await?;
                let relist = persist_snapshot(tx, thread, snapshot, Some(&desired)).await?;
                tx.after(move || ws.session_changed(thread, relist));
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
        let ws = Arc::clone(self);
        self.db
            .write(async move |tx| {
                threads::record_setup_failure(tx, thread, &failure).await?;
                let (current, _) = threads::lifecycle(tx, thread).await?;
                let next = on_run_end(&current, tx.is_watched(thread));
                threads::save_lifecycle(tx, thread, &next).await?;
                tx.after(move || ws.relist(thread));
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
        let snapshot = session.snapshot().await;
        let ws = Arc::clone(self);
        self.db
            .write(async move |tx| {
                let relist = persist_snapshot(tx, thread, snapshot, None).await?;
                tx.after(move || ws.session_changed(thread, relist));
                Ok(())
            })
            .await
    }

    pub(super) fn session_changed(&self, thread: ThreadId, relist: bool) {
        if relist {
            self.relist(thread);
        } else {
            self.changed(Some(thread));
        }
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
    pub(super) async fn title_session(&self, thread: ThreadId, slot: &SessionSlot, title: &str) {
        let Some(session) = slot.current.as_ref().filter(|session| session.is_alive()) else {
            return;
        };
        if let Err(error) = session.set_title(title).await {
            tracing::warn!(%thread, error = &error as &dyn std::error::Error, "naming the ACP session");
        }
    }
}

pub(super) struct Bound<'slot> {
    pub(super) session: &'slot mut Session,
    harness: String,
    desired: Desired,
}

/// The options and commands each harness last reported, which new threads
/// start from. A cache: a row this version cannot read counts as absent.
pub(super) async fn load_catalog(
    db: &mut SqliteConnection,
    name: &str,
) -> Result<Option<Catalog>, Error> {
    let data: Option<String> =
        sqlx::query_scalar("SELECT data FROM harness_catalogs WHERE name = ?1")
            .bind(name)
            .fetch_optional(db)
            .await?;
    Ok(data.and_then(|data| {
        serde_json::from_str::<Option<Catalog>>(&data)
            .ok()
            .flatten()
    }))
}

pub(super) async fn save_catalog(
    db: &mut SqliteConnection,
    name: &str,
    data: &Catalog,
) -> Result<(), Error> {
    let __sqlx_arg46_0 = name;
    let __sqlx_arg46_1 = super::json(data)?;
    sqlx::query!(
        "INSERT INTO harness_catalogs (name, data) VALUES (?1, ?2)
         ON CONFLICT (name) DO UPDATE SET data = excluded.data",
        __sqlx_arg46_0,
        __sqlx_arg46_1,
    )
    .execute(db)
    .await?;
    Ok(())
}

async fn update_catalog(
    db: &mut SqliteConnection,
    name: &str,
    snapshot: &SessionSnapshot,
) -> Result<(), Error> {
    let stored = load_catalog(db, name).await?;
    if let Some(updated) = Catalog::merge(stored.as_ref(), &snapshot.options, &snapshot.opened)
        && stored.as_ref() != Some(&updated)
    {
        save_catalog(db, name, &updated).await?;
    }
    if !snapshot.commands.is_empty() {
        let __sqlx_arg47_0 = name;
        let __sqlx_arg47_1 = super::json(&snapshot.commands)?;
        sqlx::query!(
            "UPDATE harness_catalogs SET commands = ?2 WHERE name = ?1",
            __sqlx_arg47_0,
            __sqlx_arg47_1,
        )
        .execute(db)
        .await?;
    }
    Ok(())
}

/// Validates all changes against the options available at their position in
/// the batch, then records the intent before the owner can apply it.
pub(super) async fn stage_configuration(
    db: &mut SqliteConnection,
    thread: ThreadId,
    batch: Configuration,
) -> Result<bool, Error> {
    let record = StoredThread::require(db, thread).await?;
    let mut session = record.saved_session();
    let catalog = load_catalog(db, &record.harness).await?;
    let mut options = session.options.clone();
    for pending in &session.configurations {
        for change in &pending.changes {
            project_option(&mut options, catalog.as_ref(), change);
        }
    }
    for change in &batch.changes {
        if !project_option(&mut options, catalog.as_ref(), change) {
            return Err(Error::invalid(format!(
                "invalid value for option {}",
                change.option
            )));
        }
    }
    session.configurations.push(batch);
    write_configuration_queue(db, &record, &session, Labels::from_options(&options)).await
}

fn project_option(
    options: &mut Vec<ConfigOption>,
    catalog: Option<&Catalog>,
    change: &OptionChange,
) -> bool {
    let Some(option) = options.iter_mut().find(|option| option.id == change.option) else {
        return false;
    };
    if !option.accepts(&change.value) {
        return false;
    }
    let model_changed = option.role() == OptionRole::Model && option.value != change.value;
    option.value = change.value.clone();
    if model_changed && let OptionValue::Select(model) = &change.value {
        options.retain(|option| option.role() != OptionRole::Thinking);
        options.extend(catalog.and_then(|catalog| catalog.thinking_for(model)));
    }
    true
}

/// The controls shown to the client while the owner is applying accepted
/// choices. The saved harness snapshot remains the starting point.
pub(super) async fn projected_options(
    db: &mut SqliteConnection,
    harness: &str,
    session: &SavedSession,
) -> Result<Option<Vec<ConfigOption>>, Error> {
    if session.configurations.is_empty() {
        return Ok(None);
    }
    let catalog = load_catalog(db, harness).await?;
    let mut options = session.options.clone();
    for batch in &session.configurations {
        for change in &batch.changes {
            project_option(&mut options, catalog.as_ref(), change);
        }
    }
    Ok(Some(options))
}

async fn save_configuration_queue(
    db: &mut SqliteConnection,
    record: &StoredThread,
    session: &SavedSession,
) -> Result<bool, Error> {
    let projected = projected_options(db, &record.harness, session).await?;
    let labels = Labels::from_options(projected.as_deref().unwrap_or(&session.options));
    write_configuration_queue(db, record, session, labels).await
}

async fn write_configuration_queue(
    db: &mut SqliteConnection,
    record: &StoredThread,
    session: &SavedSession,
    Labels { model, thinking }: Labels<'_>,
) -> Result<bool, Error> {
    let __sqlx_arg48_0 = record.id.stored();
    let __sqlx_arg48_1 = super::json(session)?;
    let __sqlx_arg48_2 = model;
    let __sqlx_arg48_3 = thinking;
    sqlx::query!(
        "UPDATE threads SET session = ?2, model = ?3, thinking = ?4 WHERE id = ?1",
        __sqlx_arg48_0,
        __sqlx_arg48_1,
        __sqlx_arg48_2,
        __sqlx_arg48_3,
    )
    .execute(db)
    .await?;
    Ok(model != record.model.as_deref() || thinking != record.thinking.as_deref())
}

pub(super) async fn configuration(
    db: &mut SqliteConnection,
    thread: ThreadId,
    id: Uuid,
) -> Result<Option<Configuration>, Error> {
    Ok(StoredThread::find(db, thread).await?.and_then(|record| {
        record
            .saved_session()
            .configurations
            .into_iter()
            .find(|batch| id == batch.id)
    }))
}

/// Saves what the harness last reported about the session, returning whether
/// the thread's summary changed.
pub(super) async fn persist_snapshot(
    db: &mut SqliteConnection,
    thread: ThreadId,
    snapshot: SessionSnapshot,
    desired: Option<&Desired>,
) -> Result<bool, Error> {
    let Some(record) = StoredThread::find(db, thread).await? else {
        return Ok(false);
    };
    let session = record.saved_session();
    save_snapshot(db, &record, session, snapshot, desired).await
}

async fn save_snapshot(
    db: &mut SqliteConnection,
    record: &StoredThread,
    mut session: SavedSession,
    snapshot: SessionSnapshot,
    desired: Option<&Desired>,
) -> Result<bool, Error> {
    let title = observed(
        record.title.clone(),
        record.user_title,
        snapshot.title.as_deref(),
    );
    session.options = snapshot.options;
    session.commands = snapshot.commands;
    session.images = snapshot.images;
    session.usage = snapshot.usage.map(|usage| viz_protocol::ContextUsage {
        used: usage.used,
        size: usage.size,
    });
    if snapshot.title.is_some() {
        session.title = snapshot.title;
    }
    if let Some(desired) = desired {
        session.desired = desired.clone();
        session.selection = None;
    }
    let projected = projected_options(db, &record.harness, &session).await?;
    let Labels { model, thinking } =
        Labels::from_options(projected.as_deref().unwrap_or(&session.options));
    let relist = title != record.title
        || model != record.model.as_deref()
        || thinking != record.thinking.as_deref()
        || record.setup_failed();
    let __sqlx_arg49_0 = record.id.stored();
    let __sqlx_arg49_1 = super::json(&session)?;
    let __sqlx_arg49_2 = title;
    let __sqlx_arg49_3 = model;
    let __sqlx_arg49_4 = thinking;
    sqlx::query!(
        "UPDATE threads SET session = ?2, title = ?3, model = ?4, thinking = ?5,
            setup_failure = NULL
         WHERE id = ?1",
        __sqlx_arg49_0,
        __sqlx_arg49_1,
        __sqlx_arg49_2,
        __sqlx_arg49_3,
        __sqlx_arg49_4,
    )
    .execute(db)
    .await?;
    Ok(relist)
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
            session: binding.session.session_id.clone()?,
            cwd: PathBuf::from(&binding.checkout.cwd),
        })
    }
}

/// Classifies a session setup error. A spawn failure with a permanent OS cause
/// is a configuration error: retrying it cannot help until the user fixes it.
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "setup failures outside the named ACP and option cases are Unknown"
)]
fn setup_failure(error: &Error) -> SetupFailure {
    use std::io::ErrorKind;

    use viz_acp::Error as Acp;
    let reason = match error {
        Error::Harness(Acp::Spawn { source, .. })
            if matches!(
                source.kind(),
                ErrorKind::NotFound | ErrorKind::PermissionDenied | ErrorKind::InvalidInput
            ) =>
        {
            SetupFailureReason::InvalidOption
        }
        Error::Harness(Acp::Spawn { .. } | Acp::Closed(_)) => SetupFailureReason::Spawn,
        Error::Harness(Acp::Timeout(_)) => SetupFailureReason::Timeout,
        Error::Harness(Acp::Unsupported(_) | Acp::Version(_)) => SetupFailureReason::Unsupported,
        Error::Harness(Acp::InvalidOption(_) | Acp::Selection(_)) => {
            SetupFailureReason::InvalidOption
        }
        Error::Harness(acp) if viz_acp::run_failure(acp).reason == RunFailureReason::Auth => {
            SetupFailureReason::Auth
        }
        Error::Invalid(_) => SetupFailureReason::InvalidOption,
        _ => SetupFailureReason::Unknown,
    };
    SetupFailure {
        reason,
        detail: viz_rpc::report(error),
    }
}

impl Workspace {
    pub(crate) async fn harness_sessions(
        self: &Arc<Self>,
        input: ListHarnessSessions,
    ) -> Result<HarnessSessions, Error> {
        let (harness, config) = self.harness(Some(&input.harness))?;
        let harness = harness.to_owned();
        let project = input.project.clone();
        let ws = Arc::clone(self);
        let checkout = self
            .db
            .read(async move |db| ws.checkout_for(db, project.as_deref()).await)
            .await?;
        let Some((saved, next)) = acp::saved_sessions(
            &self.harness_processes,
            config,
            Path::new(&checkout.cwd),
            input.cursor,
        )
        .await?
        else {
            return Ok(HarnessSessions {
                supported: false,
                sessions: Vec::new(),
                next: None,
            });
        };
        let sessions = self
            .db
            .read(async move |db| {
                let mut sessions = Vec::with_capacity(saved.len());
                for session in saved {
                    sessions.push(HarnessSession {
                        thread: bound(db, &harness, &session.id).await?,
                        cwd: session.cwd.display().to_string(),
                        id: session.id,
                        title: session.title,
                        updated_at: session.updated_at,
                    });
                }
                Ok(sessions)
            })
            .await?;
        Ok(HarnessSessions {
            supported: true,
            sessions,
            next,
        })
    }

    /// Imports a session, or returns the thread already bound to it.
    pub(crate) async fn import(self: &Arc<Self>, input: ImportSession) -> Result<Launched, Error> {
        let (harness, config) = self.harness(Some(&input.harness))?;
        let harness_name = harness.to_owned();
        let session_id = input.session.clone();
        let project = input.project.clone();
        let ws = Arc::clone(self);
        let precheck = self
            .db
            .read(async move |db| {
                if let Some(thread) = bound(db, &harness_name, &session_id).await? {
                    return Ok(Err(Launched { thread, run: None }));
                }
                Ok(Ok(ws.checkout_for(db, project.as_deref()).await?))
            })
            .await?;
        let checkout = match precheck {
            Ok(checkout) => checkout,
            Err(launched) => return Ok(launched),
        };
        let mut turns = acp::load_history(
            &self.harness_processes,
            config,
            Path::new(&checkout.cwd),
            &input.session,
            "import",
        )
        .await?
        .unwrap_or_default();
        let mut extracted = Vec::new();
        for turn in &mut turns {
            extracted
                .extend(super::blobs::extract_media_blobs(self, &mut turn.entries, None).await?);
        }
        self.record_import(input, harness.to_owned(), checkout, turns, extracted)
            .await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "an imported session records its harness, options, and transcript together"
    )]
    async fn record_import(
        self: &Arc<Self>,
        input: ImportSession,
        harness_name: String,
        checkout: Checkout,
        turns: Vec<viz_acp::LoadedTurn>,
        extracted: Vec<super::blobs::ExtractedMedia>,
    ) -> Result<Launched, Error> {
        let derived_title = if input.title.is_none() {
            turns
                .first()
                .map(|turn| threads::from_prompt(&turn.prompt))
                .filter(|title| !title.is_empty())
        } else {
            None
        };
        let turns = prepare_turns(self, &input.session, turns).await?;
        let ws = Arc::clone(self);
        let thread = self
            .db
            .write(async move |tx| {
                if let Some(thread) = bound(tx, &harness_name, &input.session).await? {
                    return Ok(thread);
                }
                let thread = threads::create_thread_record(
                    tx,
                    &NewThread {
                        id: None,
                        harness: &harness_name,
                        checkout: &checkout,
                        project: input.project.as_deref(),
                        parent: None,
                        parent_environment: None,
                        title: input.title.as_deref(),
                        session: SavedSession {
                            session_id: Some(input.session.clone()),
                            ..SavedSession::default()
                        },
                    },
                )
                .await?;
                if let Some(title) = derived_title.as_deref() {
                    threads::set_title(tx, thread, title).await?;
                }
                super::blobs::link_media_blobs(tx, thread, &extracted).await?;
                persist_turns(tx, thread, &input.session, &turns).await?;
                tx.after(move || {
                    drop((turns, extracted));
                    ws.relist(thread);
                    ws.prepare(thread);
                });
                Ok(thread)
            })
            .await?;
        Ok(Launched { thread, run: None })
    }
}

struct ImportedTurn {
    prompt: Prompt,
    start: (NewEntry, PreparedEntry),
    /// This turn's publications in [`ImportedTurns::entries`].
    entries: Range<usize>,
    end: (Settlement, PreparedEntry),
}

struct ImportedTurns {
    turns: Vec<ImportedTurn>,
    entries: Vec<Publication>,
}

async fn prepare_turns(
    ws: &Workspace,
    session: &str,
    turns: Vec<viz_acp::LoadedTurn>,
) -> Result<ImportedTurns, Error> {
    let mut publisher = Publisher::default();
    let mut prepared = Vec::with_capacity(turns.len());
    for turn in turns {
        let prompt = Prompt::new(turn.prompt);
        let start = NewEntry::Prompt {
            prompt: prompt.clone(),
        };
        let end = Settlement::imported(turn.answer);
        let start_payload = PreparedEntry::stage(&ws.blobs, &start).await?;
        let end_payload = PreparedEntry::stage(&ws.blobs, &NewEntry::Run(end.end.clone())).await?;
        let first = publisher.len();
        for output in turn.entries {
            publisher.push(ws, None, session, output).await?;
        }
        prepared.push(ImportedTurn {
            prompt,
            start: (start, start_payload),
            entries: first..publisher.len(),
            end: (end, end_payload),
        });
    }
    Ok(ImportedTurns {
        turns: prepared,
        entries: publisher.finish(),
    })
}

async fn persist_turns(
    db: &mut SqliteConnection,
    thread: ThreadId,
    session: &str,
    imported: &ImportedTurns,
) -> Result<(), Error> {
    for turn in &imported.turns {
        let prompt = transcript::append_entry(db, thread, &turn.start.0, &turn.start.1).await?;
        for entry in &imported.entries[turn.entries.clone()] {
            entry.publish(db, thread, session).await?;
        }
        let (settlement, prepared) = &turn.end;
        runs::record_finished(
            db,
            thread,
            &turn.prompt,
            prompt,
            settlement.clone(),
            prepared,
        )
        .await?;
    }
    Ok(())
}

/// The thread already bound to a harness's saved session.
async fn bound(
    db: &mut SqliteConnection,
    harness: &str,
    session: &str,
) -> Result<Option<ThreadId>, Error> {
    let id: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT id FROM threads
         WHERE json_extract(session, '$.session_id') = ?2 AND harness = ?1 LIMIT 1",
    )
    .bind(harness)
    .bind(session)
    .fetch_optional(db)
    .await?;
    match id {
        Some(id) => Ok(Some(ThreadId::from_stored(&id)?)),
        None => Ok(None),
    }
}

/// The thread the harness runs for.
pub(crate) const THREAD_ENV: &str = "VIZ_THREAD";
/// The server socket the CLI should use.
pub(crate) const SOCKET_ENV: &str = "VIZ_SOCKET";
/// The environment the thread runs in.
pub(crate) const ENVIRONMENT_ENV: &str = "VIZ_ENVIRONMENT";

/// What every harness process of this workspace shares.
#[derive(Debug, Clone)]
pub(super) struct AgentContext {
    environment: String,
    socket: PathBuf,
    /// `PATH` with the running `viz` executable's directory first, so the
    /// agent's shell finds the same binary as the server.
    path: Option<OsString>,
}

impl AgentContext {
    pub(super) fn new(environment: &str, socket: &Path) -> Self {
        let dir = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_owned));
        let path = dir.and_then(|dir| {
            let rest = std::env::var_os("PATH").unwrap_or_default();
            std::env::join_paths(std::iter::once(dir).chain(std::env::split_paths(&rest))).ok()
        });
        Self {
            environment: environment.to_owned(),
            socket: socket.to_owned(),
            path,
        }
    }

    /// The variables a harness for `thread` starts with.
    pub(super) fn env(&self, thread: ThreadId) -> Vec<(String, String)> {
        let mut env = vec![
            (THREAD_ENV.to_owned(), thread.to_string()),
            (ENVIRONMENT_ENV.to_owned(), self.environment.clone()),
            (
                SOCKET_ENV.to_owned(),
                self.socket.to_string_lossy().into_owned(),
            ),
        ];
        if let Some(path) = &self.path {
            env.push(("PATH".to_owned(), path.to_string_lossy().into_owned()));
        }
        env
    }

    /// System instructions for `thread`, appended to the harness's own.
    pub(super) fn system_prompt(&self, thread: ThreadId) -> SystemPrompt {
        let text = instructions(thread, &self.environment);
        SystemPrompt::new(vec![ContentBlock::from(text)])
    }
}

fn instructions(thread: ThreadId, environment: &str) -> String {
    format!(
        "\
You are running inside viz, which keeps this conversation as thread {thread} \
in environment {environment}. The `viz` command line talks to it; your shell \
already has VIZ_THREAD set, so commands act on your behalf without you \
passing your own thread id.

Delegate self-contained work to subagents, which run as child threads of \
yours, possibly with another harness or model, in a new worktree, or on \
another environment:

- `viz agent spawn \"<task>\"` starts a subagent and prints its thread id. It \
sees only the text you give it. Options: `--title`, `--worktree` (isolate its \
changes), `--harness`, `--model`, `--env <environment>`, `--to <thread>` (give \
an existing subagent another task), `--wait`.
- Subagents run while you keep working; nothing about them is sent to you. \
`viz agent wait <thread>` blocks until one finishes and prints its result, or \
stops early if it is waiting on a question. `viz agent list` shows your \
subagents with their status and results.
- `viz agent show <thread>` shows one, with the question it is waiting on; \
`viz agent answer <thread> <answer>` answers it; `viz agent cancel <thread>` \
stops it.

Other commands: `viz thread list`, `viz thread read <thread>`, \
`viz thread send <thread> <message>`, `viz harness list`, `viz env list`, \
`viz project list`. Every command takes `--json` for machine-readable output, \
and `viz help <command>` explains it."
    )
}
