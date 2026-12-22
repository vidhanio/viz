#![expect(
    clippy::disallowed_methods,
    clippy::panic,
    clippy::too_many_lines,
    reason = "the migration test prepares and inspects a legacy SQLite database directly and asserts wire variants in order"
)]

//! Lossless `0001` -> `0002` SQLite upgrade coverage for live `origin/main`
//! databases.

mod common;

use std::{collections::BTreeMap, fs, path::Path, time::Duration};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use common::{Daemon, call, completed_answer_from, echo_harness, rpc_err, send_turn, wait_turn};
use sha2::{Digest as _, Sha256, Sha384};
use sqlx::{
    Row as _, SqlitePool,
    migrate::Migrator,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous},
};
use tempfile::tempdir;
use viz_protocol::{
    EntryCursor, EntryData, EntryId, OptionValue, Prompt, ThreadId, TimerId, TurnId, TurnStatus,
    methods,
};

const TAGGED_OPTIONS: &str = r#"{"thought_level":{"select":"high"},"mode":{"select":"plan"},"model":{"select":"deep"},"speed":{"select":"fast"},"verbose":{"boolean":true}}"#;
const PLAIN_OPTIONS: &str = r#"{"effort":"low","mode":"plan","model":"deep","speed":{"select":"fast"},"verbose":{"boolean":true}}"#;
const THINKING_OPTIONS: &str = r#"{"thinking":{"select":"medium"},"reasoning_effort":{"select":"low"},"fast":{"boolean":true},"mode":"full-access"}"#;
const CASCADE_OPTIONS: &str = r#"{"reasoning_effort":{"select":"high"},"mode":{"select":"plan"},"model":{"select":"deep"},"speed":{"select":"fast"}}"#;
const ORIGIN_MAIN_0001_SHA384: &str = "0ed5c90e2311bd1278c4eed8ba3f213e5ded77d6696ea12e85e5275a8e3757972491b6cd85eab4ea623246a41eb1b328";

struct LegacyFixture {
    thread_tagged: ThreadId,
    thread_plain: ThreadId,
    thread_thinking: ThreadId,
    thread_cascade: ThreadId,
    turn_completed: TurnId,
    turn_failed: TurnId,
    turn_queued: TurnId,
    turn_running: TurnId,
    turn_queued_ended: TurnId,
    turn_cascade: TurnId,
    entry_first: EntryId,
    entry_second: EntryId,
    entry_running: EntryId,
    entry_plain: EntryId,
    entry_cascade: EntryId,
    timer_one: TimerId,
    timer_two: TimerId,
    digest: String,
    cascade_digest: String,
    work: String,
}

struct PromotionCase {
    id: ThreadId,
    old_model: Option<&'static str>,
    options: &'static str,
    expected_model: Option<&'static str>,
    expected_thinking: Option<&'static str>,
    expected_options: &'static str,
}

struct MigratedThread {
    title: String,
    model: Option<String>,
    thinking: Option<String>,
    options_json: String,
    session_id: Option<String>,
    parent_env: Option<String>,
    parent_id: Option<String>,
    archived: i64,
    unread: i64,
    created_at: i64,
    updated_at: i64,
}

struct MigratedTurn {
    seq: i64,
    id: String,
    thread_id: String,
    status: String,
    prompt_json: String,
    origin: String,
    reply_to: Option<String>,
    error: Option<String>,
    usage_json: Option<String>,
    created_at: i64,
    ended_at: Option<i64>,
}

struct MigratedEntry {
    id: String,
    thread_id: String,
    turn_id: Option<String>,
    data_json: String,
    created_at: i64,
}

struct MigratedTimer {
    id: String,
    bot: String,
    due_at: i64,
    recurrence: Option<String>,
    prompt: String,
    reply_to: Option<String>,
}

struct MigratedChild {
    parent_id: String,
    env: String,
    child_id: String,
    dedup_key: Option<String>,
    title: String,
    created_at: i64,
}

fn prompt_json(text: &str) -> String {
    serde_json::to_string(&Prompt {
        text: text.to_owned(),
        attachments: Vec::new(),
    })
    .expect("serialize prompt")
}

fn entry_text_json(text: &str) -> String {
    serde_json::to_string(&EntryData::Text {
        text: text.to_owned(),
    })
    .expect("serialize entry")
}

fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

async fn connect_with_foreign_keys(path: &Path, foreign_keys: bool) -> SqlitePool {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .foreign_keys(foreign_keys)
        .busy_timeout(Duration::from_secs(5));
    SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .expect("connect to test SQLite database")
}

async fn connect(path: &Path) -> SqlitePool {
    connect_with_foreign_keys(path, true).await
}

async fn apply_legacy_0001_schema(pool: &SqlitePool) {
    let migration_dir = tempdir().expect("create legacy migration directory");
    fs::write(
        migration_dir.path().join("0001_schema.sql"),
        include_str!("../migrations/0001_schema.sql"),
    )
    .expect("copy legacy 0001 schema");
    let migrator = Migrator::new(migration_dir.path())
        .await
        .expect("resolve legacy 0001 migration");
    migrator.run(pool).await.expect("apply legacy 0001 schema");
    drop(migration_dir);
}

async fn prepare_legacy_database(path: &Path, work_dir: &Path) -> LegacyFixture {
    let pool = connect(path).await;
    apply_legacy_0001_schema(&pool).await;
    let fixture = seed_legacy_rows(&pool, work_dir).await;
    pool.close().await;
    fixture
}

