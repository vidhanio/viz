//! The data half of migration 0017, which replaces integer and free-form ids
//! with UUIDs stored as 16-byte blobs.
//!
//! Before the schema rebuild runs, this hook decides every id's UUID and
//! leaves the decisions in temporary tables the migration's SQL joins against:
//!
//! - Rows this environment owns get fresh v7 UUIDs minted in ascending order of
//!   their old ids, so history sorts as it did.
//! - Ids of rows on another environment, or of rows already deleted, get a UUID
//!   hashed from their kind, environment, and old value: they no longer
//!   resolve, but stay consistent everywhere they appear.
//! - Task ids, already UUID text for tasks viz allocated, keep their UUID so
//!   both ends of a delegation agree. Anything else is hashed.
//!
//! References are scoped by environment, and an environment that names
//! itself (learned from a local delegation, which records this environment as
//! both the task's environment and its receipt's origin) counts as local.
//!
//! JSON payloads that embed ids are rewritten in place first, so the rebuild
//! copies them unchanged.

use std::{collections::HashMap, fmt::Display};

use anyhow::Context as _;
use rusqlite::{Connection, OptionalExtension as _, params};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use uuid::Uuid;
use viz_protocol::{EntryId, HarnessRequestId, ProjectId, RunId, TaskId, ThreadId};

/// A kind of integer id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Kind {
    Thread,
    Run,
    Entry,
    Request,
}

impl Kind {
    const fn name(self) -> &'static str {
        match self {
            Self::Thread => "thread",
            Self::Run => "run",
            Self::Entry => "entry",
            Self::Request => "request",
        }
    }

    fn mint(self) -> Uuid {
        match self {
            Self::Thread => ThreadId::new().as_uuid(),
            Self::Run => RunId::new().as_uuid(),
            Self::Entry => EntryId::new().as_uuid(),
            Self::Request => HarnessRequestId::new().as_uuid(),
        }
    }
}

/// Tables whose own integer ids are minted, in the order of those ids.
const OWNED: &[(Kind, &str)] = &[
    (Kind::Thread, "SELECT id FROM threads ORDER BY id"),
    (Kind::Run, "SELECT id FROM runs ORDER BY id"),
    (Kind::Entry, "SELECT id FROM entries ORDER BY id"),
    (Kind::Request, "SELECT id FROM run_requests ORDER BY id"),
];

/// Every id column, as `(environment, old id)` rows. A `NULL` environment is
/// this one.
const REFERENCES: &[(Kind, &str)] = &[
    (
        Kind::Thread,
        "SELECT parent_environment, parent FROM threads",
    ),
    (Kind::Thread, "SELECT NULL, forked_from FROM threads"),
    (Kind::Entry, "SELECT NULL, forked_at FROM threads"),
    (Kind::Thread, "SELECT NULL, thread FROM entries"),
    (Kind::Thread, "SELECT NULL, thread FROM runs"),
    (Kind::Entry, "SELECT NULL, prompt_entry FROM runs"),
    (Kind::Entry, "SELECT NULL, end_entry FROM runs"),
    (Kind::Thread, "SELECT NULL, thread FROM run_requests"),
    (Kind::Run, "SELECT NULL, run FROM run_requests"),
    (Kind::Run, "SELECT NULL, run FROM run_checkpoints"),
    (Kind::Thread, "SELECT NULL, thread FROM thread_attachments"),
    (Kind::Thread, "SELECT NULL, thread FROM thread_pulls"),
    (Kind::Thread, "SELECT NULL, thread FROM launch_requests"),
    (Kind::Run, "SELECT NULL, run FROM launch_requests"),
    (Kind::Thread, "SELECT NULL, thread FROM fork_requests"),
    (Kind::Thread, "SELECT NULL, thread FROM task_receipts"),
    (Kind::Run, "SELECT NULL, run FROM task_receipts"),
    (Kind::Thread, "SELECT NULL, thread FROM task_follow_ups"),
    (Kind::Run, "SELECT NULL, run FROM task_follow_ups"),
    (Kind::Thread, "SELECT NULL, thread FROM task_wakes"),
    (Kind::Run, "SELECT NULL, run FROM task_wakes"),
    (
        Kind::Run,
        "SELECT (SELECT a.environment FROM agent_tasks AS a WHERE a.id = w.task), w.sequence
         FROM task_wakes AS w WHERE w.sequence != 0",
    ),
    (Kind::Thread, "SELECT NULL, parent FROM agent_tasks"),
    (Kind::Run, "SELECT NULL, parent_run FROM agent_tasks"),
    (Kind::Run, "SELECT NULL, wake_run FROM agent_tasks"),
    (Kind::Thread, "SELECT environment, thread FROM agent_tasks"),
    (Kind::Run, "SELECT environment, run FROM agent_tasks"),
    (Kind::Thread, "SELECT NULL, thread FROM stopped_task_runs"),
    (Kind::Run, "SELECT NULL, run FROM stopped_task_runs"),
];

