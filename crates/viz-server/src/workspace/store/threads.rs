//! Thread records, their persisted session, and projected summaries.

use serde::{Deserialize, Deserializer, Serialize, de::DeserializeOwned};
use sqlx::SqliteConnection;
use uuid::Uuid;
use viz_protocol::{Lifecycle, OptionChange, OptionRole, OptionValue, Standing, ThreadUpdated};

use super::{super::git, json, lifecycle, now};
use crate::{
    acp::{Desired, Selection},
    error::Error,
    wire::{
        AttachmentCapabilities, CapacityWait, Command, ConfigOption, SetupFailure, ThreadId,
        ThreadState, ThreadSummary, ThreadWorktree, Usage,
    },
    workspace::{
        StoredId,
        decisions::{
            lifecycle as triage,
            placement::Checkout,
            threads::{Metadata, Title},
        },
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
    /// The harness could not reopen the thread's session.
    Reopened,
}

/// An accepted configuration batch, pending until its thread task reports the
/// outcome.
#[derive(Debug, Serialize, Deserialize)]
pub(in crate::workspace) struct Configuration {
    pub id: Uuid,
    pub changes: Vec<OptionChange>,
}

/// What the server keeps about a thread's ACP session.
///
/// The harness's options and commands are a cache of what it last reported;
/// one this version cannot read is dropped and reported again when the session
/// opens, rather than making the thread unreadable.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub(in crate::workspace) struct SavedSession {
    pub(in crate::workspace) session_id: Option<String>,
    #[serde(deserialize_with = "or_default")]
    pub(in crate::workspace) options: Vec<ConfigOption>,
    #[serde(deserialize_with = "or_default")]
    pub(in crate::workspace) commands: Vec<Command>,
    pub(in crate::workspace) desired: Desired,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(in crate::workspace) configurations: Vec<Configuration>,
    pub(in crate::workspace) images: bool,
    #[serde(deserialize_with = "or_default")]
    pub(in crate::workspace) usage: Option<Usage>,
    /// The harness's latest title for the session.
    pub(in crate::workspace) title: Option<String>,
    pub(in crate::workspace) selection: Option<Selection>,
    /// The project's default model when the thread launched. A new session
    /// applies it in place of the harness's configured model, below every
    /// explicit choice; see `launch_defaults`.
    pub(in crate::workspace) default_model: Option<String>,
    /// The earlier turns the next prompt must carry, and why.
    pub(in crate::workspace) handoff: Option<Handoff>,
}

impl SavedSession {
    /// The raw model id the thread last chose, if any. The `threads.model`
    /// column is the display label, so quota groups must resolve this instead.
    pub(in crate::workspace) fn model(&self) -> Option<&str> {
        self.options
            .iter()
            .find(|option| option.role() == OptionRole::Model)
            .and_then(|option| match &option.value {
                OptionValue::Select(value) => Some(value.as_str()),
                OptionValue::Boolean(_) => None,
            })
            .or_else(|| {
                self.selection
                    .as_ref()
                    .and_then(|selection| selection.model.as_deref())
            })
            .or_else(|| {
                self.desired.get("model").and_then(|value| match value {
                    OptionValue::Select(value) => Some(value.as_str()),
                    OptionValue::Boolean(_) => None,
                })
            })
            .or(self.default_model.as_deref())
    }
}

/// Reads a cached value, or its default when this version cannot.
pub(in crate::workspace) fn or_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned + Default,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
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

/// A change of metadata as reported to the client.
pub(in crate::workspace) fn updated(prior: &Metadata, next: &Metadata) -> ThreadUpdated {
    ThreadUpdated {
        title: next.title().to_owned(),
        project: next.project.clone(),
        prior_title: prior.title().to_owned(),
        prior_project: prior.project.clone(),
    }
}

pub(in crate::workspace) async fn save_metadata(
    db: &mut SqliteConnection,
    thread: ThreadId,
    metadata: &Metadata,
) -> Result<(), Error> {
    let (title, user) = match &metadata.title {
        Title::Derived(title) => (title, false),
        Title::User(title) => (title, true),
    };
    let __sqlx_arg91_0 = thread.stored();
    let __sqlx_arg91_1 = title;
    let __sqlx_arg91_2 = user;
    let __sqlx_arg91_3 = metadata.project.as_deref();
    sqlx::query!(
        "UPDATE threads SET title = ?2, user_title = ?3, project = ?4 WHERE id = ?1",
        __sqlx_arg91_0,
        __sqlx_arg91_1,
        __sqlx_arg91_2,
        __sqlx_arg91_3,
    )
    .execute(db)
    .await?;
    Ok(())
}

