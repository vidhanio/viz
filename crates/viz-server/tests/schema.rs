//! Invariants the migrated schema itself enforces, checked against a fresh
//! in-memory database with raw SQL: what no code path may write.

use sqlx::{Connection, Executor, SqliteConnection};

const THREAD: [u8; 16] = [1; 16];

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
    sqlx::query(
        "INSERT INTO runs (id, thread, kind, status, priority, configuration, prompt_text)
         VALUES (?1, ?2, ?3, 'queued', ?4, ?5, ?6)",
    )
    .bind([id; 16].as_slice())
    .bind(THREAD.as_slice())
    .bind(kind)
    .bind(priority)
    .bind(configuration)
    .bind(if configuration.is_some() || kind == "open" {
        ""
    } else {
        "hello"
    })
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
            "UPDATE runs SET prompt_text = 'hello' WHERE kind = 'open'"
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

/// The child a pending delegated task goes to.
#[derive(Clone, Copy)]
enum Child {
    /// One its launch creates, placed as the task says.
    New,
    /// One already started, which the task follows up on.
    Started,
}

/// Inserts a pending delegated task for `child` placed so, returning whether
/// the schema accepted it.
async fn delegate(
    db: &mut SqliteConnection,
    id: u8,
    child: Child,
    placement: Option<&str>,
    project: Option<&str>,
) -> bool {
    sqlx::query(
        "INSERT INTO delegated_runs
         (id, parent, environment, title, child, status, started, input_text,
          input_placement, input_project)
         VALUES (?1, ?2, 'peer', 'task', ?3, 'pending', ?4, 'do it', ?5, ?6)",
    )
    .bind([id; 16].as_slice())
    .bind(THREAD.as_slice())
    .bind([id.wrapping_add(100); 16].as_slice())
    .bind(matches!(child, Child::Started))
    .bind(placement)
    .bind(project)
    .execute(db)
    .await
    .is_ok()
}

/// A pending spawn keeps how its child is admitted: `existing` and
/// `register` name a project, `unattached` names none, and a follow-up on a
/// started child keeps no placement at all.
#[tokio::test]
async fn a_pending_spawn_keeps_its_placement_kind() {
    let mut db = database().await;
    assert!(delegate(&mut db, 2, Child::New, Some("existing"), Some("/p")).await);
    assert!(delegate(&mut db, 3, Child::New, Some("register"), Some("/p")).await);
    assert!(delegate(&mut db, 4, Child::New, Some("unattached"), None).await);
    assert!(delegate(&mut db, 5, Child::Started, None, None).await);

    assert!(!delegate(&mut db, 10, Child::New, None, Some("/p")).await);
    assert!(!delegate(&mut db, 11, Child::New, None, None).await);
    assert!(!delegate(&mut db, 12, Child::New, Some("existing"), None).await);
    assert!(!delegate(&mut db, 13, Child::New, Some("register"), None).await);
    assert!(!delegate(&mut db, 14, Child::New, Some("unattached"), Some("/p")).await);
    assert!(!delegate(&mut db, 15, Child::New, Some("elsewhere"), Some("/p")).await);
    assert!(!delegate(&mut db, 16, Child::Started, Some("existing"), Some("/p")).await);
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
