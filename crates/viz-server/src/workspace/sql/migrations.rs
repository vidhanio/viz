//! Upgrade the workspace database at startup.
//!
//! The historical upgrades share a write transaction and a pre-upgrade backup.
//! They check foreign keys before commit because several upgrades rebuild
//! tables with foreign key enforcement suspended. Toasty applies subsequent
//! migrations with foreign keys enabled and records them in its own ledger.

mod uuid_ids;

use std::{
    collections::{HashMap, HashSet},
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context as _, bail, ensure};
use rusqlite::{Connection, OpenFlags, TransactionBehavior, backup::Backup, params};
use rusqlite_migration::{HookError, M, Migrations};
use toasty::{
    Db,
    migration::{MigrationFile, MigrationSet},
};
use toasty_driver_sqlite::{Sqlite, Synchronous};

use super::{BUSY_TIMEOUT, READ_POOL_SIZE};
use crate::workspace::{blobs, drafts::StoredDraft};

const MIGRATIONS: &[&str] = &[
    include_str!("../../../migrations/0001_baseline.sql"),
    include_str!("../../../migrations/0002_dismissed_tasks.sql"),
    include_str!("../../../migrations/0003_lifecycle.sql"),
    include_str!("../../../migrations/0004_forks.sql"),
    include_str!("../../../migrations/0005_project_settings.sql"),
    include_str!("../../../migrations/0006_checkpoints.sql"),
    include_str!("../../../migrations/0007_checkpoint_releases.sql"),
    include_str!("../../../migrations/0008_rich_transcript.sql"),
    include_str!("../../../migrations/0009_requests.sql"),
    include_str!("../../../migrations/0010_harness_status.sql"),
    include_str!("../../../migrations/0011_prompts.sql"),
    include_str!("../../../migrations/0012_tool_index.sql"),
    include_str!("../../../migrations/0013_blobs.sql"),
    include_str!("../../../migrations/0014_performance_and_hydration.sql"),
    include_str!("../../../migrations/0015_prompts.sql"),
    include_str!("../../../migrations/0016_resource_releases.sql"),
    include_str!("../../../migrations/0017_uuid_ids.sql"),
    include_str!("../../../migrations/0018_drop_thread_order.sql"),
];
/// The final version ever stored in SQLite’s `user_version`. Drafts were
/// originally shipped at this version, before Toasty tracked migrations.
const DRAFT_SCHEMA_VERSION: usize = 19;

/// Toasty owns schema changes after the historical SQLite data conversions.
const ORM_MIGRATIONS: MigrationSet = MigrationSet::new(&[MigrationFile::new(
    DRAFT_SCHEMA_VERSION as u64,
    "0019_drafts",
    include_str!("../../../migrations/0019_drafts.sql"),
)]);

pub(super) async fn open_orm(path: &Path) -> anyhow::Result<Db> {
    let driver = Sqlite::open(path)
        .foreign_keys(true)
        .busy_timeout(BUSY_TIMEOUT)
        .synchronous(Synchronous::Normal);
    let db = Db::builder()
        .models(toasty::models!(StoredDraft))
        .max_pool_size(READ_POOL_SIZE)
        .build(driver)
        .await?;
    ORM_MIGRATIONS.apply(&db).await?;
    Ok(db)
}

pub(super) fn open(path: &Path) -> anyhow::Result<Connection> {
    let mut db = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
    db.busy_timeout(BUSY_TIMEOUT)?;
    db.pragma_update(None, "foreign_keys", false)?;
    migrate(&mut db, path)?;
    db.pragma_update(None, "foreign_keys", true)?;
    db.pragma_update(None, "journal_mode", "WAL")?;
    db.pragma_update(None, "synchronous", "NORMAL")?;
    Ok(db)
}

/// Opens a read-only WAL connection for concurrent queries outside the writer
/// thread.
pub(super) fn open_reader(path: &Path) -> anyhow::Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let db = Connection::open_with_flags(path, flags)
        .with_context(|| format!("opening read-only {}", path.display()))?;
    db.busy_timeout(BUSY_TIMEOUT)?;
    db.pragma_update(None, "query_only", true)?;
    Ok(db)
}