/// Every task id column, oldest task first.
const TASKS: &[&str] = &[
    "SELECT id FROM agent_tasks ORDER BY rowid",
    "SELECT task FROM task_receipts",
    "SELECT task FROM task_retractions",
    "SELECT task FROM task_follow_ups",
    "SELECT task FROM task_wakes",
];

/// The UUID decided for every old id.
#[derive(Debug, Default)]
struct Ids {
    /// This environment's own name, when a local delegation reveals it.
    local: Option<String>,
    numeric: HashMap<(Kind, String, i64), Uuid>,
    tasks: HashMap<String, Uuid>,
}

impl Ids {
    /// The scope of an id that lives on `environment`: empty for this one.
    fn scope(&self, environment: Option<&str>) -> String {
        match environment {
            Some(environment) if self.local.as_deref() != Some(environment) => {
                environment.to_owned()
            }
            _ => String::new(),
        }
    }

    fn id(&mut self, kind: Kind, scope: &str, old: i64) -> Uuid {
        *self
            .numeric
            .entry((kind, scope.to_owned(), old))
            .or_insert_with(|| hashed(kind.name(), scope, &old.to_string()))
    }

    fn local(&mut self, kind: Kind, old: i64) -> Uuid {
        self.id(kind, "", old)
    }

    fn task(&mut self, old: &str) -> Uuid {
        *self.tasks.entry(old.to_owned()).or_insert_with(|| {
            Uuid::try_parse(old.strip_prefix(TaskId::prefix()).unwrap_or(old))
                .unwrap_or_else(|_| hashed("task", "", old))
        })
    }
}

/// A stable UUID for an id that has no row here to mint one for.
fn hashed(kind: &str, scope: &str, old: &str) -> Uuid {
    let mut digest = Sha256::new();
    digest.update(b"viz legacy id\0");
    for part in [kind, scope, old] {
        digest.update(part);
        digest.update([0]);
    }
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest.finalize()[..16]);
    uuid::Builder::from_custom_bytes(bytes).into_uuid()
}

fn text(id: impl Display) -> Value {
    Value::String(id.to_string())
}

