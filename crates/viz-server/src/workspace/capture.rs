//! What a write changed, named by the rows it touched.
//!
//! [`TABLES`] gives every application table one disposition. When the
//! database opens, [`Capture::resolve`] checks it against the migrated schema
//! by name: every table is classified, every named column exists with the
//! type its key needs, and each column is read at the position SQLite itself
//! reports. The preupdate callback copies only those key columns of each row's
//! old and new images. The transaction then resolves them into [`Key`]s and
//! projects the keys before it commits, and publishes the [`Work`] they name
//! with its records.

use std::collections::{BTreeSet, HashMap};

use sqlx::{
    Decode, Sqlite, SqliteConnection,
    sqlite::{PreupdateHookResult, SqliteOperation},
};
use viz_protocol::{DraftId, EntryId, RunId, ThreadId};

use super::StoredId as _;
use crate::error::Error;

/// A projection one transaction changed. Records are published in this
/// order.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Key {
    Entry(EntryId),
    Project(String),
    /// A thread's directory summary.
    Summary(ThreadId),
    /// A thread's full state.
    State(ThreadId),
    Draft(DraftId),
    Child(ThreadId),
    /// The set of checkout paths changed: a project was added or removed, or
    /// a thread gained, lost, or moved its worktree. Publishes nothing by
    /// itself; it tells the writer to reconcile checkout membership.
    CheckoutPaths,
}

impl Key {
    /// Both projections of `thread`.
    pub(super) const fn thread(thread: ThreadId) -> [Self; 2] {
        [Self::Summary(thread), Self::State(thread)]
    }
}

/// Durable work a commit may have made ready, named for the owner that does
/// it. A hint only: the owner rereads the rows and acts on what they say.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Work {
    /// A thread's runs, questions or preparation changed. Its task rechecks
    /// what to claim, stop, steer, answer or open.
    Thread(ThreadId),
    /// A delegated task changed. Its driver rechecks it.
    Delegation(RunId),
    /// A reminder was set or settled. The timer task rechecks when the
    /// next comes due.
    Reminders,
    /// A dream started or moved on, or a bot's home appeared or went. The
    /// timer task rechecks bots' dreams.
    Dreams,
    /// A bot's Discord outbox changed. Each bot's connection rechecks what it
    /// has to send.
    Outbox,
}

/// What a captured column's value names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Names {
    /// A project path.
    Project,
    /// A thread ID, whose directory summary the row shows in.
    Summary,
    /// A thread ID, whose state the row shows in.
    State,
    Entry,
    Draft,
    /// A delegated thread's ID, whose child record the row is.
    Child,
    /// A run request ID, whose thread's state the row shows in.
    Request,
    /// A configuration batch ID, whose thread's state the row shows in.
    Configuration,
    /// A thread ID. A task's child record shows only while the thread that
    /// delegated it exists.
    Delegator,
    /// A thread ID, whose task the row is work for.
    Work,
    /// A delegated task's ID, whose driver the row is work for.
    Delegation,
    /// A reminder's ID: the row is work for the timer task.
    Reminder,
    /// A dream's ID: the row is work for the timer task.
    Dream,
    /// A bot's handle: the row is work for its connection.
    Outbox,
    /// A checkout path. Changing the value changes checkout membership.
    Checkout,
    /// A bot's handle, whose home the row is. Its home appearing or going is
    /// work for the timer task, which watches homes for idle dreams.
    Home,
}

impl Names {
    /// The declared column type the value is read as.
    const fn column_type(self) -> &'static str {
        match self {
            Self::Project | Self::Checkout | Self::Home | Self::Outbox => "TEXT",
            Self::Summary
            | Self::State
            | Self::Entry
            | Self::Draft
            | Self::Child
            | Self::Request
            | Self::Configuration
            | Self::Delegator
            | Self::Work
            | Self::Delegation
            | Self::Reminder
            | Self::Dream => "BLOB",
        }
    }
}

/// How one table's writes reach clients.
enum Disposition {
    /// The named columns of each written row hold the keys it changes.
    Projected(&'static [(&'static str, Names)]),
    /// No projection reads these rows; a comment on its row says who does.
    Unobserved,
}

