//! Invariants the migrated schema itself enforces, checked against a fresh
//! in-memory database with raw SQL: what no code path may write.

use sqlx::{Connection, Executor, SqliteConnection};

const THREAD: [u8; 16] = [1; 16];
const BOT_THREAD: [u8; 16] = [8; 16];

/// A fresh migrated database holding one thread.
async fn database() -> SqliteConnection {
    let mut db = SqliteConnection::connect("sqlite::memory:")
        .await
        .expect("open an in-memory database");
    sqlx::migrate!("./migrations")
        .run(&mut db)
        .await
        .expect("migrate the schema");
    sqlx::query(
        "INSERT INTO threads (id, title, user_title, harness, cwd, updated_at)
         VALUES (?1, 'thread', 0, 'echo', '/', 0)",
    )
    .bind(THREAD.as_slice())
    .execute(&mut db)
    .await
    .expect("insert a thread");
    sqlx::query(
        "INSERT INTO threads (id, title, user_title, harness, cwd, updated_at, bot)
         VALUES (?1, 'home', 0, 'echo', '/', 0, 'keeper')",
    )
    .bind(BOT_THREAD.as_slice())
    .execute(&mut db)
    .await
    .expect("insert a bot home");
    db
}

/// Inserts a queued run of `kind` as `id`, returning whether the schema
/// accepted it.
async fn queue(
    db: &mut SqliteConnection,
    id: u8,
    kind: &str,
    priority: i64,
    configuration: Option<&str>,
) -> bool {
    let prompt_json = if configuration.is_some() || matches!(kind, "configure" | "switch" | "open")
    {
        r#"{"text":"","refs":[]}"#
    } else {
        r#"{"text":"hello","refs":[]}"#
    };
    sqlx::query(
        "INSERT INTO runs (id, thread, kind, status, priority, configuration, prompt_json)
         VALUES (?1, ?2, ?3, 'queued', ?4, ?5, ?6)",
    )
    .bind([id; 16].as_slice())
    .bind(THREAD.as_slice())
    .bind(kind)
    .bind(priority)
    .bind(configuration)
    .bind(prompt_json)
    .execute(db)
    .await
    .is_ok()
}

async fn accepts(db: &mut SqliteConnection, statement: &'static str) -> bool {
    db.execute(statement).await.is_ok()
}

/// Only a recovery continuation runs ahead, at the one higher priority.
#[tokio::test]
async fn priority_is_normal_or_a_recovery_continuation() {
    let mut db = database().await;
    assert!(queue(&mut db, 2, "prompt", 0, None).await);
    assert!(queue(&mut db, 3, "resume", 1, None).await);
    assert!(!queue(&mut db, 4, "prompt", 1, None).await);
    assert!(!queue(&mut db, 5, "resume", 2, None).await);
    assert!(!queue(&mut db, 6, "resume", -1, None).await);
}