async fn seed_legacy_rows(pool: &SqlitePool, work_dir: &Path) -> LegacyFixture {
    let fixture = LegacyFixture {
        thread_tagged: ThreadId::new(),
        thread_plain: ThreadId::new(),
        thread_thinking: ThreadId::new(),
        thread_cascade: ThreadId::new(),
        turn_completed: TurnId::new(),
        turn_failed: TurnId::new(),
        turn_queued: TurnId::new(),
        turn_running: TurnId::new(),
        turn_queued_ended: TurnId::new(),
        turn_cascade: TurnId::new(),
        entry_first: EntryId::new(),
        entry_second: EntryId::new(),
        entry_running: EntryId::new(),
        entry_plain: EntryId::new(),
        entry_cascade: EntryId::new(),
        timer_one: TimerId::new(),
        timer_two: TimerId::new(),
        digest: digest(b"legacy attachment"),
        cascade_digest: digest(b"cascade attachment"),
        work: work_dir.to_string_lossy().into_owned(),
    };
    let work = fixture.work.as_str();

    sqlx::query(
        "INSERT INTO threads
         (id, title, repo, cwd, worktree, harness, model, options_json, permissions,
          session_id, parent_env, parent_id, bot, archived, unread, created_at, updated_at)
         VALUES (?, ?, ?, ?, NULL, 'echo', ?, ?, ?, ?, ?, ?, NULL, ?, ?, ?, ?)",
    )
    .bind(fixture.thread_tagged.as_str())
    .bind("Tagged legacy thread")
    .bind(work)
    .bind(work)
    .bind("deep")
    .bind(TAGGED_OPTIONS)
    .bind("allow")
    .bind(None::<&str>)
    .bind(None::<&str>)
    .bind(None::<&str>)
    .bind(0_i64)
    .bind(0_i64)
    .bind(1_000_i64)
    .bind(4_000_i64)
    .execute(pool)
    .await
    .expect("insert tagged legacy thread");

    sqlx::query(
        "INSERT INTO threads
         (id, title, repo, cwd, worktree, harness, model, options_json, permissions,
          session_id, parent_env, parent_id, bot, archived, unread, created_at, updated_at)
         VALUES (?, ?, ?, ?, NULL, 'echo', ?, ?, ?, ?, ?, ?, NULL, ?, ?, ?, ?)",
    )
    .bind(fixture.thread_plain.as_str())
    .bind("Plain legacy thread")
    .bind(work)
    .bind(work)
    .bind("deep")
    .bind(PLAIN_OPTIONS)
    .bind("ask")
    .bind(None::<&str>)
    .bind(None::<&str>)
    .bind(None::<&str>)
    .bind(0_i64)
    .bind(0_i64)
    .bind(2_000_i64)
    .bind(3_000_i64)
    .execute(pool)
    .await
    .expect("insert plain legacy thread");

    sqlx::query(
        "INSERT INTO threads
         (id, title, repo, cwd, worktree, harness, model, options_json, permissions,
          session_id, parent_env, parent_id, bot, archived, unread, created_at, updated_at)
         VALUES (?, ?, ?, ?, NULL, 'echo', ?, ?, ?, ?, ?, ?, NULL, ?, ?, ?, ?)",
    )
    .bind(fixture.thread_thinking.as_str())
    .bind("Thinking custom thread")
    .bind(work)
    .bind(work)
    .bind("echo")
    .bind(THINKING_OPTIONS)
    .bind("ask")
    .bind(Some("legacy-session-123"))
    .bind(Some("peer"))
    .bind(Some(fixture.thread_tagged.as_str()))
    .bind(1_i64)
    .bind(1_i64)
    .bind(3_000_i64)
    .bind(2_000_i64)
    .execute(pool)
    .await
    .expect("insert thinking legacy thread");

    sqlx::query(
        "INSERT INTO threads
         (id, title, repo, cwd, worktree, harness, model, options_json, permissions,
          session_id, parent_env, parent_id, bot, archived, unread, created_at, updated_at)
         VALUES (?, ?, ?, ?, NULL, 'echo', ?, ?, ?, ?, ?, ?, NULL, ?, ?, ?, ?)",
    )
    .bind(fixture.thread_cascade.as_str())
    .bind("Cascade legacy thread")
    .bind(work)
    .bind(work)
    .bind("echo")
    .bind(CASCADE_OPTIONS)
    .bind("allow")
    .bind(None::<&str>)
    .bind(None::<&str>)
    .bind(None::<&str>)
    .bind(0_i64)
    .bind(0_i64)
    .bind(4_000_i64)
    .bind(1_000_i64)
    .execute(pool)
    .await
    .expect("insert cascade legacy thread");

    let turns = [
        (
            1_i64,
            &fixture.turn_completed,
            &fixture.thread_tagged,
            "completed",
            prompt_json("legacy completed prompt"),
            "user",
            None,
            None,
            Some(r#"{"input_tokens":12,"output_tokens":5}"#),
            100_i64,
            Some(150_i64),
        ),
        (
            2_i64,
            &fixture.turn_failed,
            &fixture.thread_tagged,
            "failed",
            prompt_json("legacy failed prompt"),
            "discord",
            Some("chan-9"),
            Some("boom"),
            None,
            200_i64,
            Some(250_i64),
        ),
        (
            3_i64,
            &fixture.turn_queued,
            &fixture.thread_tagged,
            "queued",
            prompt_json("legacy queued prompt"),
            "user",
            None,
            None,
            None,
            300_i64,
            None,
        ),
        (
            5_i64,
            &fixture.turn_running,
            &fixture.thread_tagged,
            "running",
            prompt_json("legacy running prompt"),
            "timer",
            None,
            None,
            None,
            400_i64,
            None,
        ),
        (
            6_i64,
            &fixture.turn_queued_ended,
            &fixture.thread_plain,
            "queued",
            prompt_json("legacy queued ended prompt"),
            "user",
            None,
            None,
            None,
            500_i64,
            Some(555_i64),
        ),
        (
            7_i64,
            &fixture.turn_cascade,
            &fixture.thread_cascade,
            "completed",
            prompt_json("legacy cascade prompt"),
            "user",
            None,
            None,
            None,
            600_i64,
            Some(650_i64),
        ),
    ];
    for (
        seq,
        id,
        thread_id,
        status,
        prompt,
        origin,
        reply_to,
        error,
        usage,
        created_at,
        ended_at,
    ) in turns
    {
        sqlx::query(
            "INSERT INTO turns
             (seq, id, thread_id, status, prompt_json, origin, reply_to, error,
              usage_json, created_at, ended_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(seq)
        .bind(id.as_str())
        .bind(thread_id.as_str())
        .bind(status)
        .bind(prompt)
        .bind(origin)
        .bind(reply_to)
        .bind(error)
        .bind(usage)
        .bind(created_at)
        .bind(ended_at)
        .execute(pool)
        .await
        .expect("insert legacy turn");
    }
    sqlx::query("UPDATE sqlite_sequence SET seq = 11 WHERE name = 'turns'")
        .execute(pool)
        .await
        .expect("raise legacy turns sequence high-water mark");

    let entries = [
        (
            1_i64,
            &fixture.entry_first,
            &fixture.thread_tagged,
            &fixture.turn_completed,
            entry_text_json("nebula whisper"),
            101_i64,
        ),
        (
            2_i64,
            &fixture.entry_second,
            &fixture.thread_tagged,
            &fixture.turn_failed,
            entry_text_json("phoenix failure"),
            201_i64,
        ),
        (
            3_i64,
            &fixture.entry_running,
            &fixture.thread_tagged,
            &fixture.turn_running,
            entry_text_json("running transcript"),
            401_i64,
        ),
        (
            4_i64,
            &fixture.entry_plain,
            &fixture.thread_plain,
            &fixture.turn_queued_ended,
            entry_text_json("plain transcript"),
            501_i64,
        ),
        (
            5_i64,
            &fixture.entry_cascade,
            &fixture.thread_cascade,
            &fixture.turn_cascade,
            entry_text_json("cascade transcript"),
            601_i64,
        ),
    ];
    for (seq, id, thread_id, turn_id, data, created_at) in entries {
        sqlx::query(
            "INSERT INTO entries (seq, id, thread_id, turn_id, data_json, created_at)
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(seq)
        .bind(id.as_str())
        .bind(thread_id.as_str())
        .bind(turn_id.as_str())
        .bind(&data)
        .bind(created_at)
        .execute(pool)
        .await
        .expect("insert legacy entry");
        let text: EntryData = serde_json::from_str(&data).expect("decode seed entry");
        let EntryData::Text { text } = text else {
            panic!("seed entry must be text");
        };
        sqlx::query("INSERT INTO entries_fts (rowid, text) VALUES (?, ?)")
            .bind(seq)
            .bind(text)
            .execute(pool)
            .await
            .expect("insert legacy FTS row");
    }
    sqlx::query("UPDATE sqlite_sequence SET seq = 20 WHERE name = 'entries'")
        .execute(pool)
        .await
        .expect("raise legacy entries sequence high-water mark");

    sqlx::query(
        "INSERT INTO attachments (thread_id, digest, mime, name, data)
         VALUES (?, ?, 'text/plain', 'legacy.txt', ?)",
    )
    .bind(fixture.thread_tagged.as_str())
    .bind(&fixture.digest)
    .bind(b"legacy attachment".as_slice())
    .execute(pool)
    .await
    .expect("insert legacy attachment");

    sqlx::query(
        "INSERT INTO attachments (thread_id, digest, mime, name, data)
         VALUES (?, ?, 'application/octet-stream', 'cascade.bin', ?)",
    )
    .bind(fixture.thread_cascade.as_str())
    .bind(&fixture.cascade_digest)
    .bind(b"cascade attachment".as_slice())
    .execute(pool)
    .await
    .expect("insert cascade attachment");

    sqlx::query(
        "INSERT INTO timers (id, bot, due_at, recurrence, prompt, reply_to)
         VALUES (?, 'bot-a', 5000, '0 9 * * *', 'daily prompt', 'chan-1')",
    )
    .bind(fixture.timer_one.as_str())
    .execute(pool)
    .await
    .expect("insert recurring legacy timer");

    sqlx::query(
        "INSERT INTO timers (id, bot, due_at, recurrence, prompt, reply_to)
         VALUES (?, 'bot-b', 6000, NULL, 'one shot', NULL)",
    )
    .bind(fixture.timer_two.as_str())
    .execute(pool)
    .await
    .expect("insert one-shot legacy timer");

    sqlx::query(
        "INSERT INTO children (parent_id, env, child_id, dedup_key, title, created_at)
         VALUES (?, 'peer', ?, 'dedup-1', 'Child one', 700)",
    )
    .bind(fixture.thread_tagged.as_str())
    .bind(fixture.thread_thinking.as_str())
    .execute(pool)
    .await
    .expect("insert legacy child");

    sqlx::query(
        "INSERT INTO children (parent_id, env, child_id, dedup_key, title, created_at)
         VALUES (?, 'local', ?, NULL, 'Child cascade', 701)",
    )
    .bind(fixture.thread_cascade.as_str())
    .bind(fixture.thread_plain.as_str())
    .execute(pool)
    .await
    .expect("insert cascade child");

    fixture
}

async fn load_thread(pool: &SqlitePool, id: &ThreadId) -> Option<MigratedThread> {
    let row = sqlx::query(
        "SELECT title, model, thinking, options_json, session_id, parent_env, parent_id,
                archived, unread, created_at, updated_at
         FROM threads WHERE id = ?",
    )
    .bind(id.as_str())
    .fetch_optional(pool)
    .await
    .expect("load migrated thread");
    row.map(|row| MigratedThread {
        title: row.get("title"),
        model: row.get("model"),
        thinking: row.get("thinking"),
        options_json: row.get("options_json"),
        session_id: row.get("session_id"),
        parent_env: row.get("parent_env"),
        parent_id: row.get("parent_id"),
        archived: row.get("archived"),
        unread: row.get("unread"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    })
}

async fn load_turn(pool: &SqlitePool, id: &TurnId) -> Option<MigratedTurn> {
    let row = sqlx::query(
        "SELECT seq, id, thread_id, status, prompt_json, origin, reply_to, error,
                usage_json, created_at, ended_at
         FROM turns WHERE id = ?",
    )
    .bind(id.as_str())
    .fetch_optional(pool)
    .await
    .expect("load migrated turn");
    row.map(|row| MigratedTurn {
        seq: row.get("seq"),
        id: row.get("id"),
        thread_id: row.get("thread_id"),
        status: row.get("status"),
        prompt_json: row.get("prompt_json"),
        origin: row.get("origin"),
        reply_to: row.get("reply_to"),
        error: row.get("error"),
        usage_json: row.get("usage_json"),
        created_at: row.get("created_at"),
        ended_at: row.get("ended_at"),
    })
}

async fn load_entry(pool: &SqlitePool, id: &EntryId) -> Option<MigratedEntry> {
    let row = sqlx::query(
        "SELECT id, thread_id, turn_id, data_json, created_at FROM entries WHERE id = ?",
    )
    .bind(id.as_str())
    .fetch_optional(pool)
    .await
    .expect("load migrated entry");
    row.map(|row| MigratedEntry {
        id: row.get("id"),
        thread_id: row.get("thread_id"),
        turn_id: row.get("turn_id"),
        data_json: row.get("data_json"),
        created_at: row.get("created_at"),
    })
}

async fn load_timer(pool: &SqlitePool, id: &TimerId) -> Option<MigratedTimer> {
    let row = sqlx::query(
        "SELECT id, bot, due_at, recurrence, prompt, reply_to FROM timers WHERE id = ?",
    )
    .bind(id.as_str())
    .fetch_optional(pool)
    .await
    .expect("load migrated timer");
    row.map(|row| MigratedTimer {
        id: row.get("id"),
        bot: row.get("bot"),
        due_at: row.get("due_at"),
        recurrence: row.get("recurrence"),
        prompt: row.get("prompt"),
        reply_to: row.get("reply_to"),
    })
}

async fn load_children(pool: &SqlitePool) -> Vec<MigratedChild> {
    let rows = sqlx::query(
        "SELECT parent_id, env, child_id, dedup_key, title, created_at
         FROM children ORDER BY parent_id, env, child_id",
    )
    .fetch_all(pool)
    .await
    .expect("load migrated children");
    rows.into_iter()
        .map(|row| MigratedChild {
            parent_id: row.get("parent_id"),
            env: row.get("env"),
            child_id: row.get("child_id"),
            dedup_key: row.get("dedup_key"),
            title: row.get("title"),
            created_at: row.get("created_at"),
        })
        .collect()
}

fn parse_options(json: &str) -> BTreeMap<String, OptionValue> {
    serde_json::from_str(json).expect("parse migrated options_json")
}

async fn assert_migrated_database(
    path: &Path,
    fixture: &LegacyFixture,
    first_turn: &TurnId,
    second_turn: &TurnId,
) {
    let pool = connect(path).await;

    let violations = sqlx::query("PRAGMA foreign_key_check")
        .fetch_all(&pool)
        .await
        .expect("run foreign_key_check");
    assert!(violations.is_empty(), "foreign key violations remain");
    let integrity: String = sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_one(&pool)
        .await
        .expect("run integrity_check");
    assert_eq!(integrity, "ok");

    let tables = sqlx::query(
        "SELECT name, sql FROM sqlite_master
         WHERE type = 'table'
           AND name IN ('threads', 'turns', 'entries', 'attachments', 'timers', 'children')",
    )
    .fetch_all(&pool)
    .await
    .expect("inspect migrated tables");
    assert_eq!(tables.len(), 6);
    for row in &tables {
        let name: String = row.get("name");
        let sql: String = row.get("sql");
        assert!(sql.contains("STRICT"), "{name} is not STRICT: {sql}");
    }

    for index in ["threads_repo", "turns_one_running", "turns_thread"] {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?",
        )
        .bind(index)
        .fetch_one(&pool)
        .await
        .expect("count migrated index");
        assert_eq!(count, 1, "missing rebuilt index {index}");
    }
    let queued_index: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'turns_queue'",
    )
    .fetch_one(&pool)
    .await
    .expect("count removed turns_queue index");
    assert_eq!(queued_index, 0, "turns_queue index must be dropped");

    let columns = sqlx::query("SELECT name FROM pragma_table_info('threads')")
        .fetch_all(&pool)
        .await
        .expect("inspect threads columns");
    let names: Vec<String> = columns.iter().map(|row| row.get("name")).collect();
    assert!(names.iter().any(|name| name == "thinking"));
    assert!(!names.iter().any(|name| name == "permissions"));

    let rejected = sqlx::query(
        "INSERT INTO turns (id, thread_id, status, prompt_json, origin, created_at)
         VALUES (?, ?, 'queued', ?, 'user', 1)",
    )
    .bind(TurnId::new().as_str())
    .bind(fixture.thread_tagged.as_str())
    .bind(prompt_json("queued must fail"))
    .execute(&pool)
    .await
    .expect_err("queued turn status must be rejected by the new CHECK");
    assert!(
        rejected.to_string().to_ascii_lowercase().contains("check"),
        "unexpected queued insert error: {rejected}"
    );

    let tagged = load_thread(&pool, &fixture.thread_tagged)
        .await
        .expect("tagged thread survives");
    assert_eq!(tagged.title, "Tagged legacy thread");
    assert_eq!(tagged.model.as_deref(), Some("deep"));
    assert_eq!(tagged.thinking.as_deref(), Some("high"));
    assert_eq!(
        parse_options(&tagged.options_json),
        BTreeMap::from([
            ("speed".to_owned(), OptionValue::Select("fast".to_owned())),
            ("verbose".to_owned(), OptionValue::Boolean(true)),
        ])
    );
    assert_eq!(tagged.created_at, 1_000);
    assert!(
        tagged.updated_at > 4_000,
        "new activity should touch the migrated thread"
    );
    assert_eq!(tagged.archived, 0);
    assert_eq!(
        tagged.unread, 1,
        "a completed live turn marks the migrated thread unread"
    );

    let plain = load_thread(&pool, &fixture.thread_plain)
        .await
        .expect("plain thread survives");
    assert_eq!(plain.title, "Plain legacy thread");
    assert_eq!(plain.model.as_deref(), Some("deep"));
    assert_eq!(plain.thinking.as_deref(), Some("low"));
    assert_eq!(
        parse_options(&plain.options_json),
        BTreeMap::from([
            ("speed".to_owned(), OptionValue::Select("fast".to_owned())),
            ("verbose".to_owned(), OptionValue::Boolean(true)),
        ])
    );

    let thinking = load_thread(&pool, &fixture.thread_thinking)
        .await
        .expect("thinking thread survives");
    assert_eq!(thinking.title, "Thinking custom thread");
    assert_eq!(thinking.model.as_deref(), Some("echo"));
    assert_eq!(thinking.thinking.as_deref(), Some("medium"));
    assert_eq!(
        parse_options(&thinking.options_json),
        BTreeMap::from([("fast".to_owned(), OptionValue::Boolean(true))])
    );
    assert_eq!(thinking.session_id.as_deref(), Some("legacy-session-123"));
    assert_eq!(thinking.parent_env.as_deref(), Some("peer"));
    assert_eq!(
        thinking.parent_id.as_deref(),
        Some(fixture.thread_tagged.as_str())
    );
    assert_eq!(thinking.archived, 1);
    assert_eq!(thinking.unread, 1);
    assert_eq!(thinking.created_at, 3_000);
    assert_eq!(thinking.updated_at, 2_000);

    let cascade = load_thread(&pool, &fixture.thread_cascade).await;
    assert!(cascade.is_none(), "cascade thread should be deleted");

    let completed = load_turn(&pool, &fixture.turn_completed)
        .await
        .expect("completed turn survives");
    assert_eq!(completed.seq, 1);
    assert_eq!(completed.id, fixture.turn_completed.as_str());
    assert_eq!(completed.thread_id, fixture.thread_tagged.as_str());
    assert_eq!(completed.status, "completed");
    assert_eq!(completed.origin, "user");
    assert_eq!(
        completed.prompt_json,
        prompt_json("legacy completed prompt")
    );
    assert_eq!(
        completed.usage_json.as_deref(),
        Some(r#"{"input_tokens":12,"output_tokens":5}"#)
    );
    assert_eq!(completed.created_at, 100);
    assert_eq!(completed.ended_at, Some(150));
    assert!(completed.reply_to.is_none());
    assert!(completed.error.is_none());

    let failed = load_turn(&pool, &fixture.turn_failed)
        .await
        .expect("failed turn survives");
    assert_eq!(failed.seq, 2);
    assert_eq!(failed.status, "failed");
    assert_eq!(failed.origin, "discord");
    assert_eq!(failed.reply_to.as_deref(), Some("chan-9"));
    assert_eq!(failed.error.as_deref(), Some("boom"));
    assert_eq!(failed.created_at, 200);
    assert_eq!(failed.ended_at, Some(250));

    let queued = load_turn(&pool, &fixture.turn_queued)
        .await
        .expect("converted queued turn survives");
    assert_eq!(queued.seq, 3);
    assert_eq!(queued.status, "cancelled");
    assert_eq!(queued.ended_at, Some(300));
    assert_eq!(queued.prompt_json, prompt_json("legacy queued prompt"));
    assert_eq!(queued.created_at, 300);

    let running = load_turn(&pool, &fixture.turn_running)
        .await
        .expect("interrupted running turn survives");
    assert_eq!(running.seq, 5);
    assert_eq!(running.status, "interrupted");
    assert_eq!(running.origin, "timer");
    assert_eq!(running.created_at, 400);
    assert!(
        running.ended_at.is_some(),
        "startup cleanup must set ended_at"
    );
    assert_eq!(running.prompt_json, prompt_json("legacy running prompt"));

    let queued_ended = load_turn(&pool, &fixture.turn_queued_ended)
        .await
        .expect("queued turn with ended_at survives");
    assert_eq!(queued_ended.status, "cancelled");
    assert_eq!(queued_ended.ended_at, Some(555));

    assert!(load_turn(&pool, &fixture.turn_cascade).await.is_none());

    let new_first = load_turn(&pool, first_turn)
        .await
        .expect("new turn on tagged thread");
    assert_eq!(new_first.seq, 12);
    assert_eq!(new_first.status, "completed");
    assert_eq!(new_first.thread_id, fixture.thread_tagged.as_str());
    let new_second = load_turn(&pool, second_turn)
        .await
        .expect("new turn on plain thread");
    assert_eq!(new_second.seq, 13);
    assert_eq!(new_second.status, "completed");
    assert_eq!(new_second.thread_id, fixture.thread_plain.as_str());

    let entry_first = load_entry(&pool, &fixture.entry_first)
        .await
        .expect("first entry survives");
    assert_eq!(entry_first.id, fixture.entry_first.as_str());
    assert_eq!(entry_first.thread_id, fixture.thread_tagged.as_str());
    assert_eq!(
        entry_first.turn_id.as_deref(),
        Some(fixture.turn_completed.as_str()),
        "entries.turn_id must survive the turns rebuild"
    );
    assert_eq!(entry_first.data_json, entry_text_json("nebula whisper"));
    assert_eq!(entry_first.created_at, 101);

    let entry_second = load_entry(&pool, &fixture.entry_second)
        .await
        .expect("second entry survives");
    assert_eq!(
        entry_second.turn_id.as_deref(),
        Some(fixture.turn_failed.as_str())
    );
    let entry_running = load_entry(&pool, &fixture.entry_running)
        .await
        .expect("running entry survives");
    assert_eq!(
        entry_running.turn_id.as_deref(),
        Some(fixture.turn_running.as_str())
    );
    let entry_plain = load_entry(&pool, &fixture.entry_plain)
        .await
        .expect("plain entry survives");
    assert_eq!(
        entry_plain.turn_id.as_deref(),
        Some(fixture.turn_queued_ended.as_str())
    );
    assert!(load_entry(&pool, &fixture.entry_cascade).await.is_none());

    let fts_hits: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM entries_fts
         WHERE entries_fts MATCH '\"nebula\"' AND rowid = 1",
    )
    .fetch_one(&pool)
    .await
    .expect("query preserved FTS row");
    assert_eq!(fts_hits, 1);
    let cascade_hits: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM entries_fts WHERE entries_fts MATCH '\"cascade\"'",
    )
    .fetch_one(&pool)
    .await
    .expect("query deleted FTS row");
    assert_eq!(cascade_hits, 0);

    let attachment =
        sqlx::query("SELECT mime, name, data FROM attachments WHERE thread_id = ? AND digest = ?")
            .bind(fixture.thread_tagged.as_str())
            .bind(&fixture.digest)
            .fetch_optional(&pool)
            .await
            .expect("load preserved attachment")
            .expect("attachment survives");
    assert_eq!(attachment.get::<String, _>("mime"), "text/plain");
    assert_eq!(attachment.get::<String, _>("name"), "legacy.txt");
    assert_eq!(attachment.get::<Vec<u8>, _>("data"), b"legacy attachment");
    let cascade_attachment: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM attachments WHERE thread_id = ?")
            .bind(fixture.thread_cascade.as_str())
            .fetch_one(&pool)
            .await
            .expect("count cascade attachments");
    assert_eq!(cascade_attachment, 0);

    let timer_one = load_timer(&pool, &fixture.timer_one)
        .await
        .expect("recurring timer survives");
    assert_eq!(timer_one.id, fixture.timer_one.as_str());
    assert_eq!(timer_one.bot, "bot-a");
    assert_eq!(timer_one.due_at, 5000);
    assert_eq!(timer_one.recurrence.as_deref(), Some("0 9 * * *"));
    assert_eq!(timer_one.prompt, "daily prompt");
    assert_eq!(timer_one.reply_to.as_deref(), Some("chan-1"));

    let timer_two = load_timer(&pool, &fixture.timer_two)
        .await
        .expect("one-shot timer survives");
    assert_eq!(timer_two.bot, "bot-b");
    assert_eq!(timer_two.due_at, 6000);
    assert!(timer_two.recurrence.is_none());
    assert_eq!(timer_two.prompt, "one shot");
    assert!(timer_two.reply_to.is_none());

    let children = load_children(&pool).await;
    assert_eq!(children.len(), 1, "cascade child should be deleted");
    assert_eq!(children[0].parent_id, fixture.thread_tagged.as_str());
    assert_eq!(children[0].env, "peer");
    assert_eq!(children[0].child_id, fixture.thread_thinking.as_str());
    assert_eq!(children[0].dedup_key.as_deref(), Some("dedup-1"));
    assert_eq!(children[0].title, "Child one");
    assert_eq!(children[0].created_at, 700);

    let turns_sequence: i64 =
        sqlx::query_scalar("SELECT seq FROM sqlite_sequence WHERE name = 'turns'")
            .fetch_one(&pool)
            .await
            .expect("read turns sequence");
    assert_eq!(turns_sequence, 13);

    pool.close().await;
}

#[tokio::test]
async fn migrates_origin_main_database_losslessly() {
    let daemon = Daemon::new(&echo_harness(""));
    let work = daemon.root.join("work");
    fs::create_dir_all(&work).expect("create work directory");
    let database = daemon.state.join("test/viz.sqlite");
    fs::create_dir_all(database.parent().expect("database parent"))
        .expect("create state directory");
    let fixture = prepare_legacy_database(&database, &work).await;

    let (server, client) = daemon.start().await;

    let live_pool = connect(&database).await;
    let migrated_turns_sequence: i64 =
        sqlx::query_scalar("SELECT seq FROM sqlite_sequence WHERE name = 'turns'")
            .fetch_one(&live_pool)
            .await
            .expect("read migrated turns sequence");
    assert_eq!(migrated_turns_sequence, 11);
    let migrated_entries_sequence: i64 =
        sqlx::query_scalar("SELECT seq FROM sqlite_sequence WHERE name = 'entries'")
            .fetch_one(&live_pool)
            .await
            .expect("read migrated entries sequence");
    assert_eq!(migrated_entries_sequence, 20);
    let live_tagged = load_thread(&live_pool, &fixture.thread_tagged)
        .await
        .expect("read migrated tagged thread before activity");
    assert_eq!(live_tagged.created_at, 1_000);
    assert_eq!(live_tagged.updated_at, 4_000);
    live_pool.close().await;

    let snapshot = call(&client, methods::WorkspaceSnapshot).await;
    assert_eq!(snapshot.threads.len(), 4);
    let tagged_summary = snapshot
        .threads
        .iter()
        .find(|thread| thread.id == fixture.thread_tagged)
        .expect("tagged thread listed");
    assert_eq!(tagged_summary.title, "Tagged legacy thread");
    assert_eq!(tagged_summary.settings.model.as_deref(), Some("deep"));
    assert_eq!(tagged_summary.settings.thinking.as_deref(), Some("high"));
    assert_eq!(
        tagged_summary.settings.options,
        BTreeMap::from([
            ("speed".to_owned(), OptionValue::Select("fast".to_owned())),
            ("verbose".to_owned(), OptionValue::Boolean(true)),
        ])
    );
    let plain_summary = snapshot
        .threads
        .iter()
        .find(|thread| thread.id == fixture.thread_plain)
        .expect("plain thread listed");
    assert_eq!(plain_summary.settings.thinking.as_deref(), Some("low"));
    let thinking_summary = snapshot
        .threads
        .iter()
        .find(|thread| thread.id == fixture.thread_thinking)
        .expect("thinking thread listed");
    assert_eq!(
        thinking_summary.settings.thinking.as_deref(),
        Some("medium")
    );
    assert_eq!(
        thinking_summary.settings.options,
        BTreeMap::from([("fast".to_owned(), OptionValue::Boolean(true))])
    );
    assert_eq!(
        thinking_summary
            .parent
            .as_ref()
            .map(|parent| parent.env.as_str()),
        Some("peer")
    );
    assert_eq!(
        thinking_summary
            .parent
            .as_ref()
            .map(|parent| &parent.thread_id),
        Some(&fixture.thread_tagged)
    );
    assert!(thinking_summary.archived);
    assert!(thinking_summary.unread);

    let tagged_detail = call(
        &client,
        methods::ThreadGet {
            id: fixture.thread_tagged.clone(),
        },
    )
    .await;
    assert_eq!(
        tagged_detail.summary.settings.thinking.as_deref(),
        Some("high")
    );
    let thinking_detail = call(
        &client,
        methods::ThreadGet {
            id: fixture.thread_thinking.clone(),
        },
    )
    .await;
    assert_eq!(
        thinking_detail.summary.settings.thinking.as_deref(),
        Some("medium")
    );
    assert_eq!(
        thinking_detail.summary.settings.options,
        BTreeMap::from([("fast".to_owned(), OptionValue::Boolean(true))])
    );

    let page = call(
        &client,
        methods::ThreadEntries {
            id: fixture.thread_tagged.clone(),
            cursor: EntryCursor::Latest,
            limit: Some(200),
        },
    )
    .await;
    let seqs: Vec<i64> = page.entries.iter().map(|entry| entry.seq).collect();
    assert_eq!(seqs, vec![1, 2, 3]);
    assert_eq!(
        page.entries
            .iter()
            .find(|entry| entry.id == fixture.entry_first)
            .and_then(|entry| entry.turn_id.as_ref()),
        Some(&fixture.turn_completed)
    );
    assert!(
        page.turns
            .iter()
            .any(|turn| turn.id == fixture.turn_failed && turn.status == TurnStatus::Failed)
    );
    assert!(page.turns.iter().any(|turn| {
        turn.id == fixture.turn_running
            && turn.status == TurnStatus::Interrupted
            && turn.ended_at.is_some()
    }));

    let hits = call(
        &client,
        methods::Search {
            query: "nebula".to_owned(),
            thread_id: None,
            limit: Some(10),
        },
    )
    .await;
    assert!(hits.iter().any(|hit| {
        hit.thread_id == fixture.thread_tagged
            && hit.entry_id == fixture.entry_first
            && hit.entry_seq == 1
            && hit.thread_title == "Tagged legacy thread"
    }));

    let attachment = call(
        &client,
        methods::AttachmentGet {
            thread_id: fixture.thread_tagged.clone(),
            digest: fixture.digest.clone(),
        },
    )
    .await;
    assert_eq!(attachment.digest, fixture.digest);
    assert_eq!(attachment.name, "legacy.txt");
    assert_eq!(attachment.mime, "text/plain");
    assert_eq!(attachment.size, 17);
    assert_eq!(
        attachment.data_base64,
        STANDARD.encode(b"legacy attachment")
    );

    let timers = call(&client, methods::BotReminders { bot: None }).await;
    assert_eq!(timers.len(), 2);
    assert!(timers.iter().any(|timer| timer.id == fixture.timer_one
        && timer.bot == "bot-a"
        && timer.due_at == 5000
        && timer.recurrence.as_deref() == Some("0 9 * * *")
        && timer.prompt == "daily prompt"
        && timer.reply_to.as_deref() == Some("chan-1")));
    assert!(timers.iter().any(|timer| timer.id == fixture.timer_two
        && timer.bot == "bot-b"
        && timer.due_at == 6000
        && timer.recurrence.is_none()
        && timer.prompt == "one shot"
        && timer.reply_to.is_none()));

    let cascade_hits = call(
        &client,
        methods::Search {
            query: "cascade".to_owned(),
            thread_id: None,
            limit: Some(10),
        },
    )
    .await;
    assert!(cascade_hits.iter().any(|hit| {
        hit.thread_id == fixture.thread_cascade && hit.entry_id == fixture.entry_cascade
    }));

    let first_turn = send_turn(&client, &fixture.thread_tagged, "configured", Vec::new()).await;
    assert_eq!(first_turn.seq, 12);
    let first_answer = completed_answer_from(
        wait_turn(&client, &fixture.thread_tagged, &first_turn.id, 20_000).await,
    );
    assert!(first_answer.ends_with("deep/high"), "{first_answer}");
    assert!(
        first_answer.contains("nebula whisper"),
        "legacy transcript should seed the resumed session: {first_answer}"
    );
    let second_turn = send_turn(&client, &fixture.thread_plain, "configured", Vec::new()).await;
    assert_eq!(second_turn.seq, 13);
    let second_answer = completed_answer_from(
        wait_turn(&client, &fixture.thread_plain, &second_turn.id, 20_000).await,
    );
    assert!(second_answer.ends_with("deep/low"), "{second_answer}");

    let deleted = call(
        &client,
        methods::ThreadDelete {
            id: fixture.thread_cascade.clone(),
        },
    )
    .await;
    assert!(matches!(deleted, viz_protocol::ThreadDeleted::NoWorktree));
    let missing = rpc_err(
        &client,
        methods::ThreadGet {
            id: fixture.thread_cascade.clone(),
        }
        .into(),
    )
    .await;
    assert_eq!(missing.code, viz_protocol::ErrorCode::NotFound);

    let after_delete_hits = call(
        &client,
        methods::Search {
            query: "cascade".to_owned(),
            thread_id: None,
            limit: Some(10),
        },
    )
    .await;
    assert_eq!(after_delete_hits.len(), 0);

    server.shutdown().await;

    assert_migrated_database(&database, &fixture, &first_turn.id, &second_turn.id).await;
}

#[test]
fn origin_main_0001_schema_checksum_is_pinned() {
    let checksum = hex::encode(Sha384::digest(include_bytes!(
        "../migrations/0001_schema.sql"
    )));
    assert_eq!(
        checksum, ORIGIN_MAIN_0001_SHA384,
        "0001_schema.sql must remain byte-identical to origin/main"
    );
}

#[tokio::test]
async fn promotes_legacy_model_and_skips_blank_option_candidates() {
    let dir = tempdir().expect("create migration test directory");
    let database = dir.path().join("legacy.sqlite");
    let pool = connect_with_foreign_keys(&database, false).await;
    apply_legacy_0001_schema(&pool).await;

    let cases = vec![
        PromotionCase {
            id: ThreadId::new(),
            old_model: None,
            options: r#"{"model":{"select":"deep"}}"#,
            expected_model: Some("deep"),
            expected_thinking: None,
            expected_options: "{}",
        },
        PromotionCase {
            id: ThreadId::new(),
            old_model: Some("base"),
            options: r#"{"model":{"select":"override"}}"#,
            expected_model: Some("override"),
            expected_thinking: None,
            expected_options: "{}",
        },
        PromotionCase {
            id: ThreadId::new(),
            old_model: Some("base"),
            options: r#"{"model":""}"#,
            expected_model: Some("base"),
            expected_thinking: None,
            expected_options: "{}",
        },
        PromotionCase {
            id: ThreadId::new(),
            old_model: Some("base"),
            options: r#"{"model":" \t\n "}"#,
            expected_model: Some("base"),
            expected_thinking: None,
            expected_options: "{}",
        },
        PromotionCase {
            id: ThreadId::new(),
            old_model: None,
            options: r#"{"model":"PlainModel"}"#,
            expected_model: Some("PlainModel"),
            expected_thinking: None,
            expected_options: "{}",
        },
        PromotionCase {
            id: ThreadId::new(),
            old_model: Some("BaseModel"),
            options: r#"{"model":{"select":"   "},"thinking":"","effort":"high"}"#,
            expected_model: Some("BaseModel"),
            expected_thinking: Some("high"),
            expected_options: "{}",
        },
        PromotionCase {
            id: ThreadId::new(),
            old_model: None,
            options: r#"{"thinking":"","effort":"high"}"#,
            expected_model: None,
            expected_thinking: Some("high"),
            expected_options: "{}",
        },
        PromotionCase {
            id: ThreadId::new(),
            old_model: None,
            options: r#"{"thinking":{"boolean":true},"effort":{"select":"medium"}}"#,
            expected_model: None,
            expected_thinking: Some("medium"),
            expected_options: "{}",
        },
        PromotionCase {
            id: ThreadId::new(),
            old_model: None,
            options: r#"{"thinking":null,"thought_level":"low"}"#,
            expected_model: None,
            expected_thinking: Some("low"),
            expected_options: "{}",
        },
        PromotionCase {
            id: ThreadId::new(),
            old_model: None,
            options: r#"{"thinking":"  ","reasoning_effort":"HighCase"}"#,
            expected_model: None,
            expected_thinking: Some("HighCase"),
            expected_options: "{}",
        },
        PromotionCase {
            id: ThreadId::new(),
            old_model: Some("fallback"),
            options: r#"{"model":{"boolean":true},"thinking":42,"mode":{"select":"plan"},"speed":{"select":"fast"}}"#,
            expected_model: Some("fallback"),
            expected_thinking: None,
            expected_options: r#"{"speed":{"select":"fast"}}"#,
        },
    ];

    for case in &cases {
        sqlx::query(
            "INSERT INTO threads
             (id, title, repo, cwd, worktree, harness, model, options_json, permissions,
              session_id, parent_env, parent_id, bot, archived, unread, created_at, updated_at)
             VALUES (?, ?, '/repo', '/cwd', NULL, 'echo', ?, ?, 'ask',
                     NULL, NULL, NULL, NULL, 0, 0, 1, 1)",
        )
        .bind(case.id.as_str())
        .bind(case.id.as_str())
        .bind(case.old_model)
        .bind(case.options)
        .execute(&pool)
        .await
        .expect("insert promotion case thread");
    }

    let migrations_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    let migrator = Migrator::new(migrations_dir.as_path())
        .await
        .expect("resolve workspace migrations");
    migrator.run(&pool).await.expect("apply migration 0002");

    for case in &cases {
        let row = load_thread(&pool, &case.id)
            .await
            .expect("load migrated promotion case");
        assert_eq!(
            row.model.as_deref(),
            case.expected_model,
            "model for {}",
            case.options
        );
        assert_eq!(
            row.thinking.as_deref(),
            case.expected_thinking,
            "thinking for {}",
            case.options
        );
        assert_eq!(
            row.options_json, case.expected_options,
            "options_json for {}",
            case.options
        );
    }
    let violations: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pragma_foreign_key_check")
        .fetch_one(&pool)
        .await
        .expect("check foreign keys after option migration");
    assert_eq!(violations, 0);
    let versions: Vec<i64> = sqlx::query("SELECT version FROM _sqlx_migrations ORDER BY version")
        .fetch_all(&pool)
        .await
        .expect("read migration versions")
        .iter()
        .map(|row| row.get("version"))
        .collect();
    assert_eq!(versions, vec![1_i64, 2]);
    pool.close().await;
}

#[tokio::test]
async fn failed_0002_migration_rolls_back_atomically() {
    let daemon = Daemon::new(&echo_harness(""));
    let work = daemon.root.join("work");
    fs::create_dir_all(&work).expect("create work directory");
    let database = daemon.state.join("test/viz.sqlite");
    fs::create_dir_all(database.parent().expect("database parent"))
        .expect("create state directory");
    let fixture = prepare_legacy_database(&database, &work).await;

    let pool = connect_with_foreign_keys(&database, false).await;
    let missing_thread = ThreadId::new();
    sqlx::query(
        "INSERT INTO attachments (thread_id, digest, mime, name, data)
         VALUES (?, 'dangling', 'application/octet-stream', 'orphan.bin', x'00')",
    )
    .bind(missing_thread.as_str())
    .execute(&pool)
    .await
    .expect("insert dangling legacy attachment");
    pool.close().await;

    let error = viz_server::Server::start(Some(&daemon.config))
        .await
        .expect_err("dangling foreign key must fail migration 0002");
    let message = error.to_string();
    assert!(message.contains("applying SQLite migrations"), "{message}");

    let pool = connect(&database).await;
    let versions: Vec<i64> = sqlx::query("SELECT version FROM _sqlx_migrations ORDER BY version")
        .fetch_all(&pool)
        .await
        .expect("read rollback migration versions")
        .iter()
        .map(|row| row.get("version"))
        .collect();
    assert_eq!(versions, vec![1_i64], "version 2 must not be recorded");

    let columns = sqlx::query("SELECT name FROM pragma_table_info('threads')")
        .fetch_all(&pool)
        .await
        .expect("inspect rolled-back threads columns");
    let names: Vec<String> = columns.iter().map(|row| row.get("name")).collect();
    assert!(names.iter().any(|name| name == "permissions"));
    assert!(!names.iter().any(|name| name == "thinking"));

    let scratch_tables: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master
         WHERE type = 'table' AND name IN ('threads_new', 'turns_new')",
    )
    .fetch_one(&pool)
    .await
    .expect("count scratch rebuilt tables");
    assert_eq!(scratch_tables, 0);
    let turns_queue: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'turns_queue'",
    )
    .fetch_one(&pool)
    .await
    .expect("count rolled-back turns_queue index");
    assert_eq!(turns_queue, 1);

    let queued: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM turns WHERE id = ? AND status = 'queued' AND ended_at IS NULL",
    )
    .bind(fixture.turn_queued.as_str())
    .fetch_one(&pool)
    .await
    .expect("read rolled-back queued turn");
    assert_eq!(queued, 1);
    let tagged =
        sqlx::query("SELECT title, model, options_json, permissions FROM threads WHERE id = ?")
            .bind(fixture.thread_tagged.as_str())
            .fetch_one(&pool)
            .await
            .expect("read rolled-back tagged thread");
    assert_eq!(tagged.get::<String, _>("title"), "Tagged legacy thread");
    assert_eq!(
        tagged.get::<Option<String>, _>("model").as_deref(),
        Some("deep")
    );
    assert_eq!(tagged.get::<String, _>("options_json"), TAGGED_OPTIONS);
    assert_eq!(tagged.get::<String, _>("permissions"), "allow");

    let turns_sequence: i64 =
        sqlx::query_scalar("SELECT seq FROM sqlite_sequence WHERE name = 'turns'")
            .fetch_one(&pool)
            .await
            .expect("read rolled-back turns sequence");
    assert_eq!(turns_sequence, 11);
    let entries_sequence: i64 =
        sqlx::query_scalar("SELECT seq FROM sqlite_sequence WHERE name = 'entries'")
            .fetch_one(&pool)
            .await
            .expect("read rolled-back entries sequence");
    assert_eq!(entries_sequence, 20);
    let attachments: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM attachments")
        .fetch_one(&pool)
        .await
        .expect("count rolled-back attachments");
    assert_eq!(attachments, 3);
    pool.close().await;
}

