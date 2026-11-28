//! Thread bindings, persisted session metadata, and projected summaries.

use serde::{Deserialize, Serialize};
use toasty::{Embed, Executor, Json, Model};
use viz_protocol::{ForkSource, ThreadUpdated};

use super::{
    super::{
        git::Reservations,
        sql::{Conn, exec, row, rows},
    },
    from_json, json, lifecycle, now,
};
use crate::{
    acp::{Desired, Selection},
    error::Error,
    wire::{
        AttachmentCapabilities, Command, ConfigOption, ThreadId, ThreadState, ThreadSummary, Usage,
    },
    workspace::decisions::{
        lifecycle as triage,
        placement::Checkout,
        threads::{Metadata, Title},
    },
};

/// Why a thread continues in a new session whose first prompt carries its
/// earlier turns.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(in crate::workspace) enum Handoff {
    /// It moved away from this directory. Harnesses differ in whether a
    /// restored session follows a new one.
    Moved { from: String },
    /// Forked from another thread; `session` is the source's session to fork
    /// natively, when the harness can.
    Forked {
        #[serde(default)]
        session: Option<String>,
    },
    /// The harness could not reopen the thread's session.
    Reopened,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub(in crate::workspace) struct SavedSession {
    pub(in crate::workspace) session_id: Option<String>,
    pub(in crate::workspace) options: Vec<ConfigOption>,
    pub(in crate::workspace) commands: Vec<Command>,
    pub(in crate::workspace) desired: Desired,
    pub(in crate::workspace) images: bool,
    pub(in crate::workspace) usage: Option<Usage>,
    /// The harness's latest title for the session.
    pub(in crate::workspace) title: Option<String>,
    pub(in crate::workspace) selection: Option<Selection>,
    /// The earlier turns the next prompt must carry, and why.
    pub(in crate::workspace) handoff: Option<Handoff>,
}

#[derive(Debug)]
pub(in crate::workspace) struct Binding {
    pub(in crate::workspace) harness: String,
    pub(in crate::workspace) checkout: Checkout,
    pub(in crate::workspace) project: Option<String>,
    pub(in crate::workspace) parent: Option<ThreadId>,
    pub(in crate::workspace) parent_environment: Option<String>,
    pub(in crate::workspace) session: SavedSession,
}

pub(in crate::workspace) fn binding(db: &Conn, thread: ThreadId) -> Result<Binding, Error> {
    let mut row = row(
        db,
        "SELECT harness, cwd, project, worktree, parent, parent_environment, session FROM threads WHERE id = ?1",
        [thread.into()],
    )?
    .ok_or_else(|| Error::NoThread(thread))?;
    Ok(Binding {
        harness: row.str(0)?,
        checkout: Checkout {
            cwd: row.str(1)?,
            worktree: row.opt_str(3)?,
        },
        project: row.opt_str(2)?,
        parent: row.opt_id(4)?,
        parent_environment: row.opt_str(5)?,
        session: from_json(&row.str(6)?)?,
    })
}

/// A change of metadata as reported to the client.
pub(in crate::workspace) fn updated(prior: &Metadata, next: &Metadata) -> ThreadUpdated {
    ThreadUpdated {
        title: next.title().to_owned(),
        project: next.project.clone(),
        prior_title: prior.title().to_owned(),
        prior_project: prior.project.clone(),
    }
}

/// A thread's user metadata, and whether it runs in a linked worktree.
pub(in crate::workspace) fn metadata(
    db: &Conn,
    thread: ThreadId,
) -> Result<(Metadata, bool), Error> {
    let mut row = row(
        db,
        "SELECT title, user_title, worktree, project FROM threads WHERE id = ?1",
        [thread.into()],
    )?
    .ok_or(Error::NoThread(thread))?;
    let title = row.str(0)?;
    Ok((
        Metadata {
            title: if row.flag(1)? {
                Title::User(title)
            } else {
                Title::Derived(title)
            },
            project: row.opt_str(3)?,
        },
        row.opt_str(2)?.is_some(),
    ))
}