/// One row of `threads`.
#[derive(Debug)]
pub(in crate::workspace) struct StoredThread {
    pub(in crate::workspace) id: ThreadId,
    pub(in crate::workspace) title: String,
    pub(in crate::workspace) user_title: bool,
    pub(in crate::workspace) harness: String,
    pub(in crate::workspace) cwd: String,
    pub(in crate::workspace) project: Option<String>,
    pub(in crate::workspace) worktree: Option<String>,
    parent: Option<ThreadId>,
    parent_environment: Option<String>,
    lifecycle: Lifecycle,
    pub(in crate::workspace) updated_at: i64,
    session: String,
    pub(in crate::workspace) model: Option<String>,
    pub(in crate::workspace) thinking: Option<String>,
    /// Why setup failed, as JSON. Its presence is the failure flag.
    setup_failure: Option<String>,
    pub(in crate::workspace) last_input_at: Option<i64>,
    /// The quota group this thread is waiting on, if it has asked for a slot
    /// and not yet started.
    capacity_group: Option<String>,
    branch: Option<String>,
}

/// The raw row shape before ids and lifecycles are decoded.
#[derive(Debug, sqlx::FromRow)]
struct ThreadRow {
    id: Vec<u8>,
    title: String,
    user_title: i64,
    harness: String,
    cwd: String,
    project: Option<String>,
    worktree: Option<String>,
    parent: Option<Vec<u8>>,
    parent_environment: Option<String>,
    archived: i64,
    unread: i64,
    updated_at: i64,
    session: String,
    model: Option<String>,
    thinking: Option<String>,
    settled_at: Option<i64>,
    last_input_at: Option<i64>,
    setup_failure: Option<String>,
    capacity_group: Option<String>,
    branch: Option<String>,
}

impl ThreadRow {
    fn into_stored(self) -> Result<StoredThread, Error> {
        Ok(StoredThread {
            id: ThreadId::from_stored(&self.id)?,
            title: self.title,
            user_title: self.user_title != 0,
            harness: self.harness,
            cwd: self.cwd,
            project: self.project,
            worktree: self.worktree,
            parent: self
                .parent
                .as_deref()
                .map(ThreadId::from_stored)
                .transpose()?,
            parent_environment: self.parent_environment,
            lifecycle: Lifecycle {
                standing: self
                    .settled_at
                    .map_or(Standing::Open, |at| Standing::Settled { at }),
                archived: self.archived != 0,
                unread: self.unread != 0,
            },
            updated_at: self.updated_at,
            session: self.session,
            model: self.model,
            thinking: self.thinking,
            setup_failure: self.setup_failure,
            last_input_at: self.last_input_at,
            capacity_group: self.capacity_group,
            branch: self.branch,
        })
    }
}

impl StoredThread {
    pub(in crate::workspace) async fn find(
        db: &mut SqliteConnection,
        id: ThreadId,
    ) -> Result<Option<Self>, Error> {
        let __sqlx_arg92_0 = id.stored();
        let row = sqlx::query_as!(
            ThreadRow,
            "SELECT id, title, user_title, harness, cwd, project, worktree, parent,
                    parent_environment, archived, unread, updated_at, session, model, thinking,
                    settled_at, last_input_at, setup_failure, capacity_group,
                    (SELECT branch FROM checkouts WHERE path = threads.worktree) AS branch
             FROM threads WHERE id = ?1",
            __sqlx_arg92_0,
        )
        .fetch_optional(db)
        .await?;
        row.map(ThreadRow::into_stored).transpose()
    }

    pub(in crate::workspace) async fn require(
        db: &mut SqliteConnection,
        id: ThreadId,
    ) -> Result<Self, Error> {
        Self::find(db, id).await?.ok_or(Error::NoThread(id))
    }

    /// Whether setup failed and has not succeeded since.
    pub(in crate::workspace) const fn setup_failed(&self) -> bool {
        self.setup_failure.is_some()
    }

    /// The recorded setup failure, decoded from its column.
    fn setup_failure(&self) -> Result<Option<SetupFailure>, Error> {
        self.setup_failure
            .as_deref()
            .map(super::from_json)
            .transpose()
    }

    pub(in crate::workspace) fn lifecycle(&self) -> Lifecycle {
        self.lifecycle.clone()
    }