#[tokio::test]
async fn pending_migration_backs_up_an_existing_database_once() {
    let daemon = Daemon::new(&echo_harness(""));
    let work = daemon.root.join("work");
    fs::create_dir_all(&work).expect("create work directory");
    let database = daemon.state.join("test/viz.sqlite");
    fs::create_dir_all(database.parent().expect("database parent"))
        .expect("create state directory");
    let _fixture = prepare_legacy_database(&database, &work).await;
    let backup = std::path::PathBuf::from(format!("{}.pre-migrate-v2.bak", database.display()));
    assert!(!backup.exists());

    let (server, _client) = daemon.start().await;
    assert!(backup.is_file(), "pre-migration backup must be created");
    let backup_pool = connect(&backup).await;
    let versions: Vec<i64> = sqlx::query("SELECT version FROM _sqlx_migrations ORDER BY version")
        .fetch_all(&backup_pool)
        .await
        .expect("read backup migration versions")
        .iter()
        .map(|row| row.get("version"))
        .collect();
    assert_eq!(
        versions,
        vec![1_i64],
        "backup keeps the pre-migration schema"
    );
    let columns = sqlx::query("SELECT name FROM pragma_table_info('threads')")
        .fetch_all(&backup_pool)
        .await
        .expect("inspect backup columns");
    let names: Vec<String> = columns.iter().map(|row| row.get("name")).collect();
    assert!(names.iter().any(|name| name == "permissions"));
    assert!(!names.iter().any(|name| name == "thinking"));
    backup_pool.close().await;
    server.shutdown().await;

    let second = Daemon::new(&echo_harness(""));
    let second_work = second.root.join("work");
    fs::create_dir_all(&second_work).expect("create second work directory");
    let second_database = second.state.join("test/viz.sqlite");
    fs::create_dir_all(second_database.parent().expect("database parent"))
        .expect("create second state directory");
    let _fixture = prepare_legacy_database(&second_database, &second_work).await;
    let second_backup =
        std::path::PathBuf::from(format!("{}.pre-migrate-v2.bak", second_database.display()));
    fs::write(&second_backup, "existing-backup").expect("pre-create backup");
    let (second_server, _client) = second.start().await;
    assert_eq!(
        fs::read_to_string(&second_backup).expect("read existing backup"),
        "existing-backup",
        "an existing pre-migration backup is never overwritten"
    );
    second_server.shutdown().await;
}
