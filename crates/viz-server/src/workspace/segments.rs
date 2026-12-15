//! A thread's segments: the native harness sessions it continued in, in order.
//!
//! A segment is one native session. A fresh session opens a new segment once
//! the current one has been used, and a move ends the current segment,
//! abandoning its session. A new segment's session has not seen the thread's
//! earlier history, so each run sent in it carries a seed of that history
//! until one of them shows the harness took a prompt. Nothing records the
//! seed or its delivery: both follow from the segment's runs.

use sqlx::SqliteConnection;
use uuid::Uuid;
use viz_protocol::{EntryId, RunId, ThreadId};

use super::{StoredId as _, transcript};
use crate::error::Error;

/// The id of `thread`'s current segment.
async fn current(db: &mut SqliteConnection, thread: ThreadId) -> Result<Vec<u8>, Error> {
    let thread_key = thread.stored();
    Ok(sqlx::query_scalar!(
        "SELECT id FROM segments WHERE thread = ?1 AND closed_at IS NULL",
        thread_key
    )
    .fetch_one(db)
    .await?)
}

/// Ends `thread`'s current segment, abandoning its session, and opens an
/// unbound one in the thread's directory.
pub(super) async fn end(db: &mut SqliteConnection, thread: ThreadId) -> Result<(), Error> {
    let thread_key = thread.stored();
    let now = super::now();
    sqlx::query!(
        "UPDATE segments SET closed_at = ?2 WHERE thread = ?1 AND closed_at IS NULL",
        thread_key,
        now
    )
    .execute(&mut *db)
    .await?;
    let next = Uuid::now_v7().as_bytes().to_vec();
    sqlx::query!(
        "INSERT INTO segments (id, thread, harness, cwd, opened_at)
         SELECT ?1, id, harness, cwd, ?3 FROM threads WHERE id = ?2",
        next,
        thread_key,
        now
    )
    .execute(&mut *db)
    .await?;
    Ok(())
}

/// Records a fresh session for `thread`, restorable as `restorable` when the
/// harness can restore it. It takes the current segment unless a session or
/// a run already used that one.
pub(super) async fn fresh(
    db: &mut SqliteConnection,
    thread: ThreadId,
    restorable: Option<&str>,
) -> Result<(), Error> {
    let segment = current(db, thread).await?;
    let used = sqlx::query_scalar!(
        "SELECT session_id IS NOT NULL
            OR EXISTS (SELECT 1 FROM runs WHERE segment = ?1) AS \"used!: bool\"
         FROM segments WHERE id = ?1",
        segment
    )
    .fetch_one(&mut *db)
    .await?;
    if used {
        end(db, thread).await?;
    }
    rebind(db, thread, restorable).await
}

/// Points the current segment of `thread` at `restorable`: its own session,
/// which the harness can restore under that id, or no longer can.
pub(super) async fn rebind(
    db: &mut SqliteConnection,
    thread: ThreadId,
    restorable: Option<&str>,
) -> Result<(), Error> {
    let segment = current(db, thread).await?;
    sqlx::query!(
        "UPDATE segments SET session_id = ?2 WHERE id = ?1",
        segment,
        restorable
    )
    .execute(db)
    .await?;
    Ok(())
}

/// Binds `thread`'s first segment to `native`, a fork of its source's
/// session. That session already holds the history the fork copied, so the
/// copied runs count as run in it, and it owes no seed.
pub(super) async fn fork_native(
    db: &mut SqliteConnection,
    thread: ThreadId,
    native: &str,
) -> Result<(), Error> {
    rebind(db, thread, Some(native)).await?;
    let segment = current(db, thread).await?;
    let thread_key = thread.stored();
    sqlx::query!(
        "UPDATE runs SET segment = ?2 WHERE thread = ?1",
        thread_key,
        segment
    )
    .execute(db)
    .await?;
    Ok(())
}

/// The seed `run`, whose prompt is entry `prompt`, owes its segment's
/// session: the thread's history before that prompt, until some run in the
/// segment shows the harness took a prompt.
pub(super) async fn owed_seed(
    db: &mut SqliteConnection,
    thread: ThreadId,
    run: RunId,
    prompt: EntryId,
) -> Result<Option<String>, Error> {
    let run_key = run.stored();
    let seeded = sqlx::query!(
        "SELECT s.harness, s.cwd, earlier.harness AS earlier_harness, earlier.cwd AS earlier_cwd,
            EXISTS (SELECT 1 FROM runs_taken taken WHERE taken.segment = s.id)
                AS \"taken!: bool\"
         FROM runs r JOIN segments s ON s.id = r.segment
         LEFT JOIN segments earlier ON earlier.id = (
            SELECT before.segment FROM runs before
             WHERE before.thread = r.thread AND before.segment <> s.id
             ORDER BY before.seq DESC LIMIT 1)
         WHERE r.id = ?1",
        run_key
    )
    .fetch_one(&mut *db)
    .await?;
    if seeded.taken {
        return Ok(None);
    }
    let changes = [
        ("harness", seeded.earlier_harness, seeded.harness),
        ("working directory", seeded.earlier_cwd, seeded.cwd),
    ];
    let mut header = vec![
        "This conversation continues in a new agent session. Its earlier history follows as \
         context; it is not a new request."
            .to_owned(),
    ];
    header.extend(changes.into_iter().filter_map(|(what, from, to)| {
        let from = from.filter(|from| *from != to)?;
        Some(format!("The {what} has since changed from {from} to {to}."))
    }));
    let header = header.join("\n");
    Ok(transcript::seed(
        db,
        thread,
        transcript::Span {
            after: None,
            before: Some(prompt),
        },
        &header,
    )
    .await?
    .map(|seed| seed.text))
}