    pub(in crate::workspace) fn metadata(&self) -> Metadata {
        Metadata {
            title: if self.user_title {
                Title::User(self.title.clone())
            } else {
                Title::Derived(self.title.clone())
            },
            project: self.project.clone(),
        }
    }

    pub(in crate::workspace) fn saved_session(&self) -> SavedSession {
        decode_session(self.id, &self.session)
    }

    pub(in crate::workspace) fn worktree(&self) -> Option<ThreadWorktree> {
        self.worktree.as_ref().map(|path| ThreadWorktree {
            path: path.clone(),
            branch: self.branch.clone(),
        })
    }

    pub(in crate::workspace) fn into_binding(self) -> Binding {
        Binding {
            session: decode_session(self.id, &self.session),
            harness: self.harness,
            checkout: Checkout {
                cwd: self.cwd,
                worktree: self.worktree,
            },
            project: self.project,
            parent: self.parent,
            parent_environment: self.parent_environment,
        }
    }

    fn into_summary(self, activity: lifecycle::StoredActivity) -> ThreadRecord {
        let lifecycle = self.lifecycle();
        let (activity, status) = activity.into_activity(&self);
        ThreadRecord {
            summary: ThreadSummary {
                id: self.id,
                title: self.title,
                parent: self.parent,
                parent_environment: self.parent_environment,
                project: self.project,
                worktree: self.worktree.map(|path| ThreadWorktree {
                    path,
                    branch: self.branch,
                }),
                harness_name: String::new(),
                harness: self.harness,
                status,
                shelf: triage::shelf(&lifecycle, &activity),
                attention: triage::attention(&lifecycle, &activity),
                waiting_on: activity.waiting_on,
                last_input_at: activity.last_input_at,
                updated_at: activity.updated_at,
                model: self.model,
                thinking: self.thinking,
                lifecycle,
            },
            activity,
        }
    }
}

/// The raw model id in a persisted session row, for admission queries that do
/// not need the rest of the thread.
pub(in crate::workspace) fn session_model(thread: ThreadId, text: &str) -> Option<String> {
    decode_session(thread, text).model().map(str::to_owned)
}

/// A session this version cannot read at all starts over: the harness reports
/// its options again, and the thread hands its history to a new session.
fn decode_session(thread: ThreadId, text: &str) -> SavedSession {
    serde_json::from_str(text).unwrap_or_else(|error| {
        tracing::warn!(%thread, error = &error as &dyn std::error::Error, "discarding an unreadable saved session");
        SavedSession {
            handoff: Some(Handoff::Reopened),
            ..SavedSession::default()
        }
    })
}

pub(in crate::workspace) async fn pending_configurations(
    db: &mut SqliteConnection,
) -> Result<Vec<(ThreadId, Uuid)>, Error> {
    let rows = sqlx::query!(
        "SELECT id, session FROM threads
         WHERE json_array_length(session, '$.configurations') > 0",
    )
    .fetch_all(db)
    .await?;
    let mut pending = Vec::new();
    for row in rows {
        let thread = ThreadId::from_stored(&row.id)?;
        let saved = decode_session(thread, &row.session);
        pending.extend(
            saved
                .configurations
                .into_iter()
                .map(|batch| (thread, batch.id)),
        );
    }
    Ok(pending)
}

pub(in crate::workspace) async fn thread_exists(
    db: &mut SqliteConnection,
    id: ThreadId,
) -> Result<bool, Error> {
    let __sqlx_arg93_0 = id.stored();
    Ok(sqlx::query_scalar!(
        "SELECT EXISTS (SELECT 1 FROM threads WHERE id = ?1) != 0",
        __sqlx_arg93_0,
    )
    .fetch_one(db)
    .await?
        != 0)
}

pub(in crate::workspace) async fn require_thread(
    db: &mut SqliteConnection,
    id: ThreadId,
) -> Result<(), Error> {
    if thread_exists(db, id).await? {
        Ok(())
    } else {
        Err(Error::NoThread(id))
    }
}

pub(in crate::workspace) async fn save_session(
    db: &mut SqliteConnection,
    thread: ThreadId,
    session: &SavedSession,
) -> Result<(), Error> {
    let __sqlx_arg94_0 = thread.stored();
    let __sqlx_arg94_1 = json(session)?;
    sqlx::query!(
        "UPDATE threads SET session = ?2 WHERE id = ?1",
        __sqlx_arg94_0,
        __sqlx_arg94_1,
    )
    .execute(db)
    .await?;
    Ok(())
}

