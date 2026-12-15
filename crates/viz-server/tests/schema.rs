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