fn migrate(db: &mut Connection, path: &Path) -> anyhow::Result<()> {
    db.set_transaction_behavior(TransactionBehavior::Immediate);
    let current = schema_version(db)?;
    if current == DRAFT_SCHEMA_VERSION {
        return Ok(());
    }
    ensure!(
        current <= MIGRATIONS.len(),
        "workspace schema version {current} exceeds supported version {}",
        MIGRATIONS.len()
    );
    let migrations = MIGRATIONS.iter().enumerate().map(|(index, &sql)| {
        let version = index + 1;
        let first = index == current;
        if first || matches!(version, 13 | 15 | 17) {
            let path = path.to_owned();
            M::up_with_hook("", move |tx| {
                (|| -> anyhow::Result<()> {
                    let populated = if first {
                        ensure!(schema_version(tx)? == current, "workspace schema changed during startup");
                        let populated = tx.query_row(
                            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name NOT LIKE 'sqlite_%')",
                            [],
                            |row| row.get(0),
                        )?;
                        if populated {
                            backup(&path, current)?;
                        }
                        populated
                    } else {
                        false
                    };
                    match version {
                        15 => migrate_prompts(tx)?,
                        17 => uuid_ids::migrate_uuid_ids(tx)?,
                        _ => {}
                    }
                    tx.execute_batch(sql)?;
                    if version == 1 && populated {
                        ensure_baseline(tx)?;
                    }
                    if version == 13 {
                        migrate_blobs(tx, &path)?;
                    }
                    if version == MIGRATIONS.len() {
                        let mut check = tx.prepare("PRAGMA foreign_key_check")?;
                        if let Some(row) = check.query([])?.next()? {
                            let table: String = row.get(0)?;
                            bail!("migrating the workspace left dangling references in {table}");
                        }
                    }
                    Ok(())
                })()
                .map_err(|error| HookError::Hook(format!("workspace migration {version:04}: {error:#}")))
            })
        } else {
            M::up(sql)
        }
    });
    Migrations::new(migrations.collect()).to_latest(db)?;
    db.set_transaction_behavior(TransactionBehavior::Deferred);
    Ok(())
}

fn schema_version(db: &Connection) -> anyhow::Result<usize> {
    let version = db.pragma_query_value(None, "user_version", |row| row.get::<_, i32>(0))?;
    usize::try_from(version).context("invalid workspace schema version")
}

/// Databases from before migrations carry no version, and the baseline leaves
/// their tables alone. Refuse one whose tables lack columns instead of failing
/// on it later.
fn ensure_baseline(db: &Connection) -> anyhow::Result<()> {
    const COLUMNS: &str = "SELECT t.name, c.name FROM sqlite_schema t, pragma_table_info(t.name) c
        WHERE t.type = 'table'";
    let columns = |db: &Connection| {
        db.prepare(COLUMNS)?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<HashSet<(String, String)>>>()
    };
    let expected = Connection::open_in_memory()?;
    expected.execute_batch(MIGRATIONS[0])?;
    let found = columns(db)?;
    if let Some((table, column)) = columns(&expected)?.difference(&found).next() {
        bail!("the workspace predates migrations and its {table} table has no {column} column");
    }
    Ok(())
}

/// Copy the database as it was at `version`. Reading through SQLite includes
/// pages still in the write-ahead log.
fn backup(path: &Path, version: usize) -> anyhow::Result<()> {
    let source = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let backup = path.with_extension(format!("v{version:04}.sqlite3"));
    let mut destination = Connection::open(&backup)?;
    Backup::new(&source, &mut destination)?
        .run_to_completion(128, Duration::from_millis(10), None)
        .with_context(|| format!("backing up workspace to {}", backup.display()))?;
    Ok(())
}

/// Moves inline SQLite attachment BLOBs into the content-addressed on-disk
/// blob store (`blobs/sha256/<ab>/<hex>`) and replaces `attachments` with
/// `blobs` + `thread_attachments`.
fn migrate_blobs(tx: &Connection, db_path: &Path) -> anyhow::Result<()> {
    let has_legacy: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'attachments')",
        [],
        |row| row.get(0),
    )?;
    if !has_legacy {
        return Ok(());
    }
    let workspace_dir = db_path
        .parent()
        .context("workspace database path has no parent directory")?;
    let blobs_dir = workspace_dir.join("blobs");
    let now = i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(i64::MAX);
    let mut select = tx.prepare("SELECT thread, id, name, mime, data FROM attachments")?;
    let mut insert_blob = tx.prepare(
        "INSERT INTO blobs (id, size, mime, created_at) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT DO NOTHING",
    )?;
    let mut insert_ref = tx.prepare(
        "INSERT INTO thread_attachments (thread, id, blob, name, mime)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT DO NOTHING",
    )?;
    let mut rows = select.query([])?;
    while let Some(row) = rows.next()? {
        let thread: i64 = row.get(0)?;
        let id: String = row.get(1)?;
        let name: String = row.get(2)?;
        let mime: String = row.get(3)?;
        let data: Vec<u8> = row.get(4)?;
        let size = i64::try_from(data.len()).context("attachment exceeds SQLite integer range")?;
        let blob_id = blobs::write_blob_sync(&blobs_dir, &data)?;
        insert_blob.execute(params![blob_id, size, mime, now])?;
        insert_ref.execute(params![thread, id, blob_id, name, mime])?;
    }
    drop(rows);
    drop(select);
    drop(insert_blob);
    drop(insert_ref);
    tx.execute_batch("DROP TABLE attachments;")?;
    Ok(())
}