pub(in crate::workspace) fn save_metadata(
    db: &Conn,
    thread: ThreadId,
    metadata: &Metadata,
) -> Result<(), Error> {
    let (title, user) = match &metadata.title {
        Title::Derived(title) => (title, false),
        Title::User(title) => (title, true),
    };
    exec(
        db,
        "UPDATE threads SET title = ?2, user_title = ?3, project = ?4 WHERE id = ?1",
        [
            thread.into(),
            title.as_str().into(),
            user.into(),
            metadata.project.as_deref().into(),
        ],
    )?;
    Ok(())
}

#[derive(Debug, Embed)]
#[column(type = text)]
pub(in crate::workspace) enum SettlementReason {
    User,
    Inactivity,
}

#[derive(Debug, Embed)]
#[column(type = text)]
pub(in crate::workspace) enum AutomaticSettlement {
    Follow,
    Never,
}

#[derive(Debug, Model)]
#[table = "threads"]
#[expect(
    clippy::struct_excessive_bools,
    reason = "separate flags mirror existing SQLite columns"
)]
pub(in crate::workspace) struct StoredThread {
    #[key]
    id: Vec<u8>,
    pub(in crate::workspace) title: String,
    user_title: bool,
    harness: String,
    cwd: String,
    pub(in crate::workspace) project: Option<String>,
    worktree: Option<String>,
    parent: Option<Vec<u8>>,
    parent_environment: Option<String>,
    archived: bool,
    unread: bool,
    pub(in crate::workspace) updated_at: i64,
    session: String,
    model: Option<String>,
    thinking: Option<String>,
    setup_failed: bool,
    settled_at: Option<i64>,
    settled_by: Option<SettlementReason>,
    kept: bool,
    snoozed_until: Option<i64>,
    auto_settle: AutomaticSettlement,
    last_input_at: Option<i64>,
    forked_from: Option<Vec<u8>>,
    forked_at: Option<Vec<u8>>,
    #[column(type = text)]
    access: Option<Json<viz_protocol::AccessMode>>,
}

impl StoredThread {
    pub(in crate::workspace) async fn require(
        db: &mut dyn Executor,
        id: ThreadId,
    ) -> Result<Self, Error> {
        Self::filter_by_id(id.as_uuid().as_bytes().to_vec())
            .first()
            .exec(db)
            .await?
            .ok_or(Error::NoThread(id))
    }

    const fn lifecycle(&self) -> viz_protocol::Lifecycle {
        use viz_protocol::{AutoSettle, Lifecycle, SettledBy, Standing};
        let standing = match (self.settled_at, self.settled_by.as_ref()) {
            (Some(at), Some(reason)) => Standing::Settled {
                at,
                by: match reason {
                    SettlementReason::User => SettledBy::User,
                    SettlementReason::Inactivity => SettledBy::Inactivity,
                },
            },
            _ if self.kept => Standing::Kept,
            _ => Standing::Open,
        };
        Lifecycle {
            standing,
            snoozed_until: self.snoozed_until,
            auto_settle: match self.auto_settle {
                AutomaticSettlement::Follow => AutoSettle::Follow,
                AutomaticSettlement::Never => AutoSettle::Never,
            },
            archived: self.archived,
            unread: self.unread,
        }
    }

    pub(in crate::workspace) async fn touch(
        &mut self,
        db: &mut dyn Executor,
        change: impl FnOnce(&viz_protocol::Lifecycle) -> viz_protocol::Lifecycle,
    ) -> Result<(), Error> {
        use viz_protocol::{AutoSettle, SettledBy, Standing};
        let current = self.lifecycle();
        let next = change(&current);
        let update = self.update().updated_at(now());
        let update = if next == current {
            update
        } else {
            let (settled_at, settled_by, kept) = match next.standing {
                Standing::Open => (None, None, false),
                Standing::Kept => (None, None, true),
                Standing::Settled { at, by } => (
                    Some(at),
                    Some(match by {
                        SettledBy::User => SettlementReason::User,
                        SettledBy::Inactivity => SettlementReason::Inactivity,
                    }),
                    false,
                ),
            };
            update
                .settled_at(settled_at)
                .settled_by(settled_by)
                .kept(kept)
                .snoozed_until(next.snoozed_until)
                .auto_settle(match next.auto_settle {
                    AutoSettle::Follow => AutomaticSettlement::Follow,
                    AutoSettle::Never => AutomaticSettlement::Never,
                })
                .archived(next.archived)
                .unread(next.unread)
        };
        update.exec(db).await?;
        Ok(())
    }