/// Decides every id's UUID, rewrites JSON payloads that embed ids, and leaves
/// the decisions in temporary tables for `0017_uuid_ids.sql`.
pub(super) fn migrate_uuid_ids(tx: &Connection) -> anyhow::Result<()> {
    let mut ids = Ids {
        local: tx
            .query_row(
                "SELECT r.environment FROM task_receipts AS r
                 JOIN agent_tasks AS a ON a.id = r.task AND a.environment = r.environment
                 LIMIT 1",
                [],
                |row| row.get(0),
            )
            .optional()?,
        ..Ids::default()
    };
    for &(kind, query) in OWNED {
        let mut select = tx.prepare(query)?;
        let mut rows = select.query([])?;
        while let Some(row) = rows.next()? {
            ids.numeric
                .insert((kind, String::new(), row.get(0)?), kind.mint());
        }
    }
    for &(kind, query) in REFERENCES {
        let mut select = tx.prepare(query)?;
        let mut rows = select.query([])?;
        while let Some(row) = rows.next()? {
            let environment: Option<String> = row.get(0)?;
            if let Some(old) = row.get::<_, Option<i64>>(1)? {
                let scope = ids.scope(environment.as_deref());
                ids.id(kind, &scope, old);
            }
        }
    }
    for query in TASKS {
        let mut select = tx.prepare(query)?;
        let mut rows = select.query([])?;
        while let Some(row) = rows.next()? {
            ids.task(&row.get::<_, String>(0)?);
        }
    }
    rewrite_entries(tx, &mut ids)?;
    rewrite_column(tx, &mut ids, "runs", "prompt", |ids, _, prompt| {
        rewrite_prompt(ids, prompt);
    })?;
    rewrite_column(tx, &mut ids, "fork_requests", "prompt", |ids, _, prompt| {
        rewrite_prompt(ids, prompt);
    })?;
    rewrite_column(tx, &mut ids, "run_requests", "state", |ids, _, state| {
        if let Some(by) = state.get_mut("by")
            && by.get("type").and_then(Value::as_str) == Some("agent")
        {
            rewrite_id(by, "thread", |old| {
                text(ThreadId::from_uuid(ids.local(Kind::Thread, old)))
            });
        }
    })?;
    rewrite_column(
        tx,
        &mut ids,
        "agent_tasks",
        "payload",
        |ids, environment, payload| {
            rewrite_task(ids, payload, "task");
            rewrite_id(payload, "parent", |old| {
                text(ThreadId::from_uuid(ids.local(Kind::Thread, old)))
            });
            let scope = ids.scope(environment);
            rewrite_id(payload, "thread", |old| {
                text(ThreadId::from_uuid(ids.id(Kind::Thread, &scope, old)))
            });
        },
    )?;
    store(tx, &ids)
}

/// Rewrites the ids inside transcript entries that embed them.
fn rewrite_entries(tx: &Connection, ids: &mut Ids) -> anyhow::Result<()> {
    let mut select = tx.prepare(
        "SELECT id, data FROM entries WHERE json_extract(data, '$.kind') IN ('prompt', 'tool_update', 'task_result')
         OR (json_extract(data, '$.kind') = 'transcript' AND json_extract(data, '$.data.body.type') = 'tool')",
    )?;
    let mut update = tx.prepare("UPDATE entries SET data = ?2 WHERE id = ?1")?;
    let mut rows = select.query([])?;
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let mut data: Value = serde_json::from_str(&row.get::<_, String>(1)?)
            .with_context(|| format!("decoding entry {id}"))?;
        let kind = data.get("kind").and_then(Value::as_str).map(str::to_owned);
        let Some(body) = data.get_mut("data") else {
            continue;
        };
        match kind.as_deref() {
            Some("prompt") => {
                if let Some(prompt) = body.get_mut("prompt") {
                    rewrite_prompt(ids, prompt);
                }
            }
            Some("tool_update") => {
                rewrite_id(body, "entry", |old| {
                    text(EntryId::from_uuid(ids.local(Kind::Entry, old)))
                });
                if let Some(record) = body.get_mut("record") {
                    rewrite_tool(ids, record);
                }
            }
            Some("task_result") => rewrite_task(ids, body, "task"),
            Some("transcript") => {
                if let Some(tool) = body.pointer_mut("/body/data") {
                    rewrite_tool(ids, tool);
                }
            }
            _ => {}
        }
        update.execute(params![id, serde_json::to_string(&data)?])?;
    }
    Ok(())
}

/// Rewrites a JSON column of `table`, keyed by its `rowid`. The callback also
/// receives the row's `environment` column for `agent_tasks`.
fn rewrite_column(
    tx: &Connection,
    ids: &mut Ids,
    table: &str,
    column: &str,
    mut rewrite: impl FnMut(&mut Ids, Option<&str>, &mut Value),
) -> anyhow::Result<()> {
    let environment = if table == "agent_tasks" {
        "environment"
    } else {
        "NULL"
    };
    let mut select = tx.prepare(&format!(
        "SELECT rowid, {column}, {environment} FROM {table} WHERE {column} IS NOT NULL"
    ))?;
    let mut update = tx.prepare(&format!(
        "UPDATE {table} SET {column} = ?2 WHERE rowid = ?1"
    ))?;
    let mut rows = select.query([])?;
    while let Some(row) = rows.next()? {
        let rowid: i64 = row.get(0)?;
        let mut value: Value = serde_json::from_str(&row.get::<_, String>(1)?)
            .with_context(|| format!("decoding {table}.{column} of row {rowid}"))?;
        let environment: Option<String> = row.get(2)?;
        rewrite(ids, environment.as_deref(), &mut value);
        update.execute(params![rowid, serde_json::to_string(&value)?])?;
    }
    Ok(())
}