/// Converts legacy prompt rows in the same transaction as the schema update.
fn migrate_prompts(tx: &Connection) -> anyhow::Result<()> {
    #[derive(serde::Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    enum LegacyContext {
        File {
            path: String,
        },
        Link {
            uri: String,
            name: String,
            title: Option<String>,
        },
    }
    fn convert(
        text: &str,
        attachments: Vec<viz_protocol::PromptAttachment>,
        context: Vec<LegacyContext>,
    ) -> viz_protocol::Prompt {
        let mut prompt = migrate_attachment_links(text, attachments);
        for target in context {
            let (label, target) = match target {
                LegacyContext::File { path } => (
                    format!("@{path}"),
                    viz_protocol::PromptRef::File {
                        path,
                        directory: false,
                    },
                ),
                LegacyContext::Link { uri, name, title } => (
                    name.clone(),
                    viz_protocol::PromptRef::Link { uri, name, title },
                ),
            };
            prompt.append_reference(&label, target);
        }
        prompt
    }
    #[derive(serde::Deserialize)]
    struct LegacyPrompt {
        text: String,
        #[serde(default)]
        attachments: Vec<viz_protocol::PromptAttachment>,
        #[serde(default)]
        context: Vec<LegacyContext>,
        origin: Option<viz_protocol::Origin>,
    }

    let mut select = tx.prepare("SELECT id, data FROM entries WHERE data ->> 'kind' = 'prompt'")?;
    let mut entries = select.query([])?;
    while let Some(entry) = entries.next()? {
        let id = entry.get::<_, i64>(0)?;
        let data: serde_json::Value = serde_json::from_str(&entry.get::<_, String>(1)?)?;
        let old: LegacyPrompt = serde_json::from_value(data["data"].clone())?;
        let prompt = convert(&old.text, old.attachments, old.context);
        let data = serde_json::to_string(&viz_protocol::EntryData::Prompt {
            prompt,
            origin: old.origin,
        })?;
        tx.execute(
            "UPDATE entries SET data = ?2 WHERE id = ?1",
            params![id, data],
        )?;
    }
    let mut select = tx.prepare("SELECT id, text, attachments, context FROM runs")?;
    let mut runs = select.query([])?;
    while let Some(run) = runs.next()? {
        let id = run.get::<_, i64>(0)?;
        let text = run.get::<_, String>(1)?;
        let attachments = run.get::<_, Option<String>>(2)?;
        let context = run.get::<_, Option<String>>(3)?;
        let prompt = convert(
            &text,
            serde_json::from_str::<Vec<_>>(attachments.as_deref().unwrap_or("[]"))?,
            serde_json::from_str::<Vec<_>>(context.as_deref().unwrap_or("[]"))?,
        );
        tx.execute(
            "UPDATE runs SET text = ?2 WHERE id = ?1",
            params![id, serde_json::to_string(&prompt)?],
        )?;
    }
    Ok(())
}

/// Resolves old generated attachment labels using CommonMark's reference-link
/// rules. An attachment without an inline occurrence still receives a link.
fn migrate_attachment_links(
    text: &str,
    attachments: Vec<viz_protocol::PromptAttachment>,
) -> viz_protocol::Prompt {
    use pulldown_cmark::{BrokenLink, Event, LinkType, Options, Parser, Tag};
    use viz_protocol::{Prompt, PromptRef};

    if attachments.is_empty() {
        return Prompt::new(text);
    }
    let mut labels = HashMap::with_capacity(attachments.len());
    let mut names = Vec::with_capacity(attachments.len());
    let mut prompt = Prompt::default();
    let mut images = 0;
    let mut files = 0;
    for (index, attachment) in attachments.into_iter().enumerate() {
        let key = if attachment.mime.starts_with("image/") {
            images += 1;
            format!("img-{images}")
        } else {
            files += 1;
            format!("file-{files}")
        };
        labels.insert(key, index);
        names.push(attachment.name.clone());
        prompt.refs.push(PromptRef::Attachment {
            id: attachment.id,
            name: attachment.name,
            mime: attachment.mime,
        });
    }
    let mut broken = |link: BrokenLink<'_>| {
        let index = labels.get(&link.reference.to_ascii_lowercase())?;
        Some((index.to_string().into(), "".into()))
    };
    let parser = Parser::new_with_broken_link_callback(text, Options::empty(), Some(&mut broken));
    let mut found = HashSet::new();
    let mut end = 0;
    for (event, range) in parser.into_offset_iter() {
        if let Event::Start(
            Tag::Link {
                link_type: LinkType::ReferenceUnknown,
                dest_url,
                ..
            }
            | Tag::Image {
                link_type: LinkType::ReferenceUnknown,
                dest_url,
                ..
            },
        ) = event
            && range.start >= end
            && let Ok(index) = dest_url.parse::<usize>()
        {
            prompt.text.push_str(&text[end..range.start]);
            prompt
                .text
                .push_str(&Prompt::reference_link(&names[index], index));
            found.insert(index);
            end = range.end;
        }
    }
    prompt.text.push_str(&text[end..]);
    let mut unreferenced = String::new();
    for (index, name) in names.iter().enumerate() {
        if !found.contains(&index) {
            unreferenced.push_str(&Prompt::reference_link(name, index));
            unreferenced.push_str("\n\n");
        }
    }
    prompt.text.insert_str(0, &unreferenced);
    prompt
}