use Disposition::{Projected, Unobserved};

/// Every application table, by name. A new table needs a row here; opening
/// the database fails until it has one.
const TABLES: &[(&str, Disposition)] = &[
    // Read once at startup; the environment's identity never changes.
    ("environment", Unobserved),
    // Startup reconciles unfinished checkouts before accepting requests.
    ("unbound_checkouts", Unobserved),
    (
        "projects",
        Projected(&[("path", Names::Project), ("path", Names::Checkout)]),
    ),
    (
        "threads",
        Projected(&[
            ("id", Names::Summary),
            ("id", Names::State),
            ("id", Names::Delegator),
            ("worktree", Names::Checkout),
            ("bot", Names::Home),
        ]),
    ),
    ("segments", Projected(&[("thread", Names::State)])),
    (
        "thread_additional_directories",
        Projected(&[("thread", Names::State)]),
    ),
    ("thread_subagents", Projected(&[("thread", Names::State)])),
    ("thread_work", Projected(&[("thread", Names::State)])),
    ("thread_preparations", Projected(&[("thread", Names::Work)])),
    ("thread_options", Projected(&[("thread", Names::State)])),
    (
        "thread_option_choices",
        Projected(&[("thread", Names::State)]),
    ),
    (
        "thread_option_thinking",
        Projected(&[("thread", Names::State)]),
    ),
    (
        "thread_option_thinking_choices",
        Projected(&[("thread", Names::State)]),
    ),
    ("thread_commands", Projected(&[("thread", Names::State)])),
    // The thread's task reads them when its session opens.
    ("thread_desired_options", Unobserved),
    (
        "thread_configurations",
        Projected(&[("thread", Names::State), ("thread", Names::Work)]),
    ),
    (
        "thread_configuration_changes",
        Projected(&[("configuration", Names::Configuration)]),
    ),
    (
        "runs",
        Projected(&[
            ("thread", Names::Summary),
            ("thread", Names::State),
            ("thread", Names::Work),
        ]),
    ),
    // A run's prompt reaches clients as its entry.
    ("run_prompt_refs", Unobserved),
    // The thread's task reads it when it sends the run's prompt.
    ("run_bot_context", Unobserved),
    // A fired one reaches clients as its run's entry.
    ("reminders", Projected(&[("id", Names::Reminder)])),
    // The timer task reads them, and a firing reaches clients as its run's
    // entry. Schedules themselves live in bots' files, which it rereads.
    ("schedule_firings", Unobserved),
    // Read for a run's cause and its answer's DM; the run's entry reaches
    // clients.
    ("discord_messages", Unobserved),
    ("discord_destinations", Unobserved),
    ("discord_outbox", Projected(&[("bot", Names::Outbox)])),
    ("reactions", Projected(&[("entry", Names::Entry)])),
    ("discord_reactions", Projected(&[("bot", Names::Outbox)])),
    ("dreams", Projected(&[("id", Names::Dream)])),
    (
        "run_requests",
        Projected(&[
            ("thread", Names::Summary),
            ("thread", Names::State),
            ("thread", Names::Work),
        ]),
    ),
    (
        "run_request_fields",
        Projected(&[("request", Names::Request)]),
    ),
    (
        "run_request_field_options",
        Projected(&[("request", Names::Request)]),
    ),
    (
        "run_request_answers",
        Projected(&[("request", Names::Request)]),
    ),
    (
        "run_request_answer_choices",
        Projected(&[("request", Names::Request)]),
    ),
    ("entries", Projected(&[("id", Names::Entry)])),
    // Blob collection reads which entries hold a blob.
    ("entry_blobs", Unobserved),
    // Search reads its full-text index.
    ("search_entries", Unobserved),
    ("drafts", Projected(&[("id", Names::Draft)])),
    ("draft_prompt_refs", Projected(&[("draft", Names::Draft)])),
    // Blobs are content, read by digest.
    ("blobs", Unobserved),
    // A delivery is read back only by a retry of its key.
    ("deliveries", Unobserved),
    (
        "delegated_runs",
        Projected(&[
            ("child", Names::Child),
            ("parent", Names::Summary),
            ("id", Names::Delegation),
        ]),
    ),
    // A task's attachments are read once, when its child launches.
];