/// Records activity on a thread now, moving its lifecycle as `change` says.
pub(in crate::workspace) async fn touch(
    db: &mut SqliteConnection,
    thread: ThreadId,
    change: impl FnOnce(&Lifecycle) -> Lifecycle,
) -> Result<(), Error> {
    let current = StoredThread::require(db, thread).await?.lifecycle();
    save_lifecycle(db, thread, &change(&current)).await?;
    let __sqlx_arg95_0 = thread.stored();
    let __sqlx_arg95_1 = now();
    sqlx::query!(
        "UPDATE threads SET updated_at = ?2 WHERE id = ?1",
        __sqlx_arg95_0,
        __sqlx_arg95_1,
    )
    .execute(db)
    .await?;
    Ok(())
}

pub(in crate::workspace) async fn save_lifecycle(
    db: &mut SqliteConnection,
    thread: ThreadId,
    lifecycle: &Lifecycle,
) -> Result<(), Error> {
    let settled_at = match lifecycle.standing {
        Standing::Open => None,
        Standing::Settled { at } => Some(at),
    };
    let __sqlx_arg96_0 = thread.stored();
    let __sqlx_arg96_1 = settled_at;
    let __sqlx_arg96_2 = lifecycle.archived;
    let __sqlx_arg96_3 = lifecycle.unread;
    sqlx::query!(
        "UPDATE threads SET settled_at = ?2, archived = ?3, unread = ?4 WHERE id = ?1",
        __sqlx_arg96_0,
        __sqlx_arg96_1,
        __sqlx_arg96_2,
        __sqlx_arg96_3,
    )
    .execute(db)
    .await?;
    Ok(())
}

pub(in crate::workspace) async fn set_title(
    db: &mut SqliteConnection,
    thread: ThreadId,
    title: &str,
) -> Result<(), Error> {
    let __sqlx_arg97_0 = thread.stored();
    let __sqlx_arg97_1 = title;
    sqlx::query!(
        "UPDATE threads SET title = ?2 WHERE id = ?1",
        __sqlx_arg97_0,
        __sqlx_arg97_1,
    )
    .execute(db)
    .await?;
    Ok(())
}

/// Records why setup failed. The detail's presence is the thread's failure
/// state.
pub(in crate::workspace) async fn record_setup_failure(
    db: &mut SqliteConnection,
    thread: ThreadId,
    failure: &SetupFailure,
) -> Result<(), Error> {
    let __sqlx_arg98_0 = thread.stored();
    let __sqlx_arg98_1 = json(failure)?;
    sqlx::query!(
        "UPDATE threads SET setup_failure = ?2 WHERE id = ?1",
        __sqlx_arg98_0,
        __sqlx_arg98_1,
    )
    .execute(db)
    .await?;
    Ok(())
}

