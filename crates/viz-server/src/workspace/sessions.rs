//! Open and configure the worker's ACP session and persist its latest view.
//! Session notifications are read by the worker that owns the process.

use std::{path::Path, sync::Arc};

use toasty::{Executor, Json, Model};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use viz_protocol::ThreadId;

use super::{
    Workspace,
    sql::{Conn, exec, row},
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

impl Workspace {
    pub(super) async fn session<'slot>(
        self: &Arc<Self>,
        thread: ThreadId,
        slot: &'slot mut SessionSlot,
        cancel: &CancellationToken,
    ) -> Result<Bound<'slot>, Error> {
        let Binding {
            harness,
            checkout,
            session,
            project,
            ..
        } = self
            .db
            .orm_read(move |db| {
                Box::pin(async move { StoredThread::require(db, thread).await?.into_binding() })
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
            let handoff = match operation {
                OpenSession::Restore { .. } if fell_back => Some(Some(Handoff::Reopened)),
                OpenSession::Fork { .. } if fell_back => {
                    Some(Some(Handoff::Forked { session: None }))
                }
                OpenSession::Fork { .. } => Some(None),
                OpenSession::Restore { .. } | OpenSession::New => None,
            };
            if session.session_id.as_deref() != Some(running.id()) || handoff.is_some() {
                let handoff = handoff.as_ref().unwrap_or(&session.handoff);
                let running_id = running.id().to_owned();
                let handoff_json = store::json(handoff)?;
                self.db
                    .write(move |conn| {
                        exec(
                            conn,
                            "UPDATE threads SET session = json_set(session, '$.session_id', ?2, '$.handoff', json(?3)) WHERE id = ?1",
                            [thread.into(), running_id.into(), handoff_json.into()],
                        )?;
                        Ok(())
                    })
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
            .write_tx(move |tx| {
                update_catalog(tx, &harness, &snapshot)?;
                persist_snapshot(tx, thread, snapshot, Some(&desired))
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
            .write(move |conn| persist_snapshot(conn, thread, snapshot, None))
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

pub(super) fn catalog(db: &Conn, name: &str) -> Result<Option<Catalog>, Error> {
    row(
        db,
        "SELECT data FROM harness_catalogs WHERE name = ?1",
        [name.into()],
    )?
    .map(|mut row| store::from_json(&row.str(0)?))
    .transpose()
}

pub(super) fn save_catalog(db: &Conn, name: &str, catalog: &Catalog) -> Result<(), Error> {
    exec(
        db,
        "INSERT INTO harness_catalogs (name, data) VALUES (?1, ?2) ON CONFLICT(name) DO UPDATE SET data = excluded.data WHERE data <> excluded.data",
        [name.into(), store::json(catalog)?.into()],
    )?;
    Ok(())
}

fn update_catalog(db: &Conn, name: &str, snapshot: &SessionSnapshot) -> Result<(), Error> {
    let stored = catalog(db, name)?;
    if let Some(updated) = Catalog::merge(stored.as_ref(), &snapshot.options, &snapshot.opened) {
        save_catalog(db, name, &updated)?;
    }
    if !snapshot.commands.is_empty() {
        let commands: Vec<_> = snapshot
            .commands
            .iter()
            .cloned()
            .map(slash_command)
            .collect();
        exec(
            db,
            "UPDATE harness_catalogs SET commands = ?2 WHERE name = ?1",
            [name.into(), store::json(&commands)?.into()],
        )?;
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
pub(super) fn defer_option(
    db: &Conn,
    thread: ThreadId,
    option: &str,
    value: OptionValue,
) -> Result<bool, Error> {
    let mut session = store::binding(db, thread)?.session;
    let before = Labels::from_options(&session.options);
    let (model, thinking) = (
        before.model.map(str::to_owned),
        before.thinking.map(str::to_owned),
    );
    if let Some(shown) = session.options.iter_mut().find(|shown| shown.id == option) {
        shown.value = value.clone();
    }
    session.desired.insert(option.to_owned(), value);
    let after = Labels::from_options(&session.options);
    exec(
        db,
        "UPDATE threads SET session = json_set(session, '$.options', json(?2), '$.desired', json(?3)),
            model = ?4, thinking = ?5 WHERE id = ?1",
        [
            thread.into(),
            store::json(&session.options)?.into(),
            store::json(&session.desired)?.into(),
            after.model.into(),
            after.thinking.into(),
        ],
    )?;
    Ok(after.model != model.as_deref() || after.thinking != thinking.as_deref())
}

pub(super) fn persist_snapshot(
    db: &Conn,
    thread: ThreadId,
    snapshot: SessionSnapshot,
    desired: Option<&Desired>,
) -> Result<bool, Error> {
    let commands: Vec<_> = snapshot.commands.into_iter().map(slash_command).collect();
    let usage = snapshot.usage.map(|usage| viz_protocol::ContextUsage {
        used: usage.used,
        size: usage.size,
    });
    let Labels { model, thinking } = Labels::from_options(&snapshot.options);
    let Some(mut prior) = row(
        db,
        "SELECT title, user_title, model, thinking, setup_failed FROM threads WHERE id = ?1",
        [thread.into()],
    )?
    else {
        return Ok(false);
    };
    let prior_title = prior.str(0)?;
    let title = titles::observed(
        prior_title.clone(),
        prior.flag(1)?,
        snapshot.title.as_deref(),
    );
    let relist = title != prior_title
        || prior.opt_str(2)?.as_deref() != model
        || prior.opt_str(3)?.as_deref() != thinking
        || prior.flag(4)?;
    exec(
        db,
        "UPDATE threads SET
          session = json_set(session, '$.session_id', ?2, '$.options', json(?3), '$.commands', json(?4), '$.images', json(?5), '$.usage', json(?6),
            '$.title', coalesce(?10, json_extract(session, '$.title'))),
          title = ?7,
          model = ?8, thinking = ?9, setup_failed = 0 WHERE id = ?1",
        [
            thread.into(),
            snapshot.session_id.into(),
            store::json(&snapshot.options)?.into(),
            store::json(&commands)?.into(),
            if snapshot.images { "true" } else { "false" }.into(),
            store::json(&usage)?.into(),
            title.into(),
            model.into(),
            thinking.into(),
            snapshot.title.into(),
        ],
    )?;
    if let Some(desired) = desired {
        exec(
            db,
            "UPDATE threads SET session = json_set(session, '$.desired', json(?2), '$.selection', NULL) WHERE id = ?1",
            [thread.into(), store::json(desired)?.into()],
        )?;
    }
    Ok(relist)
}