/// `SQLx`'s record of applied migrations.
const MIGRATIONS_TABLE: &str = "_sqlx_migrations";

/// A key as the preupdate callback copied it, before the transaction
/// resolves it.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Touched {
    Key(Key),
    Request(Vec<u8>),
    Configuration(Vec<u8>),
    Delegator(Vec<u8>),
    Work(Work),
}

/// A key column, at the position SQLite reports for it.
#[derive(Clone, Copy)]
struct Column {
    cid: i32,
    names: Names,
}

/// The key columns of every table.
pub(super) struct Capture {
    tables: HashMap<String, Vec<Column>>,
}

impl Capture {
    /// Resolves [`TABLES`] against the migrated schema, failing on any table
    /// without a disposition, any disposition without a table, and any key
    /// column that is missing or of the wrong type.
    pub(super) async fn resolve(db: &mut SqliteConnection) -> Result<Self, String> {
        let present: Vec<(String, String)> = sqlx::query_as(
            "SELECT name, type FROM pragma_table_list WHERE schema = 'main' AND type <> 'view'",
        )
        .fetch_all(&mut *db)
        .await
        .map_err(|error| format!("listing tables: {error}"))?;
        let mut tables = HashMap::new();
        for (name, kind) in present {
            let internal =
                kind == "shadow" || name.starts_with("sqlite_") || name == MIGRATIONS_TABLE;
            if internal {
                tables.insert(name, Vec::new());
                continue;
            }
            let Some((_, disposition)) = TABLES.iter().find(|(table, _)| *table == name) else {
                return Err(format!("table {name} has no capture disposition"));
            };
            let columns = match disposition {
                Projected(columns) => Self::columns(db, &name, columns).await?,
                Unobserved => Vec::new(),
            };
            tables.insert(name, columns);
        }
        if let Some((missing, _)) = TABLES.iter().find(|(name, _)| !tables.contains_key(*name)) {
            return Err(format!("captured table {missing} is not in the schema"));
        }
        Ok(Self { tables })
    }

    /// The positions of `table`'s key columns, by name.
    async fn columns(
        db: &mut SqliteConnection,
        table: &str,
        named: &[(&str, Names)],
    ) -> Result<Vec<Column>, String> {
        let declared: Vec<(i32, String, String)> =
            sqlx::query_as("SELECT cid, name, type FROM pragma_table_xinfo(?1)")
                .bind(table)
                .fetch_all(&mut *db)
                .await
                .map_err(|error| format!("reading the columns of {table}: {error}"))?;
        let mut columns = Vec::with_capacity(named.len());
        for &(column, names) in named {
            let Some((cid, _, kind)) = declared.iter().find(|(_, name, _)| name == column) else {
                return Err(format!("{table}.{column} is not a column"));
            };
            if !kind.eq_ignore_ascii_case(names.column_type()) {
                return Err(format!(
                    "{table}.{column} is {kind}, but its key is read as {}",
                    names.column_type()
                ));
            }
            columns.push(Column { cid: *cid, names });
        }
        Ok(columns)
    }

    /// Copies the keys one row write names. A table outside the resolved
    /// schema is an error, never silently skipped.
    pub(super) fn touched(&self, row: &PreupdateHookResult<'_>) -> Result<Vec<Touched>, Error> {
        let columns = match self.tables.get(row.table) {
            Some(columns) if row.database == "main" => columns,
            Some(_) | None => {
                return Err(Error::corrupt(format!(
                    "a write to {}.{} has no capture disposition",
                    row.database, row.table
                )));
            }
        };
        let (old, new) = match row.operation {
            SqliteOperation::Insert => (false, true),
            SqliteOperation::Update => (true, true),
            SqliteOperation::Delete => (true, false),
            SqliteOperation::Unknown(code) => {
                return Err(Error::corrupt(format!(
                    "unknown SQLite write operation {code}"
                )));
            }
        };
        let mut touched = Vec::new();
        for &Column { cid, names } in columns {
            let old = if old { image(row, cid, true)? } else { None };
            let new = if new { image(row, cid, false)? } else { None };
            match names {
                Names::Checkout => {
                    if old != new {
                        touched.push(Touched::Key(Key::CheckoutPaths));
                    }
                    continue;
                }
                Names::Home => {
                    if old != new {
                        touched.push(Touched::Work(Work::Dreams));
                    }
                    continue;
                }
                Names::Project
                | Names::Summary
                | Names::State
                | Names::Entry
                | Names::Draft
                | Names::Child
                | Names::Request
                | Names::Configuration
                | Names::Delegator
                | Names::Work
                | Names::Delegation
                | Names::Reminder
                | Names::Dream
                | Names::Outbox => {}
            }
            for value in [old, new].into_iter().flatten() {
                touched.push(names.touched(value)?);
            }
        }
        Ok(touched)
    }
}