    pub(in crate::workspace) fn into_binding(self) -> Result<Binding, Error> {
        Ok(Binding {
            harness: self.harness,
            checkout: Checkout {
                cwd: self.cwd,
                worktree: self.worktree,
            },
            project: self.project,
            parent: self
                .parent
                .map(|id| uuid::Uuid::from_slice(&id).map(ThreadId::from_uuid))
                .transpose()
                .map_err(Error::corrupt)?,
            parent_environment: self.parent_environment,
            session: from_json(&self.session)?,
        })
    }
}

pub(in crate::workspace) fn require(db: &Conn, thread: ThreadId) -> Result<(), Error> {
    row(db, "SELECT id FROM threads WHERE id = ?1", [thread.into()])?
        .map(|_| ())
        .ok_or_else(|| Error::NoThread(thread))
}

pub(in crate::workspace) async fn thread_cwd(
    db: &mut dyn toasty::Executor,
    thread: ThreadId,
) -> Result<String, Error> {
    StoredThread::filter_by_id(thread.as_uuid().as_bytes().to_vec())
        .select(StoredThread::fields().cwd())
        .first()
        .exec(db)
        .await?
        .ok_or(Error::NoThread(thread))
}

pub(in crate::workspace) fn thread_title(db: &Conn, thread: ThreadId) -> Result<String, Error> {
    row(
        db,
        "SELECT title FROM threads WHERE id = ?1",
        [thread.into()],
    )?
    .ok_or(Error::NoThread(thread))?
    .str(0)
}

pub(in crate::workspace) struct NewThread<'a> {
    pub(in crate::workspace) harness: &'a str,
    pub(in crate::workspace) checkout: &'a Checkout,
    pub(in crate::workspace) project: Option<&'a str>,
    pub(in crate::workspace) parent: Option<ThreadId>,
    pub(in crate::workspace) parent_environment: Option<&'a str>,
    pub(in crate::workspace) title: Option<&'a str>,
    pub(in crate::workspace) session: SavedSession,
}

pub(in crate::workspace) async fn create_thread_record(
    reservations: &Reservations,
    db: &mut dyn Executor,
    new: &NewThread<'_>,
) -> Result<ThreadId, Error> {
    reservations.admit_checkout(new.checkout)?;
    let id = ThreadId::new();
    StoredThread::create()
        .id(id.as_uuid().as_bytes().to_vec())
        .harness(new.harness)
        .cwd(new.checkout.cwd.as_str())
        .project(new.project.map(str::to_owned))
        .worktree(new.checkout.worktree.clone())
        .parent(
            new.parent
                .map(|parent| parent.as_uuid().as_bytes().to_vec()),
        )
        .parent_environment(new.parent_environment.map(str::to_owned))
        .title(new.title.unwrap_or_default())
        .user_title(new.title.is_some())
        .session(json(&new.session)?)
        .updated_at(now())
        .archived(false)
        .unread(false)
        .setup_failed(false)
        .kept(false)
        .auto_settle(AutomaticSettlement::Follow)
        .exec(db)
        .await?;
    Ok(id)
}

pub(in crate::workspace) fn create_thread(
    reservations: &Reservations,
    db: &Conn,
    new: &NewThread<'_>,
) -> Result<ThreadId, Error> {
    reservations.admit_checkout(new.checkout)?;
    let row = row(
        db,
        "INSERT INTO threads (id, harness, cwd, project, parent, parent_environment, title, user_title, session, updated_at, worktree)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11) RETURNING id",
        [
            ThreadId::new().into(),
            new.harness.into(),
            new.checkout.cwd.as_str().into(),
            new.project.into(),
            new.parent.into(),
            new.parent_environment.into(),
            new.title.unwrap_or_default().into(),
            new.title.is_some().into(),
            json(&new.session)?.into(),
            now().into(),
            new.checkout.worktree.as_deref().into(),
        ],
    )?
    .expect("thread INSERT RETURNING yielded one row");
    row.id(0)
}