/// A configure changes at least one option of the current harness; a switch
/// names the harness it moves to; nothing else carries a configuration.
#[tokio::test]
async fn configuration_runs_carry_a_well_formed_configuration() {
    let mut db = database().await;
    let configure = r#"{"harness":null,"changes":[{"option":"model","value":{"select":"deep"}}]}"#;
    let switch = r#"{"harness":"other","changes":[]}"#;
    assert!(queue(&mut db, 2, "configure", 0, Some(configure)).await);
    assert!(queue(&mut db, 3, "switch", 0, Some(switch)).await);

    for (id, kind, configuration) in [
        (10, "configure", None),
        (11, "configure", Some(r#"{"harness":null,"changes":[]}"#)),
        (12, "configure", Some(r#"{"changes":[{"option":"model"}]}"#)),
        (
            13,
            "configure",
            Some(r#"{"harness":"other","changes":[{}]}"#),
        ),
        (14, "configure", Some("[]")),
        (15, "configure", Some("not json")),
        (16, "switch", None),
        (17, "switch", Some(r#"{"harness":null,"changes":[]}"#)),
        (18, "switch", Some(r#"{"harness":7,"changes":[]}"#)),
        (19, "switch", Some(r#"{"harness":"other"}"#)),
        (20, "prompt", Some(configure)),
        (21, "open", Some(configure)),
    ] {
        assert!(
            !queue(&mut db, id, kind, 0, configuration).await,
            "a {kind} run was accepted with configuration {configuration:?}"
        );
    }
}

/// Every change names a text option and exactly one select or boolean
/// value, in a configure and a switch alike.
#[tokio::test]
async fn configuration_changes_are_well_formed() {
    let mut db = database().await;
    let configure = |change: &str| format!(r#"{{"harness":null,"changes":[{change}]}}"#);
    let switch = |change: &str| format!(r#"{{"harness":"other","changes":[{change}]}}"#);
    let boolean = r#"{"option":"fast","value":{"boolean":false}}"#;
    assert!(queue(&mut db, 2, "configure", 0, Some(&configure(boolean))).await);
    assert!(queue(&mut db, 3, "switch", 0, Some(&switch(boolean))).await);

    for (id, change) in (10..).zip([
        r#"{"option":"model"}"#,
        r#"{"option":7,"value":{"select":"deep"}}"#,
        r#"{"option":"model","value":"deep"}"#,
        r#"{"option":"model","value":{"select":7}}"#,
        r#"{"option":"fast","value":{"boolean":"yes"}}"#,
        r#"{"option":"fast","value":{}}"#,
        r#"{"option":"x","value":{"select":"a","boolean":true}}"#,
        r#""model""#,
    ]) {
        assert!(
            !queue(&mut db, id, "configure", 0, Some(&configure(change))).await,
            "a configure was accepted with change {change}"
        );
        assert!(
            !queue(&mut db, id + 50, "switch", 0, Some(&switch(change))).await,
            "a switch was accepted with change {change}"
        );
    }
}

/// Control work goes from queued straight to its outcome, with no prompt and
/// none of a turn's facts.
#[tokio::test]
async fn control_runs_never_run_a_turn() {
    let mut db = database().await;
    assert!(queue(&mut db, 2, "open", 0, None).await);
    assert!(
        !accepts(
            &mut db,
            "UPDATE runs SET status = 'running' WHERE kind = 'open'"
        )
        .await
    );
    assert!(
        !accepts(
            &mut db,
            "UPDATE runs SET status = 'interrupted' WHERE kind = 'open'"
        )
        .await
    );
    assert!(
        !accepts(
            &mut db,
            r#"UPDATE runs SET prompt_json = '{"text":"hello","refs":[]}' WHERE kind = 'open'"#
        )
        .await
    );
    assert!(
        !accepts(
            &mut db,
            "UPDATE runs SET status = 'failed' WHERE kind = 'open'"
        )
        .await,
        "a failed control run needs its error"
    );
    assert!(
        accepts(
            &mut db,
            "UPDATE runs SET status = 'failed', error = 'no session' WHERE kind = 'open'"
        )
        .await
    );
    assert!(queue(&mut db, 3, "open", 0, None).await);
    assert!(
        accepts(
            &mut db,
            "UPDATE runs SET status = 'completed' WHERE kind = 'open' AND status = 'queued'"
        )
        .await,
        "a completed control run has no end entry"
    );
}

/// A `repo` run names exactly one recognized repository operation.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one table of every invalid repository operation kind is clearer together"
)]
async fn repo_runs_require_a_recognized_operation() {
    let mut db = database().await;
    assert!(repo(&mut db, 2, Some(r#"{"revert":{"revision":"abc"}}"#)).await);
    assert!(
        repo(
            &mut db,
            3,
            Some(r#"{"integrate_dream":{"dream":"drm_00000000-0000-0000-0000-000000000001"}}"#)
        )
        .await
    );

    for (id, repo_op) in [
        (10, None),
        (11, Some("[]")),
        (12, Some("not json")),
        (13, Some(r#""revert""#)),
        (14, Some(r#"{"revert":{}}"#)),
        (15, Some(r#"{"revert":{"revision":7}}"#)),
        (16, Some(r#"{"integrate_dream":{}}"#)),
        (17, Some(r#"{"integrate_dream":{"dream":7}}"#)),
        (18, Some(r#"{"other":{}}"#)),
        (
            19,
            Some(r#"{"revert":{"revision":"a"},"integrate_dream":{"dream":"b"}}"#),
        ),
        (
            32,
            Some(r#"{"revert":{"revision":"HEAD"},"integrate_dream":null}"#),
        ),
        (
            33,
            Some(r#"{"integrate_dream":{"dream":"drm_gggggggg-0000-0000-0000-000000000001"}}"#),
        ),
        (
            34,
            Some(r#"{"integrate_dream":{"dream":"drm_000000000000-0000-0000-0000-0000000001"}}"#),
        ),
        (35, Some(r#"{"revert":{"revision":"HEAD"},"extra":1}"#)),
        (36, Some(r#"{"revert":{"revision":"HEAD","extra":true}}"#)),
        (
            37,
            Some(r#"{"revert":{"revision":"HEAD","revision":"HEAD~"}}"#),
        ),
        (
            38,
            Some(
                r#"{"integrate_dream":{"dream":"drm_00000000-0000-0000-0000-000000000001","dream":"drm_00000000-0000-0000-0000-000000000002"}}"#,
            ),
        ),
    ] {
        assert!(
            !repo(&mut db, id, repo_op).await,
            "a repo run was accepted with repo_op {repo_op:?}"
        );
    }
    assert!(
        !repo_on(
            &mut db,
            20,
            THREAD,
            Some(r#"{"revert":{"revision":"abc"}}"#)
        )
        .await,
        "a repo run ran outside a bot's home"
    );
    assert!(!prompt_with_repo_op(&mut db, 21).await);
    assert!(
        !accepts(
            &mut db,
            r#"UPDATE runs SET repo_op = '{"revert":{"revision":"changed"}}' WHERE id = X'02020202020202020202020202020202'"#
        )
        .await,
        "a queued repo run changed its operation"
    );
}

/// A run cannot move to another thread, and a repo run cannot leave its home.
#[tokio::test]
async fn a_repo_run_keeps_its_thread() {
    let mut db = database().await;
    assert!(repo(&mut db, 2, Some(r#"{"revert":{"revision":"abc"}}"#)).await);
    let moved = sqlx::query("UPDATE runs SET thread = ?2 WHERE id = ?1")
        .bind([2; 16].as_slice())
        .bind(THREAD.as_slice())
        .execute(&mut db)
        .await;
    assert!(
        moved.is_err(),
        "a repo run moved to a thread that is not its bot's home"
    );
}

/// A dream's integration run is a repo run on the same bot's home that
/// integrates that exact dream.
#[tokio::test]
async fn a_dreams_integration_run_is_its_bot_home_repo_run() {
    let mut db = database().await;
    let own = r#"{"integrate_dream":{"dream":"drm_04040404-0404-0404-0404-040404040404"}}"#;
    assert!(repo(&mut db, 2, Some(own)).await);
    assert!(repo(&mut db, 3, Some(r#"{"revert":{"revision":"abc"}}"#)).await);
    assert!(
        repo(
            &mut db,
            5,
            Some(r#"{"integrate_dream":{"dream":"drm_05050505-0505-0505-0505-050505050505"}}"#)
        )
        .await
    );
    sqlx::query(
        "INSERT INTO runs (id, thread, kind, status, prompt_json)
         VALUES (?1, ?2, 'open', 'queued', '{\"text\":\"\",\"refs\":[]}')",
    )
    .bind([4; 16].as_slice())
    .bind(BOT_THREAD.as_slice())
    .execute(&mut db)
    .await
    .expect("insert an open run");
    sqlx::query("INSERT INTO dreams (id, bot, trigger, key) VALUES (?1, 'keeper', 'manual', 'k')")
        .bind([4; 16].as_slice())
        .execute(&mut db)
        .await
        .expect("insert a dream");
    assert!(
        set_integration_run(&mut db, [2; 16]).await,
        "the dream's own home repo integration was rejected"
    );
    assert!(
        !set_integration_run(&mut db, [3; 16]).await,
        "a revert run was accepted as a dream integration"
    );
    assert!(
        !set_integration_run(&mut db, [5; 16]).await,
        "another dream's integration was accepted"
    );
    assert!(
        !set_integration_run(&mut db, [4; 16]).await,
        "an open run was accepted as a dream integration"
    );
    assert!(
        !accepts(
            &mut db,
            "INSERT INTO dreams (id, bot, trigger, key, base, result, state, integration_run)
             VALUES (X'07070707070707070707070707070707', 'keeper', 'manual', 'k2',
                     '0000000000000000000000000000000000000000',
                     '0000000000000000000000000000000000000000',
                     'integrated', X'03030303030303030303030303030303')"
        )
        .await,
        "an inserted dream linked to a revert run"
    );
}

/// Only a bot home may have no harness yet, and only an unused segment may
/// carry that unresolved harness.
#[tokio::test]
async fn only_a_bot_home_may_have_null_harness() {
    let mut db = database().await;
    assert!(
        !accepts(
            &mut db,
            "INSERT INTO threads (id, title, user_title, harness, cwd, updated_at)
             VALUES (X'09090909090909090909090909090909', 'plain', 0, NULL, '/', 0)"
        )
        .await,
        "a non-bot thread was created without a harness"
    );
    assert!(
        accepts(
            &mut db,
            "INSERT INTO threads (id, title, user_title, harness, cwd, updated_at, bot)
             VALUES (X'0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a', 'home', 0, NULL, '/', 0, 'other')"
        )
        .await,
        "a bot home could not start without a configured harness"
    );
    assert!(
        !accepts(
            &mut db,
            "UPDATE segments SET session_id = 'session'
             WHERE thread = X'0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a' AND closed_at IS NULL"
        )
        .await,
        "a segment with a session kept an unresolved harness"
    );
    assert!(
        accepts(
            &mut db,
            "UPDATE segments SET harness = 'echo'
             WHERE thread = X'0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a' AND closed_at IS NULL"
        )
        .await
    );
}

/// A `repo` run claims before its Git operation, but still never carries a
/// turn, delivery, or end entry.
#[tokio::test]
async fn repo_runs_claim_then_settle_without_a_turn() {
    let mut db = database().await;
    assert!(repo(&mut db, 2, Some(r#"{"revert":{"revision":"abc"}}"#)).await);
    assert!(
        !accepts(
            &mut db,
            "UPDATE runs SET status = 'completed' WHERE kind = 'repo' AND status = 'queued'"
        )
        .await,
        "a repo run completed without claiming running"
    );
    assert!(
        accepts(
            &mut db,
            "UPDATE runs SET status = 'running' WHERE kind = 'repo' AND status = 'queued'"
        )
        .await,
        "a repo run could not claim its Git operation"
    );
    for statement in [
        "UPDATE runs SET status = 'interrupted' WHERE id = X'02020202020202020202020202020202'",
        r#"UPDATE runs SET prompt_json = '{"text":"hello","refs":[]}' WHERE kind = 'repo'"#,
        r#"UPDATE runs SET configuration = '{"harness":null,"changes":[{"option":"model","value":{"select":"echo"}}]}' WHERE kind = 'repo'"#,
        "UPDATE runs SET segment = (SELECT id FROM segments LIMIT 1) WHERE kind = 'repo'",
        r#"UPDATE runs SET delivery = '{"message":{"turn":"ent_1","blocks":[],"prompt":{}}}' WHERE kind = 'repo'"#,
        "UPDATE runs SET delivered_message = 'own' WHERE kind = 'repo'",
        r#"UPDATE runs SET checkpoint = '{"committed":{"commit":"abc"}}' WHERE kind = 'repo'"#,
    ] {
        assert!(
            !accepts(&mut db, statement).await,
            "a running repo run accepted: {statement}"
        );
    }
    assert!(
        accepts(
            &mut db,
            "UPDATE runs SET status = 'completed' WHERE kind = 'repo' AND status = 'running'"
        )
        .await
    );
    assert!(
        !accepts(
            &mut db,
            "UPDATE runs SET end_entry = X'09090909090909090909090909090909' WHERE kind = 'repo'"
        )
        .await,
        "a completed repo run has an end entry"
    );
}

/// Points the test dream at run `run`, returning whether the schema accepted
/// it.
async fn set_integration_run(db: &mut SqliteConnection, run: [u8; 16]) -> bool {
    sqlx::query("UPDATE dreams SET integration_run = ?1")
        .bind(run.as_slice())
        .execute(db)
        .await
        .is_ok()
}

/// A run's checkpoint is a recognized commit outcome, recorded only once the
/// run is terminal, and never rewritten afterwards.
#[tokio::test]
async fn a_run_checkpoint_is_terminal_and_recognized() {
    let mut db = database().await;
    assert!(queue(&mut db, 2, "prompt", 0, None).await);
    assert!(
        !set_checkpoint(&mut db, 2, Some(r#"{"committed":{"commit":"abc"}}"#)).await,
        "a queued run acquired a checkpoint"
    );
    for (id, checkpoint) in (2..).zip([
        r#"{"committed":{"commit":"abc"}}"#,
        r#"{"failed":{"error":"no"}}"#,
    ]) {
        if id != 2 {
            assert!(queue(&mut db, id, "prompt", 0, None).await);
        }
        assert!(
            settle_checkpoint(&mut db, id, Some(checkpoint)).await,
            "a valid checkpoint was rejected: {checkpoint}"
        );
        assert!(
            !set_checkpoint(&mut db, id, Some(r#"{"committed":{"commit":"rewritten"}}"#)).await,
            "a terminal checkpoint was rewritten"
        );
        assert!(
            !set_checkpoint(&mut db, id, None).await,
            "a terminal checkpoint was cleared"
        );
    }

    for (id, checkpoint) in (10..).zip([
        "[]",
        "null",
        "42",
        r#""committed""#,
        "not json",
        r#"{"committed":{}}"#,
        r#"{"committed":{"commit":7}}"#,
        r#"{"failed":{}}"#,
        r#"{"failed":{"error":7}}"#,
        r#"{"other":{}}"#,
    ]) {
        assert!(queue(&mut db, id, "prompt", 0, None).await);
        assert!(
            !settle_checkpoint(&mut db, id, Some(checkpoint)).await,
            "an invalid checkpoint was accepted: {checkpoint}"
        );
    }

    insert_run(&mut db, 30, "running", None, None)
        .await
        .expect("insert a running run");
    assert!(
        !set_checkpoint(&mut db, 30, Some(r#"{"committed":{"commit":"abc"}}"#)).await,
        "a running run acquired a checkpoint"
    );
}

/// A prompt run cannot carry a repository operation.
async fn prompt_with_repo_op(db: &mut SqliteConnection, id: u8) -> bool {
    sqlx::query(
        "INSERT INTO runs (id, thread, kind, status, repo_op, prompt_json)
         VALUES (?1, ?2, 'prompt', 'queued', ?3, '{\"text\":\"hello\",\"refs\":[]}')",
    )
    .bind([id; 16].as_slice())
    .bind(BOT_THREAD.as_slice())
    .bind(r#"{"revert":{"revision":"abc"}}"#)
    .execute(db)
    .await
    .is_ok()
}

/// Inserts a queued `repo` run on the bot home, returning whether the schema
/// accepted it.
async fn repo(db: &mut SqliteConnection, id: u8, repo_op: Option<&str>) -> bool {
    repo_on(db, id, BOT_THREAD, repo_op).await
}

/// Inserts a queued `repo` run on `thread`.
async fn repo_on(
    db: &mut SqliteConnection,
    id: u8,
    thread: [u8; 16],
    repo_op: Option<&str>,
) -> bool {
    sqlx::query(
        "INSERT INTO runs (id, thread, kind, status, repo_op, prompt_json)
         VALUES (?1, ?2, 'repo', 'queued', ?3, '{\"text\":\"\",\"refs\":[]}')",
    )
    .bind([id; 16].as_slice())
    .bind(thread.as_slice())
    .bind(repo_op)
    .execute(db)
    .await
    .is_ok()
}

/// Settles run `id` as cancelled with `checkpoint` in one update, as the
/// writer does.
async fn settle_checkpoint(db: &mut SqliteConnection, id: u8, checkpoint: Option<&str>) -> bool {
    sqlx::query(
        "UPDATE runs SET status = 'cancelled', checkpoint = ?2
         WHERE id = ?1 AND status = 'queued'",
    )
    .bind([id; 16].as_slice())
    .bind(checkpoint)
    .execute(db)
    .await
    .is_ok()
}

/// Sets run `id`'s checkpoint, returning whether the schema accepted it.
async fn set_checkpoint(db: &mut SqliteConnection, id: u8, checkpoint: Option<&str>) -> bool {
    sqlx::query("UPDATE runs SET checkpoint = ?2 WHERE id = ?1")
        .bind([id; 16].as_slice())
        .bind(checkpoint)
        .execute(db)
        .await
        .is_ok()
}

/// A run keeps its kind, its configuration, and its place in the queue,
/// however the update names its columns.
#[tokio::test]
async fn queue_order_is_fixed() {
    let mut db = database().await;
    let configure = r#"{"harness":null,"changes":[{"option":"model","value":{"select":"deep"}}]}"#;
    assert!(queue(&mut db, 3, "configure", 0, Some(configure)).await);
    assert!(
        !accepts(
            &mut db,
            r#"UPDATE runs SET configuration = '{"harness":null,"changes":[{"option":"model","value":{"select":"echo"}}]}' WHERE kind = 'configure'"#
        )
        .await,
        "a queued configuration was rewritten"
    );
    assert!(queue(&mut db, 2, "prompt", 0, None).await);
    assert!(!accepts(&mut db, "UPDATE runs SET seq = seq + 100").await);
    assert!(!accepts(&mut db, "UPDATE runs SET priority = 1, kind = 'resume'").await);
    assert!(!accepts(&mut db, "UPDATE runs SET kind = 'message'").await);
    assert!(
        !accepts(&mut db, "UPDATE runs SET rowid = -1 WHERE kind = 'prompt'").await,
        "renumbering through the rowid moved the run in the queue"
    );
    assert!(
        !accepts(
            &mut db,
            "UPDATE runs SET id = X'04040404040404040404040404040404' WHERE kind = 'prompt'"
        )
        .await,
        "a run changed its id"
    );
    assert!(
        accepts(&mut db, "UPDATE runs SET seq = seq, priority = 0").await,
        "rewriting the same order is not a change"
    );
}

/// Inserts a delegated task with `status`, `started`, `request_json`, and
/// `outcome_json`, returning whether the schema accepted it.
#[expect(
    clippy::too_many_arguments,
    reason = "a delegated row's status, started flag, request and outcome are independent fields"
)]
async fn delegate(
    db: &mut SqliteConnection,
    id: u8,
    status: &str,
    started: bool,
    request_json: Option<&str>,
    outcome_json: Option<&str>,
) -> bool {
    sqlx::query(
        "INSERT INTO delegated_runs
         (id, parent, environment, title, child, status, started, request_json, outcome_json)
         VALUES (?1, ?2, 'peer', 'task', ?3, ?4, ?5, ?6, ?7)",
    )
    .bind([id; 16].as_slice())
    .bind(THREAD.as_slice())
    .bind([id.wrapping_add(100); 16].as_slice())
    .bind(status)
    .bind(started)
    .bind(request_json)
    .bind(outcome_json)
    .execute(db)
    .await
    .is_ok()
}

/// A pending task keeps its request and no outcome; a running task keeps
/// neither; a terminal task keeps its outcome and no request.
#[expect(
    clippy::too_many_lines,
    reason = "one test covers every delegated status, request/outcome presence, and terminal flags"
)]
#[tokio::test]
async fn a_delegated_task_keeps_its_request_and_outcome_by_status() {
    let mut db = database().await;
    let spawn = r#"{"kind":"spawn","text":"do it","placement":"unattached","project":null}"#;
    let follow_up = r#"{"kind":"follow_up","text":"do it"}"#;
    let outcome = r#"{"status":"completed","result":"done"}"#;

    assert!(delegate(&mut db, 2, "pending", false, Some(spawn), None).await);
    assert!(delegate(&mut db, 3, "pending", true, Some(follow_up), None).await);
    assert!(!delegate(&mut db, 4, "pending", false, None, None).await);
    assert!(!delegate(&mut db, 5, "pending", false, Some(spawn), Some(outcome)).await);
    assert!(!delegate(&mut db, 6, "pending", true, Some(spawn), None).await);
    assert!(!delegate(&mut db, 7, "pending", false, Some(follow_up), None).await);

    assert!(delegate(&mut db, 8, "running", true, None, None).await);
    assert!(!delegate(&mut db, 9, "running", false, None, None).await);
    assert!(!delegate(&mut db, 10, "running", true, Some(follow_up), None).await);
    assert!(!delegate(&mut db, 11, "running", true, None, Some(outcome)).await);

    for (id, status, started, outcome) in [
        (
            12,
            "completed",
            true,
            r#"{"status":"completed","result":"done"}"#,
        ),
        (13, "failed", true, r#"{"status":"failed","error":"no"}"#),
        (14, "cancelled", true, r#"{"status":"cancelled"}"#),
        (
            15,
            "interrupted",
            true,
            r#"{"status":"interrupted","error":"restarted"}"#,
        ),
    ] {
        assert!(
            delegate(&mut db, id, status, started, None, Some(outcome)).await,
            "{status} keeps its outcome"
        );
        assert!(
            !delegate(&mut db, id + 20, status, started, None, None).await,
            "{status} without an outcome"
        );
        assert!(
            !delegate(
                &mut db,
                id + 40,
                status,
                started,
                Some(follow_up),
                Some(outcome)
            )
            .await,
            "{status} with a request"
        );
    }

    // A task that never started still settles as failed or cancelled.
    assert!(
        delegate(
            &mut db,
            16,
            "failed",
            false,
            None,
            Some(r#"{"status":"failed","error":"no"}"#)
        )
        .await
    );
    assert!(
        delegate(
            &mut db,
            17,
            "cancelled",
            false,
            None,
            Some(r#"{"status":"cancelled"}"#)
        )
        .await
    );
}

/// A pending request names its variant, and the variant matches `started`.
#[expect(
    clippy::too_many_lines,
    reason = "one test covers the spawn and follow-up shapes and their started pairing"
)]
#[tokio::test]
async fn a_pending_delegation_request_matches_started() {
    let mut db = database().await;
    let spawn = r#"{"kind":"spawn","text":"do it","placement":"existing","project":"/p"}"#;
    let follow_up = r#"{"kind":"follow_up","text":"do it"}"#;

    assert!(delegate(&mut db, 2, "pending", false, Some(spawn), None).await);
    assert!(
        delegate(
            &mut db,
            3,
            "pending",
            false,
            Some(r#"{"kind":"spawn","text":"do it","placement":"unattached","project":null}"#),
            None
        )
        .await
    );
    assert!(
        !delegate(
            &mut db,
            4,
            "pending",
            false,
            Some(r#"{"kind":"spawn","text":"do it"}"#),
            None
        )
        .await,
        "a spawn without a placement was accepted"
    );
    assert!(
        !delegate(
            &mut db,
            5,
            "pending",
            false,
            Some(r#"{"kind":"spawn","text":"do it","placement":"existing"}"#),
            None
        )
        .await,
        "a spawn without its project was accepted"
    );
    assert!(
        !delegate(
            &mut db,
            6,
            "pending",
            true,
            Some(r#"{"kind":"follow_up","text":"do it","placement":"unattached"}"#),
            None
        )
        .await,
        "a follow-up with a placement was accepted"
    );
    assert!(
        !delegate(
            &mut db,
            7,
            "pending",
            false,
            Some(r#"{"kind":"follow_up","text":"do it"}"#),
            None
        )
        .await,
        "a follow-up variant was accepted with started = 0"
    );
    assert!(
        !delegate(
            &mut db,
            8,
            "pending",
            false,
            Some(r#"{"kind":"other","text":"do it"}"#),
            None
        )
        .await
    );
    assert!(!delegate(&mut db, 9, "pending", false, Some("not json"), None).await);
    assert!(delegate(&mut db, 10, "pending", true, Some(follow_up), None).await);

    for (id, request) in [
        (
            11,
            r#"{"kind":"spawn","text":"do it","placement":"existing","project":"/p","worktree":"local"}"#,
        ),
        (
            12,
            r#"{"kind":"spawn","text":"do it","placement":"existing","project":"/p","worktree":{"new":{"base":null,"branch":null}}}"#,
        ),
        (
            13,
            r#"{"kind":"spawn","text":"do it","placement":"existing","project":"/p","worktree":{"existing":{"path":"/w"}}}"#,
        ),
    ] {
        assert!(
            delegate(&mut db, id, "pending", false, Some(request), None).await,
            "a valid spawn request was rejected: {request}"
        );
    }

    for (id, request) in [
        (
            20,
            r#"{"kind":"spawn","text":"do it","placement":"unattached","project":42}"#,
        ),
        (
            21,
            r#"{"kind":"spawn","text":"do it","placement":"existing","project":42}"#,
        ),
        (
            22,
            r#"{"kind":"spawn","text":"do it","placement":"existing","project":"/p","worktree":{"existing":{}}}"#,
        ),
        (
            23,
            r#"{"kind":"spawn","text":"do it","placement":"existing","project":"/p","worktree":"elsewhere"}"#,
        ),
        (
            24,
            r#"{"kind":"spawn","text":"do it","placement":"existing","project":"/p","worktree":{"new":{"base":42,"branch":null}}}"#,
        ),
        (
            25,
            r#"{"kind":"spawn","text":"do it","placement":"unattached","project":null,"harness":42}"#,
        ),
    ] {
        assert!(
            !delegate(&mut db, id, "pending", false, Some(request), None).await,
            "an invalid spawn request was accepted: {request}"
        );
    }
}

/// A terminal delegated outcome must be a status-tagged JSON object.
#[tokio::test]
async fn a_terminal_delegation_outcome_matches_its_status() {
    let mut db = database().await;
    assert!(
        delegate(
            &mut db,
            2,
            "completed",
            true,
            None,
            Some(r#"{"status":"completed","result":"done"}"#)
        )
        .await
    );
    assert!(
        delegate(
            &mut db,
            3,
            "failed",
            false,
            None,
            Some(r#"{"status":"failed","error":"no"}"#)
        )
        .await
    );
    assert!(
        delegate(
            &mut db,
            4,
            "cancelled",
            false,
            None,
            Some(r#"{"status":"cancelled"}"#)
        )
        .await
    );

    for (id, outcome) in [
        (10, "null"),
        (11, "[]"),
        (12, "1"),
        (13, "\"x\""),
        (14, "not json"),
        (15, "{}"),
        (16, r#"{"status":"failed","error":"no"}"#),
        (17, r#"{"result":"done","error":null}"#),
    ] {
        assert!(
            !delegate(&mut db, id, "completed", true, None, Some(outcome)).await,
            "a terminal outcome {outcome} was accepted"
        );
    }
}

/// Every prompt column holds valid JSON of the prompt's shape.
#[expect(
    clippy::too_many_lines,
    reason = "one test covers run and draft prompt columns with invalid JSON and invalid shape"
)]
#[tokio::test]
async fn prompt_columns_hold_valid_json() {
    let mut db = database().await;
    assert!(queue(&mut db, 2, "prompt", 0, None).await);
    assert!(
        !accepts(
            &mut db,
            "UPDATE runs SET prompt_json = 'not json' WHERE kind = 'prompt'"
        )
        .await
    );
    assert!(
        !accepts(
            &mut db,
            r"UPDATE runs SET prompt_json = '[]' WHERE kind = 'prompt'"
        )
        .await
    );
    assert!(
        !accepts(
            &mut db,
            r#"UPDATE runs SET prompt_json = '{"text":"hello"}' WHERE kind = 'prompt'"#
        )
        .await,
        "a run prompt without refs was accepted"
    );
    let invalid_run = sqlx::query(
        "INSERT INTO runs (id, thread, kind, status, prompt_json)
         VALUES (?1, ?2, 'prompt', 'queued', 'not json')",
    )
    .bind([30_u8; 16].as_slice())
    .bind(THREAD.as_slice())
    .execute(&mut db)
    .await;
    assert!(invalid_run.is_err(), "an invalid run prompt was accepted");

    sqlx::query(
        "INSERT INTO drafts (id, prompt_json, updated_at)
         VALUES (?1, ?2, 0)",
    )
    .bind(THREAD.as_slice())
    .bind(r#"{"text":"draft","refs":[]}"#)
    .execute(&mut db)
    .await
    .expect("insert a draft");
    assert!(!accepts(&mut db, "UPDATE drafts SET prompt_json = 'not json'").await);
    assert!(
        !accepts(
            &mut db,
            r#"UPDATE drafts SET prompt_json = '{"text":"draft"}'"#
        )
        .await,
        "a draft prompt without refs was accepted"
    );
    sqlx::query("DELETE FROM drafts")
        .execute(&mut db)
        .await
        .expect("delete the draft");
    let invalid_draft = sqlx::query(
        "INSERT INTO drafts (id, prompt_json, updated_at)
         VALUES (?1, 'not json', 0)",
    )
    .bind(THREAD.as_slice())
    .execute(&mut db)
    .await;
    assert!(
        invalid_draft.is_err(),
        "an invalid draft prompt was accepted"
    );
}

/// Inserts a pending request on the first run of `thread` with `body_json`,
/// returning whether the schema accepted it.
async fn queue_request(db: &mut SqliteConnection, id: u8, body_json: &str) -> bool {
    sqlx::query(
        "INSERT INTO run_requests (id, thread, run, created_at, body_json, state_kind)
         VALUES (?1, ?2, ?3, 0, ?4, 'pending')",
    )
    .bind([id; 16].as_slice())
    .bind(THREAD.as_slice())
    .bind([2_u8; 16].as_slice())
    .bind(body_json)
    .execute(db)
    .await
    .is_ok()
}

/// Sets request `id`'s settled state columns, returning whether the schema
/// accepted it.
async fn set_request_state(
    db: &mut SqliteConnection,
    id: u8,
    state_kind: &str,
    settled_at: Option<i64>,
    outcome_json: Option<&str>,
) -> bool {
    sqlx::query(
        "UPDATE run_requests
            SET state_kind = ?2, settled_at = ?3, outcome_json = ?4
          WHERE id = ?1",
    )
    .bind([id; 16].as_slice())
    .bind(state_kind)
    .bind(settled_at)
    .bind(outcome_json)
    .execute(db)
    .await
    .is_ok()
}

/// A request body names one well-formed question or url variant.
#[tokio::test]
async fn request_body_json_matches_its_variant() {
    let mut db = database().await;
    assert!(queue(&mut db, 2, "prompt", 0, None).await);
    assert!(
        queue_request(
            &mut db,
            20,
            r#"{"question":{"message":"hello","fields":[]}}"#
        )
        .await
    );
    assert!(
        queue_request(
            &mut db,
            21,
            r#"{"url":{"message":"hello","url":"https://example.com","elicitation_id":"e"}}"#
        )
        .await
    );

    for (id, body) in [
        (30, "not json"),
        (31, "{}"),
        (32, r#"{"question":{"message":"hello"}}"#),
        (33, r#"{"question":{"message":7,"fields":[]}}"#),
        (
            34,
            r#"{"url":{"message":"hello","url":"https://example.com"}}"#,
        ),
        (
            35,
            r#"{"url":{"message":"hello","url":7,"elicitation_id":"e"}}"#,
        ),
        (
            36,
            r#"{"question":{"message":"hello","fields":[]},"url":{"message":"hello","url":"https://example.com","elicitation_id":"e"}}"#,
        ),
        (37, "[]"),
    ] {
        assert!(
            !queue_request(&mut db, id, body).await,
            "a malformed request body was accepted: {body}"
        );
    }
}

/// A settled request's outcome matches its state, and a pending request has
/// no outcome.
#[expect(
    clippy::too_many_lines,
    reason = "one test covers answered/withdrawn outcome shapes and state-kind mismatches"
)]
#[tokio::test]
async fn request_outcome_json_matches_state_kind() {
    let mut db = database().await;
    assert!(queue(&mut db, 2, "prompt", 0, None).await);
    assert!(
        queue_request(
            &mut db,
            20,
            r#"{"question":{"message":"hello","fields":[]}}"#
        )
        .await
    );
    assert!(
        queue_request(
            &mut db,
            21,
            r#"{"question":{"message":"hello","fields":[]}}"#
        )
        .await
    );
    let answered = r#"{"answered":{"by":"user","answer":"decline"}}"#;
    let withdrawn = r#"{"withdrawn":{"reason":"harness"}}"#;

    assert!(!set_request_state(&mut db, 20, "pending", None, Some(answered)).await);
    assert!(!set_request_state(&mut db, 20, "answered", Some(1), None).await);
    assert!(!set_request_state(&mut db, 20, "answered", Some(1), Some("null")).await);
    assert!(!set_request_state(&mut db, 20, "answered", Some(1), Some("{}")).await);
    assert!(!set_request_state(&mut db, 20, "answered", Some(1), Some(withdrawn)).await);
    assert!(!set_request_state(&mut db, 20, "withdrawn", Some(1), Some(answered)).await);
    assert!(!set_request_state(&mut db, 20, "answered", Some(1), Some("not json")).await);

    for invalid in [
        r#"{"answered":{}}"#,
        r#"{"answered":{"by":"agent","answer":"decline"}}"#,
        r#"{"answered":{"by":"user","answer":{}}}"#,
        r#"{"answered":{"by":"user","answer":{"accept":{}}}}"#,
    ] {
        assert!(
            !set_request_state(&mut db, 20, "answered", Some(1), Some(invalid)).await,
            "an invalid answered outcome was accepted: {invalid}"
        );
    }
    for invalid in [
        r#"{"withdrawn":{}}"#,
        r#"{"withdrawn":{"reason":"oops"}}"#,
        r#"{"withdrawn":{"reason":42}}"#,
        r#"{"withdrawn":"harness"}"#,
    ] {
        assert!(
            !set_request_state(&mut db, 20, "withdrawn", Some(1), Some(invalid)).await,
            "an invalid withdrawn outcome was accepted: {invalid}"
        );
    }

    assert!(set_request_state(&mut db, 20, "answered", Some(1), Some(answered)).await);
    assert!(set_request_state(&mut db, 21, "withdrawn", Some(1), Some(withdrawn)).await);
    assert!(
        queue_request(
            &mut db,
            22,
            r#"{"question":{"message":"hello","fields":[]}}"#
        )
        .await
    );
    assert!(
        set_request_state(
            &mut db,
            22,
            "answered",
            Some(1),
            Some(
                r#"{"answered":{"by":{"agent":"thr_00000000-0000-0000-0000-000000000001"},"answer":{"accept":{"fields":{}}}}}"#
            )
        )
        .await
    );
}

/// A settled request keeps its outcome: an answered request only moves to
/// withdrawn, and a withdrawn request is final.
#[tokio::test]
async fn a_settled_request_keeps_its_outcome() {
    let mut db = database().await;
    assert!(queue(&mut db, 2, "prompt", 0, None).await);
    assert!(
        queue_request(
            &mut db,
            20,
            r#"{"question":{"message":"hello","fields":[]}}"#
        )
        .await
    );
    let answered = r#"{"answered":{"by":"user","answer":"decline"}}"#;
    let withdrawn = r#"{"withdrawn":{"reason":"harness"}}"#;
    assert!(set_request_state(&mut db, 20, "answered", Some(1), Some(answered)).await);

    assert!(
        !set_request_state(&mut db, 20, "answered", Some(2), Some(answered)).await,
        "an answered request changed its settled_at"
    );
    assert!(
        !set_request_state(&mut db, 20, "answered", Some(1), Some(answered)).await,
        "an answered request rewrote its outcome_json"
    );
    assert!(
        !set_request_state(&mut db, 20, "pending", None, None).await,
        "an answered request returned to pending"
    );

    assert!(
        set_request_state(&mut db, 20, "withdrawn", Some(2), Some(withdrawn)).await,
        "an answered request could not be withdrawn"
    );
    assert!(
        !set_request_state(&mut db, 20, "withdrawn", Some(3), Some(withdrawn)).await,
        "a withdrawn request changed its settled_at"
    );
    assert!(
        !set_request_state(
            &mut db,
            20,
            "withdrawn",
            Some(2),
            Some(r#"{"withdrawn":{"reason":"cancelled"}}"#)
        )
        .await,
        "a withdrawn request rewrote its outcome_json"
    );
    assert!(
        !set_request_state(&mut db, 20, "pending", None, None).await,
        "a withdrawn request returned to pending"
    );
}

const OTHER_THREAD: [u8; 16] = [9; 16];
const PROMPT_ENTRY: [u8; 16] = [5; 16];
const DELIVERY: &str = r#"{"message":{"turn":"ent_1","blocks":[{"type":"text","text":"hello"}],"prompt":{},"bot":null},"replay":null}"#;

/// The open segment of `thread`.
async fn open_segment(db: &mut SqliteConnection, thread: [u8; 16]) -> Vec<u8> {
    sqlx::query_scalar("SELECT id FROM segments WHERE thread = ?1 AND closed_at IS NULL")
        .bind(thread.as_slice())
        .fetch_one(db)
        .await
        .expect("a thread opens with a segment")
}

/// Claims queued run `id` into `segment` with `delivery`, returning whether
/// the schema accepted it.
async fn claim(db: &mut SqliteConnection, id: u8, segment: Option<&[u8]>, delivery: &str) -> bool {
    sqlx::query(
        "UPDATE runs
            SET status = 'running', prompt_entry = ?3, segment = ?2, delivery = ?4
          WHERE id = ?1",
    )
    .bind([id; 16].as_slice())
    .bind(segment)
    .bind(PROMPT_ENTRY.as_slice())
    .bind(delivery)
    .execute(db)
    .await
    .is_ok()
}

/// Sets run `id`'s segment to `segment`, returning whether the schema
/// accepted it.
async fn set_segment(db: &mut SqliteConnection, id: u8, segment: Option<&[u8]>) -> bool {
    sqlx::query("UPDATE runs SET segment = ?2 WHERE id = ?1")
        .bind([id; 16].as_slice())
        .bind(segment)
        .execute(db)
        .await
        .is_ok()
}

/// Sets run `id`'s delivery to `text`, returning whether the schema
/// accepted it.
async fn set_delivery(db: &mut SqliteConnection, id: u8, text: &str) -> bool {
    sqlx::query("UPDATE runs SET delivery = ?2 WHERE id = ?1")
        .bind([id; 16].as_slice())
        .bind(text)
        .execute(db)
        .await
        .is_ok()
}

/// Clears run `id`'s delivery, returning whether the schema accepted it.
async fn clear_delivery(db: &mut SqliteConnection, id: u8) -> bool {
    sqlx::query("UPDATE runs SET delivery = NULL WHERE id = ?1")
        .bind([id; 16].as_slice())
        .execute(db)
        .await
        .is_ok()
}

/// A run is bound only to a segment of its own thread, and once bound it
/// keeps that segment even when the thread opens another: a same-thread
/// segment switch is blocked by its trigger rather than by the foreign key.
#[tokio::test]
async fn a_run_is_bound_once_to_a_segment_of_its_own_thread() {
    let mut db = database().await;
    sqlx::query(
        "INSERT INTO threads (id, title, user_title, harness, cwd, updated_at)
         VALUES (?1, 'other', 0, 'echo', '/', 0)",
    )
    .bind(OTHER_THREAD.as_slice())
    .execute(&mut db)
    .await
    .expect("insert another thread");
    let own = open_segment(&mut db, THREAD).await;
    let others = open_segment(&mut db, OTHER_THREAD).await;
    assert!(queue(&mut db, 2, "prompt", 0, None).await);

    assert!(
        !claim(&mut db, 2, Some(&others), DELIVERY).await,
        "a run was bound to another thread's segment"
    );
    assert!(claim(&mut db, 2, Some(&own), DELIVERY).await);
    assert!(set_segment(&mut db, 2, Some(&own)).await);

    // Settle the run, then open a second segment of the same thread.
    assert!(
        accepts(
            &mut db,
            "UPDATE runs SET status = 'interrupted' WHERE id = X'02020202020202020202020202020202'"
        )
        .await
    );
    let second = [7_u8; 16];
    sqlx::query(
        "INSERT INTO segments (id, thread, harness, cwd, opened_at, closed_at)
         VALUES (?1, ?2, 'echo', '/', 0, 1)",
    )
    .bind(second.as_slice())
    .bind(THREAD.as_slice())
    .execute(&mut db)
    .await
    .expect("insert a second segment of the same thread");
    let error = sqlx::query("UPDATE runs SET segment = ?2 WHERE id = ?1")
        .bind([2_u8; 16].as_slice())
        .bind(second.as_slice())
        .execute(&mut db)
        .await
        .expect_err("a bound run moved to another segment of its own thread");
    assert!(
        error.to_string().contains("keeps the segment"),
        "the same-thread switch was rejected by something other than the segment trigger: {error}"
    );
    assert!(
        !set_segment(&mut db, 2, None).await,
        "a bound run was unbound"
    );
}

/// A segment cannot close while a run still executes in it; once the run
/// settles, closing is allowed.
#[tokio::test]
async fn a_segment_cannot_close_while_it_owns_a_running_run() {
    let mut db = database().await;
    assert!(queue(&mut db, 2, "prompt", 0, None).await);
    let segment = open_segment(&mut db, THREAD).await;
    assert!(claim(&mut db, 2, Some(&segment), DELIVERY).await);

    let error = sqlx::query("UPDATE segments SET closed_at = 1 WHERE id = ?1")
        .bind(segment.as_slice())
        .execute(&mut db)
        .await
        .expect_err("a segment closed with a running run");
    assert!(
        error.to_string().contains("running"),
        "unexpected segment close error: {error}"
    );
    assert!(
        accepts(
            &mut db,
            "UPDATE runs SET status = 'interrupted' WHERE id = X'02020202020202020202020202020202'"
        )
        .await
    );
    assert!(
        sqlx::query("UPDATE segments SET closed_at = 1 WHERE id = ?1")
            .bind(segment.as_slice())
            .execute(&mut db)
            .await
            .is_ok(),
        "a segment could not close after its run settled"
    );
}

/// What a run sent is frozen once set: a retry replays it, and no update may
/// change or clear it. A delivery is required on a bound prompt run, set
/// only while running, and its JSON must hold a message with a turn and
/// blocks or prompt.
#[expect(
    clippy::too_many_lines,
    reason = "one sequence proves queued, malformed, frozen, cleared, and post-terminal deliveries all reject or stick"
)]
#[tokio::test]
async fn a_run_keeps_the_delivery_it_was_sent() {
    let mut db = database().await;
    assert!(queue(&mut db, 2, "prompt", 0, None).await);
    let segment = open_segment(&mut db, THREAD).await;

    assert!(
        !set_delivery(&mut db, 2, DELIVERY).await,
        "a queued run held a delivery"
    );
    assert!(
        !accepts(
            &mut db,
            "UPDATE runs SET status = 'running' WHERE id = X'02020202020202020202020202020202'"
        )
        .await,
        "a running prompt run had no entry, segment, or delivery"
    );
    assert!(
        !claim(&mut db, 2, Some(&segment), r#"{"message":{}}"#).await,
        "a delivery without a turn was frozen"
    );
    assert!(
        !claim(&mut db, 2, Some(&segment), "[]").await,
        "a delivery that is not an object was frozen"
    );
    assert!(
        !claim(&mut db, 2, Some(&segment), r#"{"replay":null}"#).await,
        "a delivery without its message was frozen"
    );
    assert!(
        !claim(
            &mut db,
            2,
            Some(&segment),
            r#"{"message":{"turn":"x","prompt":{}}}"#
        )
        .await,
        "a delivery without its frozen blocks was frozen"
    );
    assert!(
        claim(&mut db, 2, Some(&segment), DELIVERY).await,
        "a delivery was not frozen"
    );
    assert!(
        set_delivery(&mut db, 2, DELIVERY).await,
        "writing the same delivery again changes nothing"
    );
    let changed = DELIVERY.replace("hello", "changed");
    assert!(
        !set_delivery(&mut db, 2, &changed).await,
        "a frozen delivery was changed"
    );
    assert!(
        !clear_delivery(&mut db, 2).await,
        "a frozen delivery was cleared"
    );
    assert!(
        accepts(
            &mut db,
            "UPDATE runs SET status = 'interrupted' WHERE id = X'02020202020202020202020202020202'"
        )
        .await,
        "a run with a delivery could not settle"
    );
    let kept: Vec<u8> = sqlx::query_scalar("SELECT CAST(delivery AS BLOB) FROM runs WHERE id = ?")
        .bind([2_u8; 16].as_slice())
        .fetch_one(&mut db)
        .await
        .expect("read the delivery");
    assert_eq!(kept, DELIVERY.as_bytes());

    // A terminal run cannot acquire its first delivery.
    assert!(queue(&mut db, 3, "prompt", 0, None).await);
    assert!(
        accepts(&mut db, "UPDATE runs SET status = 'failed', error = 'no' WHERE id = X'03030303030303030303030303030303'").await
    );
    assert!(
        !set_delivery(&mut db, 3, DELIVERY).await,
        "a terminal run froze its delivery outside running"
    );
}

/// Control work never sends a prompt, so it never holds a delivery.
#[tokio::test]
async fn control_runs_send_nothing() {
    let mut db = database().await;
    assert!(queue(&mut db, 2, "open", 0, None).await);
    let segment = open_segment(&mut db, THREAD).await;
    assert!(!set_segment(&mut db, 2, Some(&segment)).await);
    assert!(
        !accepts(&mut db, "UPDATE runs SET delivery = '{\"message\":{}}'").await,
        "a control run held a delivery"
    );
}

/// Session payloads and additional directories must be valid JSON of their
/// root type.
#[tokio::test]
async fn session_json_columns_require_valid_json() {
    let mut db = database().await;
    for (valid, invalid) in [
        (
            "UPDATE segments SET observed_json = '{}'",
            [
                "UPDATE segments SET observed_json = 'not json'",
                "UPDATE segments SET observed_json = 'null'",
                "UPDATE segments SET observed_json = '123'",
                "UPDATE segments SET observed_json = '[]'",
            ],
        ),
        (
            "UPDATE threads SET desired_json = '{}'",
            [
                "UPDATE threads SET desired_json = 'not json'",
                "UPDATE threads SET desired_json = 'null'",
                "UPDATE threads SET desired_json = '123'",
                "UPDATE threads SET desired_json = '[]'",
            ],
        ),
        (
            "UPDATE threads SET additional_directories_json = '[]'",
            [
                "UPDATE threads SET additional_directories_json = 'not json'",
                "UPDATE threads SET additional_directories_json = 'null'",
                "UPDATE threads SET additional_directories_json = '123'",
                "UPDATE threads SET additional_directories_json = '{}'",
            ],
        ),
    ] {
        for statement in invalid {
            let error = sqlx::query(statement)
                .execute(&mut db)
                .await
                .expect_err("invalid JSON was accepted");
            assert!(
                error.to_string().contains("CHECK"),
                "{statement} rejected invalid JSON for another reason: {error}"
            );
        }
        sqlx::query(valid)
            .execute(&mut db)
            .await
            .expect("valid JSON was rejected");
    }
}

/// Inserts a prompt run of `status` as `id` on [`THREAD`], bound to its open
/// segment when running, returning the schema's error if it rejects the row.
async fn insert_run(
    db: &mut SqliteConnection,
    id: u8,
    status: &str,
    end_entry: Option<&[u8]>,
    error: Option<&str>,
) -> Result<(), sqlx::Error> {
    let running = status == "running";
    let segment = if running {
        Some(open_segment(db, THREAD).await)
    } else {
        None
    };
    sqlx::query(
        "INSERT INTO runs
         (id, thread, kind, status, prompt_json, end_entry, error, prompt_entry, segment,
          delivery)
         VALUES (?1, ?2, 'prompt', ?3, '{\"text\":\"hello\",\"refs\":[]}', ?4, ?5, ?6, ?7, ?8)",
    )
    .bind([id; 16].as_slice())
    .bind(THREAD.as_slice())
    .bind(status)
    .bind(end_entry)
    .bind(error)
    .bind(running.then_some(PROMPT_ENTRY.as_slice()))
    .bind(segment)
    .bind(running.then_some(DELIVERY))
    .execute(db)
    .await
    .map(drop)
}

/// A terminal run keeps its status.
#[tokio::test]
async fn a_terminal_run_keeps_its_status() {
    let mut db = database().await;
    insert_run(&mut db, 2, "completed", Some(&[9; 16]), None)
        .await
        .expect("insert a completed run");
    for status in ["queued", "running", "cancelled", "interrupted"] {
        let error = sqlx::query("UPDATE runs SET status = ?2, end_entry = NULL WHERE id = ?1")
            .bind([2_u8; 16].as_slice())
            .bind(status)
            .execute(&mut db)
            .await
            .expect_err("a terminal run cannot change its status");
        assert!(error.to_string().contains("terminal"), "{status}: {error}");
    }
}

/// A request names a run of its own thread.
#[tokio::test]
async fn a_request_names_a_run_of_its_own_thread() {
    let mut db = database().await;
    insert_run(&mut db, 7, "running", None, None)
        .await
        .expect("insert a run");
    sqlx::query(
        "INSERT INTO threads (id, title, user_title, harness, cwd, updated_at)
         VALUES (?1, 'other', 0, 'echo', '/', 0)",
    )
    .bind(OTHER_THREAD.as_slice())
    .execute(&mut db)
    .await
    .expect("insert another thread");
    let error = sqlx::query(
        "INSERT INTO run_requests (id, thread, run, created_at, body_json, state_kind)
         VALUES (?1, ?2, ?3, 0, '{\"question\":{\"message\":\"q\",\"fields\":[]}}', 'pending')",
    )
    .bind([10_u8; 16].as_slice())
    .bind(OTHER_THREAD.as_slice())
    .bind([7_u8; 16].as_slice())
    .execute(&mut db)
    .await
    .expect_err("a request in another thread's run is rejected");
    assert!(error.to_string().contains("FOREIGN KEY"), "{error}");
}

/// A completed run has an end entry and a failed run an error.
#[tokio::test]
async fn terminal_statuses_have_their_required_outcome() {
    let mut db = database().await;
    let error = insert_run(&mut db, 3, "completed", None, None)
        .await
        .expect_err("completed needs an end entry");
    assert!(error.to_string().contains("CHECK"), "{error}");
    let error = insert_run(&mut db, 4, "failed", None, None)
        .await
        .expect_err("failed needs an error");
    assert!(error.to_string().contains("CHECK"), "{error}");
}

/// A thread runs at most one run at a time.
#[tokio::test]
async fn a_thread_has_at_most_one_running_run() {
    let mut db = database().await;
    insert_run(&mut db, 5, "running", None, None)
        .await
        .expect("insert the first running run");
    let error = insert_run(&mut db, 6, "running", None, None)
        .await
        .expect_err("a second running run is rejected");
    assert!(error.to_string().contains("UNIQUE"), "{error}");
}

/// A `flush` run is a prompt turn: queued with its prompt, and running only
/// while bound to an open segment with its frozen delivery.
#[tokio::test]
async fn flush_runs_are_prompt_turns() {
    let mut db = database().await;
    assert!(
        queue(&mut db, 2, "flush", 0, None).await,
        "a queued flush run was rejected"
    );
    let segment = open_segment(&mut db, THREAD).await;
    assert!(
        !claim(&mut db, 2, None, DELIVERY).await,
        "a running flush without its segment and delivery was accepted"
    );
    assert!(
        claim(&mut db, 2, Some(&segment), DELIVERY).await,
        "a bound running flush run was rejected"
    );
    assert!(
        queue(&mut db, 3, "compact", 0, None).await,
        "a queued compact run was rejected"
    );
}

/// A flush recovery continuation retries only an interrupted flush, while a
/// resume may still retry one.
#[tokio::test]
async fn flush_recovery_continuations_retry_interrupted_flushes() {
    let mut db = database().await;
    assert!(queue(&mut db, 2, "flush", 0, None).await);
    assert!(
        accepts(
            &mut db,
            "UPDATE runs SET status = 'interrupted'
             WHERE id = X'02020202020202020202020202020202'"
        )
        .await
    );
    assert!(queue(&mut db, 3, "prompt", 0, None).await);
    assert!(
        accepts(
            &mut db,
            "UPDATE runs SET status = 'interrupted'
             WHERE id = X'03030303030303030303030303030303'"
        )
        .await
    );
    assert!(
        accepts(
            &mut db,
            r#"INSERT INTO runs (id, thread, kind, status, priority, retries, prompt_json)
               VALUES (X'04040404040404040404040404040404',
                       X'01010101010101010101010101010101', 'flush', 'queued', 1,
                       X'02020202020202020202020202020202',
                       '{"text":"Continue from where you left off.","refs":[]}')"#
        )
        .await,
        "a flush continuation could not retry an interrupted flush"
    );
    assert!(
        !accepts(
            &mut db,
            r#"INSERT INTO runs (id, thread, kind, status, priority, retries, prompt_json)
               VALUES (X'05050505050505050505050505050505',
                       X'01010101010101010101010101010101', 'flush', 'queued', 1,
                       X'03030303030303030303030303030303',
                       '{"text":"Continue from where you left off.","refs":[]}')"#
        )
        .await,
        "a flush continuation retried a non-flush prompt"
    );
}

/// Inserts a queued run `id` of `kind` on `thread`, returning whether the
/// schema accepted it.
async fn run_on(db: &mut SqliteConnection, id: u8, thread: [u8; 16], kind: &str) -> bool {
    sqlx::query(
        "INSERT INTO runs (id, thread, kind, status, prompt_json)
         VALUES (?1, ?2, ?3, 'queued', '{\"text\":\"hello\",\"refs\":[]}')",
    )
    .bind([id; 16].as_slice())
    .bind(thread.as_slice())
    .bind(kind)
    .execute(db)
    .await
    .is_ok()
}

/// Inserts a firing row, returning whether the schema accepted it.
#[expect(
    clippy::too_many_arguments,
    reason = "a firing row names its bot, source, name, occurrence, kind, and optional run"
)]
async fn firing(
    db: &mut SqliteConnection,
    bot: &str,
    source: &str,
    name: &str,
    scheduled: i64,
    kind: &str,
    run: Option<[u8; 16]>,
) -> bool {
    sqlx::query(
        "INSERT INTO schedule_firings (bot, source, name, scheduled, kind, run)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )
    .bind(bot)
    .bind(source)
    .bind(name)
    .bind(scheduled)
    .bind(kind)
    .bind(run.map(|id| id.to_vec()))
    .execute(db)
    .await
    .is_ok()
}

/// Schedule firings are anchored or fire a schedule run on the bot's home or
/// an isolated child thread, namespaced by source.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one table of every firing shape reads clearer together"
)]
async fn schedule_firings_anchor_or_fire_on_the_bots_threads() {
    let mut db = database().await;
    assert!(run_on(&mut db, 20, BOT_THREAD, "schedule").await);
    assert!(run_on(&mut db, 22, BOT_THREAD, "prompt").await);
    assert!(run_on(&mut db, 23, THREAD, "schedule").await);
    sqlx::query(
        "INSERT INTO threads (id, title, user_title, harness, cwd, parent, updated_at)
         VALUES (?1, 'isolated', 0, 'echo', '/', ?2, 0)",
    )
    .bind([10_u8; 16].as_slice())
    .bind(BOT_THREAD.as_slice())
    .execute(&mut db)
    .await
    .expect("insert an isolated schedule thread");
    assert!(run_on(&mut db, 21, [10; 16], "schedule").await);
    assert!(run_on(&mut db, 25, [10; 16], "schedule").await);
    sqlx::query(
        "INSERT INTO threads (id, title, user_title, harness, cwd, updated_at, bot)
         VALUES (?1, 'other', 0, 'echo', '/', 0, 'other')",
    )
    .bind([11_u8; 16].as_slice())
    .execute(&mut db)
    .await
    .expect("insert another bot home");
    assert!(run_on(&mut db, 24, [11; 16], "schedule").await);

    assert!(
        firing(&mut db, "keeper", "config", "tick", 1, "anchored", None).await,
        "a fresh schedule could not anchor"
    );
    assert!(
        firing(
            &mut db,
            "keeper",
            "config",
            "tick",
            2,
            "fired",
            Some([20; 16])
        )
        .await,
        "a home schedule run was not accepted as a firing"
    );
    assert!(
        firing(
            &mut db,
            "keeper",
            "repo",
            "tick",
            2,
            "fired",
            Some([25; 16])
        )
        .await,
        "an isolated schedule run with the same name under another source was rejected"
    );
    assert!(
        firing(
            &mut db,
            "keeper",
            "config",
            "tick",
            3,
            "fired",
            Some([21; 16])
        )
        .await,
        "an isolated child schedule run was rejected"
    );
    assert!(
        !firing(&mut db, "keeper", "config", "tick", 1, "anchored", None).await,
        "a duplicate firing was accepted"
    );
    assert!(
        !firing(
            &mut db,
            "keeper",
            "config",
            "tick",
            4,
            "anchored",
            Some([20; 16])
        )
        .await,
        "an anchored firing with a run was accepted"
    );
    assert!(
        !firing(&mut db, "keeper", "config", "tick", 5, "fired", None).await,
        "a fired row without a run was accepted"
    );
    assert!(
        !firing(
            &mut db,
            "keeper",
            "config",
            "tick",
            6,
            "fired",
            Some([22; 16])
        )
        .await,
        "a non-schedule run was accepted as a schedule firing"
    );
    assert!(
        !firing(
            &mut db,
            "keeper",
            "config",
            "tick",
            7,
            "fired",
            Some([23; 16])
        )
        .await,
        "a schedule run on an unrelated thread was accepted"
    );
    assert!(
        !firing(
            &mut db,
            "keeper",
            "config",
            "tick",
            8,
            "fired",
            Some([24; 16])
        )
        .await,
        "another bot's schedule run was accepted"
    );
    assert!(
        !accepts(
            &mut db,
            "UPDATE schedule_firings SET kind = 'fired', run = X'14141414141414141414141414141414'
             WHERE bot = 'keeper' AND source = 'config' AND name = 'tick' AND scheduled = 1"
        )
        .await,
        "an anchored firing was updated"
    );
}

/// Inserts reminder `id` with `origin_json`, returning whether the schema
/// accepted it.
async fn reminder(db: &mut SqliteConnection, id: u8, origin: Option<&str>) -> bool {
    sqlx::query(
        "INSERT INTO reminders (id, bot, due, text, origin_json)
         VALUES (?1, 'keeper', 0, 'hello', ?2)",
    )
    .bind([id; 16].as_slice())
    .bind(origin)
    .execute(db)
    .await
    .is_ok()
}

/// A reminder's origin is a JSON object or absent, immutable once stored.
#[tokio::test]
async fn reminders_origin_json_must_be_an_object() {
    let mut db = database().await;
    assert!(
        reminder(&mut db, 2, None).await,
        "a reminder without an origin was rejected"
    );
    assert!(
        reminder(
            &mut db,
            3,
            Some(r#"{"kind":"discord","bot":"keeper","message":"123"}"#)
        )
        .await,
        "a reminder with a Discord origin object was rejected"
    );
    assert!(
        !reminder(&mut db, 4, Some("not json")).await,
        "a malformed origin JSON was accepted"
    );
    assert!(
        !reminder(&mut db, 5, Some("[]")).await,
        "an array origin was accepted"
    );
    assert!(
        !reminder(&mut db, 6, Some(r#""text""#)).await,
        "a scalar origin was accepted"
    );
    assert!(
        !accepts(
            &mut db,
            "UPDATE reminders SET origin_json = '{\"kind\":\"discord\",\"bot\":\"keeper\",\"message\":\"9\"}'
             WHERE id = X'03030303030303030303030303030303'"
        )
        .await,
        "a reminder's origin changed after it was set"
    );
}

/// Inserts a Discord destination for `run` of `keeper`'s `m1`, returning
/// whether the schema accepted it.
async fn destination(db: &mut SqliteConnection, run: [u8; 16]) -> bool {
    sqlx::query("INSERT INTO discord_destinations (run, bot, message) VALUES (?1, 'keeper', 'm1')")
        .bind(run.as_slice())
        .execute(db)
        .await
        .is_ok()
}

/// Inserts an answer outbox part for `run`, returning whether the schema
/// accepted it.
async fn outbox_answer(
    db: &mut SqliteConnection,
    id: u8,
    run: [u8; 16],
    part: i64,
    entry: Option<&[u8]>,
) -> bool {
    sqlx::query(
        "INSERT INTO discord_outbox (id, bot, answers, part, channel, text, run, entry, kind)
         VALUES (?1, 'keeper', 'm1', ?2, 'c1', 'hi', ?3, ?4, 'answer')",
    )
    .bind([id; 16].as_slice())
    .bind(part)
    .bind(run.as_slice())
    .bind(entry)
    .execute(db)
    .await
    .is_ok()
}

/// An outbox answer is unique per run and part even when its entry is NULL.
#[tokio::test]
async fn discord_outbox_answers_deduplicate_without_an_entry() {
    let mut db = database().await;
    sqlx::query(
        "INSERT INTO discord_messages (bot, message, channel) VALUES ('keeper', 'm1', 'c1')",
    )
    .execute(&mut db)
    .await
    .expect("insert a received message");
    assert!(
        outbox_answer(&mut db, 2, [20; 16], 0, None).await,
        "an answer with no entry was rejected"
    );
    assert!(
        !outbox_answer(&mut db, 3, [20; 16], 0, None).await,
        "a duplicate answer with a NULL entry was accepted"
    );
    assert!(
        outbox_answer(&mut db, 4, [21; 16], 0, None).await,
        "another run's answer with the same part was rejected"
    );
}

/// A reminder's run and a message's continuation may carry a Discord
/// destination; a flush run never can.
#[tokio::test]
async fn discord_destinations_serve_messages_continuations_and_reminders() {
    let mut db = database().await;
    sqlx::query(
        "INSERT INTO discord_messages (bot, message, channel) VALUES ('keeper', 'm1', 'c1')",
    )
    .execute(&mut db)
    .await
    .expect("insert a received message");
    assert!(run_on(&mut db, 20, BOT_THREAD, "reminder").await);
    assert!(run_on(&mut db, 21, BOT_THREAD, "flush").await);
    assert!(
        destination(&mut db, [20; 16]).await,
        "a reminder run could not answer its origin"
    );
    assert!(
        !destination(&mut db, [21; 16]).await,
        "a flush run accepted a Discord destination"
    );
}