/// Replaces an integer at `field` of `value`.
fn rewrite_id(value: &mut Value, field: &str, map: impl FnOnce(i64) -> Value) {
    if let Some(slot) = value.get_mut(field)
        && let Some(old) = slot.as_i64()
    {
        *slot = map(old);
    }
}

/// Replaces a task id string at `field` of `value`.
fn rewrite_task(ids: &mut Ids, value: &mut Value, field: &str) {
    if let Some(slot) = value.get_mut(field)
        && let Some(old) = slot.as_str()
    {
        *slot = text(TaskId::from_uuid(ids.task(old)));
    }
}

/// Rewrites a prompt's thread references.
fn rewrite_prompt(ids: &mut Ids, prompt: &mut Value) {
    let Some(refs) = prompt.get_mut("refs").and_then(Value::as_array_mut) else {
        return;
    };
    for target in refs {
        if target.get("type").and_then(Value::as_str) == Some("thread") {
            rewrite_id(target, "thread", |old| {
                text(ThreadId::from_uuid(ids.local(Kind::Thread, old)))
            });
        }
    }
}

/// Rewrites a tool call's delegated task and linked thread.
fn rewrite_tool(ids: &mut Ids, tool: &mut Value) {
    rewrite_task(ids, tool, "taskId");
    if let Some(viz) = tool.get_mut("viz") {
        let environment = viz
            .get("environment")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let scope = ids.scope(environment.as_deref());
        rewrite_id(viz, "child", |old| {
            text(ThreadId::from_uuid(ids.id(Kind::Thread, &scope, old)))
        });
    }
}

/// Writes the decisions where `0017_uuid_ids.sql` reads them.
fn store(tx: &Connection, ids: &Ids) -> anyhow::Result<()> {
    tx.execute_batch(
        "CREATE TEMP TABLE legacy_local (name TEXT NOT NULL);
         CREATE TEMP TABLE legacy_ids (
             kind TEXT NOT NULL,
             scope TEXT NOT NULL,
             old INTEGER NOT NULL,
             new BLOB NOT NULL,
             PRIMARY KEY (kind, scope, old)
         ) WITHOUT ROWID;
         CREATE TEMP TABLE legacy_tasks (old TEXT PRIMARY KEY, new BLOB NOT NULL) WITHOUT ROWID;
         CREATE TEMP TABLE legacy_projects (path TEXT PRIMARY KEY, new BLOB NOT NULL) WITHOUT ROWID;",
    )?;
    if let Some(local) = &ids.local {
        tx.execute("INSERT INTO legacy_local (name) VALUES (?1)", [local])?;
    }
    let mut insert =
        tx.prepare("INSERT INTO legacy_ids (kind, scope, old, new) VALUES (?1, ?2, ?3, ?4)")?;
    for ((kind, scope, old), new) in &ids.numeric {
        insert.execute(params![kind.name(), scope, old, new.as_bytes().as_slice()])?;
    }
    let mut insert = tx.prepare("INSERT INTO legacy_tasks (old, new) VALUES (?1, ?2)")?;
    for (old, new) in &ids.tasks {
        insert.execute(params![old, new.as_bytes().as_slice()])?;
    }
    let mut select = tx.prepare("SELECT path FROM projects ORDER BY created_at, path")?;
    let mut insert = tx.prepare("INSERT INTO legacy_projects (path, new) VALUES (?1, ?2)")?;
    let mut rows = select.query([])?;
    while let Some(row) = rows.next()? {
        let path: String = row.get(0)?;
        insert.execute(params![
            path,
            ProjectId::new().as_uuid().as_bytes().as_slice()
        ])?;
    }
    Ok(())
}