/// One image of a key column: its bytes, or nothing when it is null.
fn image(row: &PreupdateHookResult<'_>, cid: i32, old: bool) -> Result<Option<Vec<u8>>, Error> {
    let value = if old {
        row.get_old_column_value(cid)
    } else {
        row.get_new_column_value(cid)
    }
    .map_err(Error::corrupt)?;
    <Option<Vec<u8>> as Decode<Sqlite>>::decode(value).map_err(Error::corrupt)
}

impl Names {
    fn touched(self, value: Vec<u8>) -> Result<Touched, Error> {
        let text = |value| String::from_utf8(value).map_err(Error::corrupt);
        Ok(match self {
            Self::Project => Touched::Key(Key::Project(text(value)?)),
            Self::Summary => Touched::Key(Key::Summary(ThreadId::from_stored(&value)?)),
            Self::State => Touched::Key(Key::State(ThreadId::from_stored(&value)?)),
            Self::Entry => Touched::Key(Key::Entry(EntryId::from_stored(&value)?)),
            Self::Draft => Touched::Key(Key::Draft(DraftId::from_stored(&value)?)),
            Self::Child => Touched::Key(Key::Child(ThreadId::from_stored(&value)?)),
            Self::Request => Touched::Request(value),
            Self::Configuration => Touched::Configuration(value),
            Self::Delegator => Touched::Delegator(value),
            Self::Work => Touched::Work(Work::Thread(ThreadId::from_stored(&value)?)),
            Self::Delegation => Touched::Work(Work::Delegation(RunId::from_stored(&value)?)),
            Self::Reminder => Touched::Work(Work::Reminders),
            Self::Dream | Self::Home => Touched::Work(Work::Dreams),
            Self::Checkout => Touched::Key(Key::CheckoutPaths),
            Self::Outbox => Touched::Work(Work::Outbox),
        })
    }
}

impl Touched {
    /// Resolves what each row names into keys and work, inside the
    /// transaction that wrote them. A row whose owner is gone was deleted
    /// with it, and the owner's own delete names its keys.
    pub(super) async fn resolve(
        db: &mut SqliteConnection,
        touched: BTreeSet<Self>,
        keys: &mut BTreeSet<Key>,
        work: &mut BTreeSet<Work>,
    ) -> Result<(), Error> {
        for touched in touched {
            let thread = match touched {
                Self::Key(key) => {
                    keys.insert(key);
                    continue;
                }
                Self::Work(item) => {
                    work.insert(item);
                    continue;
                }
                Self::Request(request) => {
                    sqlx::query_scalar!("SELECT thread FROM run_requests WHERE id = ?1", request)
                        .fetch_optional(&mut *db)
                        .await?
                }
                Self::Configuration(configuration) => {
                    sqlx::query_scalar!(
                        "SELECT thread FROM thread_configurations WHERE id = ?1",
                        configuration
                    )
                    .fetch_optional(&mut *db)
                    .await?
                }
                Self::Delegator(parent) => {
                    let children = sqlx::query_scalar!(
                        "SELECT DISTINCT child FROM delegated_runs WHERE parent = ?1",
                        parent
                    )
                    .fetch_all(&mut *db)
                    .await?;
                    for child in children {
                        keys.insert(Key::Child(ThreadId::from_stored(&child)?));
                    }
                    continue;
                }
            };
            if let Some(thread) = thread {
                keys.insert(Key::State(ThreadId::from_stored(&thread)?));
            }
        }
        Ok(())
    }
}
