//! Open and configure the worker's ACP session and persist its latest view.
//! Session notifications are read by the worker that owns the process.

use std::{path::Path, sync::Arc};

use toasty::{Executor, Json, Model};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use viz_protocol::ThreadId;

use super::{
    Workspace, runs,
    store::{self, Binding, Handoff, StoredThread},
};
use crate::{
    acp::{Catalog, Desired, Housekeeping, OpenSession, Session, SessionSnapshot, housekeep},
    error::Error,
    wire::OptionValue,
    workspace::decisions::{options::Labels, titles},
};

#[derive(Default)]
pub(super) struct SessionSlot {
    pub(super) current: Option<Session>,
    updates: Option<watch::Receiver<()>>,
}

impl SessionSlot {
    /// Releases the session, telling the harness it is closed here.
    pub(super) async fn close(&mut self) {
        self.updates.take();
        if let Some(session) = self.current.take() {
            session.close().await;
        }
    }

    pub(super) fn is_restorable(&self) -> bool {
        self.current.as_ref().is_some_and(Session::is_restorable)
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

fn resolved_handoff(
    operation: OpenSession<'_>,
    current: Option<&Handoff>,
    fell_back: bool,
    restorable: bool,
    has_history: bool,
) -> Option<Handoff> {
    match operation {
        OpenSession::Restore { .. } if fell_back => Some(Handoff::Reopened),
        OpenSession::Fork { .. } if fell_back => Some(Handoff::Forked { session: None }),
        OpenSession::Fork { .. } if restorable => None,
        OpenSession::New if has_history && current.is_none() => Some(Handoff::Reopened),
        OpenSession::Fork { .. } | OpenSession::Restore { .. } | OpenSession::New => {
            current.cloned()
        }
    }
}

impl Workspace {
    pub(super) async fn session<'slot>(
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
            .orm_read(move |db| {
                Box::pin(async move {
                    let binding = StoredThread::require(db, thread).await?.into_binding()?;
                    let has_history = !runs::replay_prompts(db, thread, true).await?.is_empty();
                    Ok((binding, has_history))
                })
            })
            .await?;
        if slot.current.as_ref().is_some_and(Session::is_alive) {
            return Ok(Bound {
                session: slot.current.as_mut().expect("checked live session"),
                harness,
                desired: session.desired,
            });
        }
        slot.close().await;
        let (_, config) = self.harness(Some(&harness))?;
        let endpoint = self.mcp.endpoint(thread);
        let setup = self.session_setup(&checkout.cwd, project).await?;
        let operation = match (session.session_id.as_deref(), &session.handoff) {
            (Some(id), _) => OpenSession::Restore {
                id,
                replay: Some(""),
            },
            (None, Some(Handoff::Forked { session: Some(id) })) => OpenSession::Fork {
                id,
                replay: Some(""),
            },
            (None, _) => OpenSession::New,
        };
        let mut running = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(Error::from(viz_acp::Error::Cancelled)),
            result = Session::open(&self.harness_processes, config, setup, operation, Some(&endpoint), self.client_events(thread)) => result?,
        };
        let setup = async {
            let fell_back = running.take_handoff().is_some();
            tracing::info!(%thread, session = running.id(), ?operation, fell_back, "opened ACP session");
            let handoff = resolved_handoff(
                operation,
                session.handoff.as_ref(),
                fell_back,
                running.is_restorable(),
                has_history,
            );
            let running_id = running.is_restorable().then(|| running.id().to_owned());
            if session.session_id != running_id || handoff != session.handoff {
                self.persist_session_binding(thread, running_id, handoff)
                    .await?;
            }
            let desired = running
                .restore(&session.desired, session.selection.as_ref())
                .await?;
            let desired = self.apply_access(thread, &running, desired).await?;
            let updates = running.watch();
            let relist = self
                .persist_configured_session(thread, &harness, &running, &desired)
                .await?;
            Ok((desired, relist, updates))
        };
        let result = tokio::select! {
            biased;
            () = cancel.cancelled() => Err(Error::from(viz_acp::Error::Cancelled)),
            result = setup => result,
        };
        let (desired, relist, updates) = match result {
            Ok(setup) => setup,
            Err(error) => {
                running.disconnect().await;
                return Err(error);
            }
        };
        slot.updates = Some(updates);
        let session_ref = slot.current.insert(running);
        if relist {
            self.relist(thread);
        } else {
            self.changed(Some(thread));
        }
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
            .orm_write_tx(move |tx| {
                Box::pin(async move {
                    let mut record = StoredThread::require(tx, thread).await?;
                    let mut session = record.saved_session()?;
                    session.session_id = running_id;
                    session.handoff = handoff;
                    record
                        .update()
                        .session(store::json(&session)?)
                        .exec(tx)
                        .await?;
                    Ok(())
                })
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
                .orm_read(move |db| {
                    Box::pin(async move {
                        {
                            Ok(store::StoredProject::require(db, &project)
                                .await?
                                .settings
                                .0)
                        }
                    })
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

    /// Switches a newly opened session to the thread's or project's chosen
    /// harness mode. An explicit override must apply before the turn starts.
    async fn apply_access(
        &self,
        thread: ThreadId,
        session: &Session,
        desired: Desired,
    ) -> Result<Desired, Error> {
        let (chosen, project) = self
            .db
            .orm_snapshot(move |tx| {
                Box::pin(async move { store::read_chosen_access(tx, thread).await })
            })
            .await?;
        let required = chosen.is_some();
        let Some(native) = chosen.or(project).and_then(|mode| mode.native) else {
            return Ok(desired);
        };
        let value = OptionValue::Select(native.value);
        let current = session.snapshot().options;
        if current
            .iter()
            .any(|option| option.id == native.option && option.value == value)
        {
            return Ok(desired);
        }
        match session.configure(&native.option, value, &desired).await {
            Ok(desired) => Ok(desired),
            Err(error) if required || !session.is_alive() => Err(error.into()),
            Err(error) => {
                tracing::warn!(%thread, %error, "applying the chosen access mode");
                Ok(desired)
            }
        }
    }

    pub(super) async fn configure_session(
        self: &Arc<Self>,
        thread: ThreadId,
        slot: &mut SessionSlot,
        cancel: &CancellationToken,
        option: &str,
        value: OptionValue,
    ) -> Result<(), Error> {
        let Bound {
            session,
            harness,
            desired,
        } = self.session(thread, slot, cancel).await?;
        let desired = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(Error::unavailable("ACP configuration cancelled")),
            result = session.configure(option, value, &desired) => result.map_err(|error| match error {
                viz_acp::Error::InvalidOption(_) => Error::invalid(error.to_string()),
                other => other.into(),
            })?,
        };
        let relist = self
            .persist_configured_session(thread, &harness, session, &desired)
            .await?;
        if relist {
            self.relist(thread);
        } else {
            self.changed(Some(thread));
        }
        Ok(())
    }

    async fn persist_configured_session(
        &self,
        thread: ThreadId,
        harness: &str,
        session: &Session,
        desired: &Desired,
    ) -> Result<bool, Error> {
        let snapshot = session.snapshot();
        let harness = harness.to_owned();
        let desired = desired.clone();
        self.db
            .orm_write_tx(move |tx| {
                Box::pin(async move {
                    update_catalog(tx, &harness, &snapshot).await?;
                    persist_snapshot(tx, thread, snapshot, Some(&desired)).await
                })
            })
            .await
    }

    pub(super) async fn refresh_session(
        &self,
        thread: ThreadId,
        slot: &SessionSlot,
    ) -> Result<(), Error> {
        let Some(session) = slot.current.as_ref() else {
            return Ok(());
        };
        let snapshot = session.snapshot();
        let updated = self
            .db
            .orm_write_tx(move |tx| {
                Box::pin(async move { persist_snapshot(tx, thread, snapshot, None).await })
            })
            .await?;
        if updated {
            self.relist(thread);
        } else {
            self.changed(Some(thread));
        }
        Ok(())
    }
}

impl Workspace {
    /// Deletes or archives a thread's saved harness session in the
    /// background, where the harness supports it.
    pub(super) fn housekeep(&self, binding: &Binding, command: Housekeeping) {
        let (Some(id), Some(config)) = (
            binding.session.session_id.clone(),
            self.harnesses.get(&binding.harness).cloned(),
        ) else {
            return;
        };
        let cwd = binding.checkout.cwd.clone();
        let harnesses = Arc::clone(&self.harness_processes);
        self.jobs.spawn(async move {
            match housekeep(&harnesses, &config, Path::new(&cwd), &id, command).await {
                Ok(done) => {
                    tracing::debug!(session = %id, ?command, done, "ACP session housekeeping");
                }
                Err(error) => {
                    tracing::warn!(session = %id, ?command, %error, "ACP session housekeeping");
                }
            }
        });
    }

    /// Names the thread's open session after the user's title.
    pub(super) async fn title_session(&self, thread: ThreadId, slot: &SessionSlot, title: &str) {
        let Some(session) = slot.current.as_ref().filter(|session| session.is_alive()) else {
            return;
        };
        if let Err(error) = session.set_title(title).await {
            tracing::warn!(%thread, %error, "naming the ACP session");
        }
    }
}

pub(super) struct Bound<'slot> {
    pub(super) session: &'slot mut Session,
    harness: String,
    desired: Desired,
}

#[derive(Debug, Model)]
#[table = "harness_catalogs"]
pub(super) struct StoredCatalog {
    #[key]
    name: String,
    #[column(type = text)]
    pub(super) data: Json<Catalog>,
    #[column(type = text)]
    pub(super) commands: Option<Json<Vec<viz_protocol::SlashCommand>>>,
}

impl StoredCatalog {
    pub(super) async fn load(db: &mut dyn Executor, name: &str) -> Result<Option<Catalog>, Error> {
        Ok(Self::filter_by_name(name)
            .select(Self::fields().data())
            .first()
            .exec(db)
            .await?
            .map(|catalog| catalog.0))
    }

    pub(super) async fn save(
        db: &mut dyn Executor,
        name: &str,
        data: Catalog,
    ) -> Result<(), Error> {
        if Self::load(db, name).await?.as_ref() != Some(&data) {
            Self::upsert_by_name(name).data(Json(data)).exec(db).await?;
        }
        Ok(())
    }
}

async fn update_catalog(
    db: &mut dyn Executor,
    name: &str,
    snapshot: &SessionSnapshot,
) -> Result<(), Error> {
    let stored = StoredCatalog::load(db, name).await?;
    if let Some(updated) = Catalog::merge(stored.as_ref(), &snapshot.options, &snapshot.opened) {
        StoredCatalog::save(db, name, updated).await?;
    }
    if !snapshot.commands.is_empty() {
        let commands = snapshot
            .commands
            .iter()
            .cloned()
            .map(slash_command)
            .collect();
        StoredCatalog::filter_by_name(name)
            .update()
            .commands(Some(Json(commands)))
            .exec(db)
            .await?;
    }
    Ok(())
}

fn slash_command(command: viz_acp::Command) -> viz_protocol::SlashCommand {
    let source = if command.skill.is_some() {
        viz_protocol::CommandSource::Skill
    } else if command.name.starts_with("mcp:") {
        viz_protocol::CommandSource::Mcp
    } else {
        viz_protocol::CommandSource::Command
    };
    viz_protocol::SlashCommand {
        name: command.name,
        description: command.description,
        hint: command.hint,
        source,
    }
}

/// Saves `value` as the thread's choice for `option` while a turn holds the
/// session, showing it in the thread's options until the harness reports
/// otherwise. Returns whether the thread's summary labels changed.
pub(super) async fn defer_option(
    db: &mut dyn Executor,
    thread: ThreadId,
    option: &str,
    value: OptionValue,
) -> Result<bool, Error> {
    let mut record = StoredThread::require(db, thread).await?;
    let mut session = record.saved_session()?;
    let before = Labels::from_options(&session.options);
    let model = before.model.map(str::to_owned);
    let thinking = before.thinking.map(str::to_owned);
    if let Some(shown) = session.options.iter_mut().find(|shown| shown.id == option) {
        shown.value = value.clone();
    }
    session.desired.insert(option.to_owned(), value);
    let after = Labels::from_options(&session.options);
    let relist = after.model != model.as_deref() || after.thinking != thinking.as_deref();
    record
        .update()
        .session(store::json(&session)?)
        .model(after.model.map(str::to_owned))
        .thinking(after.thinking.map(str::to_owned))
        .exec(db)
        .await?;
    Ok(relist)
}

pub(super) async fn persist_snapshot(
    db: &mut dyn Executor,
    thread: ThreadId,
    snapshot: SessionSnapshot,
    desired: Option<&Desired>,
) -> Result<bool, Error> {
    let Some(mut record) = StoredThread::filter_by_id(thread.as_uuid().as_bytes().to_vec())
        .first()
        .exec(db)
        .await?
    else {
        return Ok(false);
    };
    let mut session = record.saved_session()?;
    let title = titles::observed(
        record.title.clone(),
        record.user_title,
        snapshot.title.as_deref(),
    );
    session.options = snapshot.options;
    session.commands = snapshot.commands.into_iter().map(slash_command).collect();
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
    let Labels { model, thinking } = Labels::from_options(&session.options);
    let relist = title != record.title
        || model != record.model.as_deref()
        || thinking != record.thinking.as_deref()
        || record.setup_failed;
    record
        .update()
        .session(store::json(&session)?)
        .title(title)
        .model(model.map(str::to_owned))
        .thinking(thinking.map(str::to_owned))
        .setup_failed(false)
        .exec(db)
        .await?;
    Ok(relist)
}