/// Raw persisted thread record ready to be enriched with harness labels and
/// worktree Git branches outside any database lock.
pub(in crate::workspace) struct ThreadRecord {
    pub(in crate::workspace) summary: ThreadSummary,
    pub(in crate::workspace) activity: triage::Activity,
    pub(in crate::workspace) worktree_path: Option<String>,
}

pub(in crate::workspace) fn thread_rows(
    db: &Conn,
    archived: Option<bool>,
    project: Option<&str>,
) -> Result<Vec<ThreadRecord>, Error> {
    let query = format!(
        "SELECT t.id, t.title, t.parent, t.parent_environment, t.project, t.harness,
            t.model, t.thinking, t.worktree, t.forked_from, t.forked_at, {}
        FROM threads AS t
        WHERE (?1 IS NULL OR t.archived = ?1) AND (?2 IS NULL OR t.project = ?2)",
        lifecycle::COLUMNS
    );
    let now = now();
    rows(db, &query, [archived.into(), project.into()])?
        .map(|row| decode_thread_record(row, now))
        .collect()
}

/// Reads one thread's summary row in `O(1)` for incremental `workspace.delta`
/// fan-out.
pub(in crate::workspace) fn thread_row(
    db: &Conn,
    thread: ThreadId,
) -> Result<Option<ThreadRecord>, Error> {
    let query = format!(
        "SELECT t.id, t.title, t.parent, t.parent_environment, t.project, t.harness,
            t.model, t.thinking, t.worktree, t.forked_from, t.forked_at, {}
        FROM threads AS t
        WHERE t.id = ?1",
        lifecycle::COLUMNS
    );
    let now = now();
    row(db, &query, [thread.into()])?
        .map(|row| decode_thread_record(row, now))
        .transpose()
}

fn decode_thread_record(mut row: super::super::sql::Row, now: i64) -> Result<ThreadRecord, Error> {
    let harness = row.str(5)?;
    let (lifecycle, activity, status) = lifecycle::decode(&mut row, 11)?;
    let id = row.id(0)?;
    let shelf = triage::shelf(&lifecycle, &activity, now);
    let worktree_path = row.opt_str(8)?;
    let summary = ThreadSummary {
        id,
        title: row.str(1)?,
        parent: row.opt_id(2)?,
        parent_environment: row.opt_str(3)?,
        forked_from: row
            .opt_id(9)?
            .map(|thread| {
                Ok::<_, Error>(ForkSource {
                    thread,
                    entry: row.opt_id(10)?,
                })
            })
            .transpose()?,
        project: row.opt_str(4)?,
        worktree: None,
        harness_name: String::new(),
        harness,
        status,
        shelf,
        attention: triage::attention(&lifecycle, &activity),
        waiting_on: activity.waiting_on,
        last_input_at: activity.last_input_at,
        updated_at: activity.updated_at,
        model: row.opt_str(6)?,
        thinking: row.opt_str(7)?,
        lifecycle,
    };
    Ok(ThreadRecord {
        summary,
        activity,
        worktree_path,
    })
}

/// Reads persisted thread state within the caller's snapshot. The caller
/// resolves its worktree branch after releasing the snapshot.
pub(in crate::workspace) async fn state_row(
    db: &mut dyn Executor,
    thread: ThreadId,
) -> Result<(ThreadState, Option<String>), Error> {
    let record = StoredThread::require(db, thread).await?;
    let session: SavedSession = from_json(&record.session)?;
    let (queue, status) = super::super::runs::read_queue(db, thread, record.setup_failed).await?;
    let chosen = record.access.map(|mode| mode.0);
    let project =
        super::requests::project_access(db, record.project.clone(), record.harness.clone()).await?;
    let access = crate::workspace::decisions::requests::access(
        &session.options,
        chosen.as_ref(),
        project.as_ref(),
    );
    let requests = super::requests::StoredRequest::pending(db, thread).await?;
    Ok((
        ThreadState {
            harness: record.harness,
            project: record.project,
            worktree: None,
            cwd: record.cwd,
            status,
            options: session.options,
            commands: session.commands,
            attachments: AttachmentCapabilities {
                images: session.images,
            },
            usage: session.usage,
            queue,
            live: None,
            access,
            requests,
        },
        record.worktree,
    ))
}