/// Marks a thread read, returning whether it was unread.
pub(in crate::workspace) async fn mark_read(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<bool, Error> {
    require_thread(db, thread).await?;
    let __sqlx_arg99_0 = thread.stored();
    Ok(sqlx::query!(
        "UPDATE threads SET unread = 0 WHERE id = ?1 AND unread = 1",
        __sqlx_arg99_0,
    )
    .execute(db)
    .await?
    .rows_affected()
        > 0)
}

pub(in crate::workspace) async fn thread_cwd(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<String, Error> {
    let __sqlx_arg100_0 = thread.stored();
    sqlx::query_scalar!("SELECT cwd FROM threads WHERE id = ?1", __sqlx_arg100_0,)
        .fetch_optional(db)
        .await?
        .ok_or(Error::NoThread(thread))
}

pub(in crate::workspace) struct NewThread<'a> {
    pub(in crate::workspace) id: Option<ThreadId>,
    pub(in crate::workspace) harness: &'a str,
    pub(in crate::workspace) checkout: &'a Checkout,
    pub(in crate::workspace) project: Option<&'a str>,
    pub(in crate::workspace) parent: Option<ThreadId>,
    pub(in crate::workspace) parent_environment: Option<&'a str>,
    pub(in crate::workspace) title: Option<&'a str>,
    pub(in crate::workspace) session: SavedSession,
}

pub(in crate::workspace) async fn create_thread_record(
    db: &mut SqliteConnection,
    new: &NewThread<'_>,
) -> Result<ThreadId, Error> {
    git::admit_checkout(db, new.checkout).await?;
    let id = new.id.unwrap_or_else(ThreadId::new);
    let __sqlx_arg101_0 = id.stored();
    let __sqlx_arg101_1 = new.title.unwrap_or_default();
    let __sqlx_arg101_2 = new.title.is_some();
    let __sqlx_arg101_3 = new.harness;
    let __sqlx_arg101_4 = new.checkout.cwd.as_str();
    let __sqlx_arg101_5 = new.project;
    let __sqlx_arg101_6 = new.checkout.worktree.as_deref();
    let __sqlx_arg101_7 = new.parent.map(StoredId::stored);
    let __sqlx_arg101_8 = new.parent_environment;
    let __sqlx_arg101_9 = json(&new.session)?;
    let __sqlx_arg101_10 = now();
    sqlx::query!(
        "INSERT INTO threads (id, title, user_title, harness, cwd, project, worktree, parent,
            parent_environment, session, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        __sqlx_arg101_0,
        __sqlx_arg101_1,
        __sqlx_arg101_2,
        __sqlx_arg101_3,
        __sqlx_arg101_4,
        __sqlx_arg101_5,
        __sqlx_arg101_6,
        __sqlx_arg101_7,
        __sqlx_arg101_8,
        __sqlx_arg101_9,
        __sqlx_arg101_10,
    )
    .execute(db)
    .await?;
    Ok(id)
}

/// Persisted summary and the activity used to sort it.
pub(in crate::workspace) struct ThreadRecord {
    pub(in crate::workspace) summary: ThreadSummary,
    pub(in crate::workspace) activity: triage::Activity,
}

pub(in crate::workspace) async fn thread_rows(
    db: &mut SqliteConnection,
    archived: Option<bool>,
    project: Option<&str>,
) -> Result<Vec<ThreadRecord>, Error> {
    let mut activities = lifecycle::activities(db, None, archived, project).await?;
    let __sqlx_arg102_0 = archived;
    let __sqlx_arg102_1 = project;
    let rows = sqlx::query_as!(
        ThreadRow,
        "SELECT id, title, user_title, harness, cwd, project, worktree, parent,
                parent_environment, archived, unread, updated_at, session, model, thinking,
                settled_at, last_input_at, setup_failure, capacity_group,
                (SELECT branch FROM checkouts WHERE path = threads.worktree) AS branch
         FROM threads
         WHERE (?1 IS NULL OR archived = ?1) AND (?2 IS NULL OR project = ?2)",
        __sqlx_arg102_0,
        __sqlx_arg102_1,
    )
    .fetch_all(db)
    .await?;
    let mut records = Vec::with_capacity(rows.len());
    for row in rows {
        let record = row.into_stored()?;
        let activity = activities
            .remove(&record.id)
            .ok_or_else(|| Error::corrupt("missing thread activity"))?;
        records.push(record.into_summary(activity));
    }
    Ok(records)
}

/// Reads one thread's summary in constant queries for incremental deltas.
pub(in crate::workspace) async fn thread_row(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<Option<ThreadRecord>, Error> {
    let Some(record) = StoredThread::find(db, thread).await? else {
        return Ok(None);
    };
    let activity = lifecycle::activity(db, thread).await?;
    Ok(Some(record.into_summary(activity)))
}

/// Reads persisted thread state within the caller's snapshot.
pub(in crate::workspace) async fn state_row(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<ThreadState, Error> {
    let record = StoredThread::require(db, thread).await?;
    let session = record.saved_session();
    let projected =
        super::super::sessions::projected_options(db, &record.harness, &session).await?;
    let status = super::super::runs::read_status(db, thread, record.setup_failed()).await?;
    let requests = crate::workspace::requests::pending_requests(db, thread).await?;
    let queue = super::super::runs::read_queue(db, thread).await?;
    let held = !queue.is_empty() && super::super::runs::is_held(db, thread).await?;
    let setup_failure = record.setup_failure()?;
    Ok(ThreadState {
        harness: record.harness,
        project: record.project,
        worktree: record.worktree.map(|path| ThreadWorktree {
            path,
            branch: record.branch,
        }),
        cwd: record.cwd,
        status,
        options: projected.unwrap_or(session.options),
        commands: session.commands,
        attachments: AttachmentCapabilities {
            images: session.images,
        },
        usage: session.usage,
        live: None,
        requests,
        requests_next: None,
        queue: queue.into_iter().map(Into::into).collect(),
        queue_next: None,
        held,
        setup_failure,
        capacity: record.capacity_group.map(|group| CapacityWait { group }),
    })
}
