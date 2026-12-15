//! A thread's segments: the native harness sessions it continued in, in order.
//!
//! A segment is one native session. A fresh session opens a new segment once
//! the current one has been used, and a move ends the current segment,
//! abandoning its session. A new segment's session has not seen the thread's
//! earlier history, so each run sent in it carries a seed of that history
//! until one of them shows the harness took a prompt, or its own session was
//! restored with history already. The seed a run sends is frozen in its
//! delivery; whether one is owed follows from the segment's row and runs.
//!
//! Which segment a session runs in is decided before it opens
//! ([`Transition`]), because the session's tools are bound to it.

use sqlx::SqliteConnection;
use viz_protocol::{EntryId, SegmentId, ThreadId};

use super::{StoredId as _, db::Tx, threads::SavedSession, transcript};
use crate::{acp::FallbackInstructions, error::Error};

/// How the session a thread's next work goes to relates to its open
/// segment. Pure: decided from what the thread holds, then carried out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Transition {
    /// The live session keeps serving the open segment.
    Reuse,
    /// The harness reopens the open segment's own native session.
    RestartAndResume { session: String },
    /// A new session opens in the open segment, which no session or run has
    /// used yet.
    Open,
    /// The open segment is used and its session cannot be reopened: it
    /// closes, and a new session opens in a new segment, owed a handoff seed
    /// of the thread's history.
    CreateWithHandoff,
    /// The task holds a live session for another segment.
    Reject,
}

/// What a thread's open segment holds for its next launch, with every
/// impossible combination kept out of the type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Standing {
    /// A live session serves the open segment.
    Live,
    /// No live session, but the harness can reopen the open segment's own
    /// one as this session id.
    Restorable(String),
    /// No live session, nothing to reopen, and no session or run used the
    /// open segment.
    Fresh,
    /// No live session, nothing to reopen, and a session or run used the
    /// open segment.
    Used,
    /// A live session exists, but for a different segment than the thread's
    /// open one.
    Stale,
}

/// Whether a session or run used a thread's open segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SegmentUse {
    Unused,
    Used,
}

impl Transition {
    /// The transition for a thread whose open segment stands as `standing`
    /// says.
    pub(super) fn classify(standing: Standing) -> Self {
        match standing {
            Standing::Live => Self::Reuse,
            Standing::Restorable(session) => Self::RestartAndResume { session },
            Standing::Fresh => Self::Open,
            Standing::Used => Self::CreateWithHandoff,
            Standing::Stale => Self::Reject,
        }
    }
}

/// `thread`'s open segment, and whether a session or a run used it.
pub(super) struct OpenSegment {
    pub(super) id: SegmentId,
    pub(super) used: SegmentUse,
}

impl OpenSegment {
    /// The open segment of `thread`.
    pub(super) async fn of(db: &mut SqliteConnection, thread: ThreadId) -> Result<Self, Error> {
        let thread_key = thread.stored();
        let row = sqlx::query!(
            "SELECT s.id, s.session_id IS NOT NULL
                OR EXISTS (SELECT 1 FROM runs WHERE segment = s.id) AS \"used!: bool\"
             FROM segments s WHERE s.thread = ?1 AND s.closed_at IS NULL",
            thread_key
        )
        .fetch_one(db)
        .await?;
        Ok(Self {
            id: SegmentId::from_stored(&row.id)?,
            used: if row.used {
                SegmentUse::Used
            } else {
                SegmentUse::Unused
            },
        })
    }

    /// The id of `thread`'s open segment.
    pub(super) async fn current(
        db: &mut SqliteConnection,
        thread: ThreadId,
    ) -> Result<SegmentId, Error> {
        Ok(Self::of(db, thread).await?.id)
    }

    /// Ends `thread`'s current segment, abandoning its session, and opens an
    /// unbound one in the thread's directory, returning its id. Clears the
    /// thread's live presence and updates its summary labels in the same
    /// transaction.
    pub(super) async fn end(tx: &mut Tx, thread: ThreadId) -> Result<SegmentId, Error> {
        let thread_key = thread.stored();
        let now = super::now();
        sqlx::query!(
            "UPDATE segments SET closed_at = ?2 WHERE thread = ?1 AND closed_at IS NULL",
            thread_key,
            now
        )
        .execute(&mut **tx)
        .await?;
        let next = SegmentId::new();
        let next_key = next.stored();
        sqlx::query!(
            "INSERT INTO segments (id, thread, harness, cwd, opened_at)
             SELECT ?1, id, harness, cwd, ?3 FROM threads WHERE id = ?2",
            next_key,
            thread_key,
            now
        )
        .execute(&mut **tx)
        .await?;
        // The new segment observes nothing yet.
        tx.dirty.thread_state(thread);
        tx.clear_presence(thread);
        SavedSession::relabel_open(tx, thread).await?;
        Ok(next)
    }

    /// Points open `segment` at its own session, which the harness can
    /// restore under `restorable`, or no longer can. The session id is the
    /// server's own: no projection shows it.
    pub(super) async fn rebind(
        db: &mut SqliteConnection,
        segment: SegmentId,
        restorable: Option<&str>,
    ) -> Result<(), Error> {
        let segment_key = segment.stored();
        sqlx::query!(
            "UPDATE segments SET session_id = ?2 WHERE id = ?1 AND closed_at IS NULL",
            segment_key,
            restorable
        )
        .execute(db)
        .await?;
        Ok(())
    }

    /// Binds `thread`'s first segment to `native`, a fork of its source's
    /// session. That session already holds the history the fork copied, so
    /// the segment owes no seed.
    pub(super) async fn fork_native(
        db: &mut SqliteConnection,
        thread: ThreadId,
        native: &str,
    ) -> Result<(), Error> {
        let segment = Self::current(db, thread).await?;
        let segment_key = segment.stored();
        sqlx::query!(
            "UPDATE segments SET session_id = ?2, origin = 'fork'
             WHERE id = ?1 AND closed_at IS NULL",
            segment_key,
            native
        )
        .execute(db)
        .await?;
        Ok(())
    }

    /// Whether a restored session of `segment` still owes fallback system
    /// instructions: no taken run in it has delivered context yet.
    pub(super) async fn fallback_instructions(
        db: &mut SqliteConnection,
        segment: SegmentId,
    ) -> Result<FallbackInstructions, Error> {
        let segment_key = segment.stored();
        let delivered = sqlx::query_scalar!(
            "SELECT EXISTS (
                 SELECT 1 FROM runs_taken taken
                 JOIN runs r ON r.id = taken.id
                 WHERE taken.segment = ?1
                   AND r.delivery IS NOT NULL
                   AND json_extract(r.delivery, '$.message.instructions') = 'carried'
             ) AS \"delivered!: bool\"",
            segment_key,
        )
        .fetch_one(db)
        .await?;
        Ok(if delivered {
            FallbackInstructions::Delivered
        } else {
            FallbackInstructions::Owed
        })
    }

    /// The seed `run`'s prompt `prompt` owes the segment's session: the
    /// thread's history before that prompt, unless the segment began as a
    /// native fork or a context-bearing run was already taken in it.
    pub(super) async fn owed_seed(
        db: &mut SqliteConnection,
        thread: ThreadId,
        segment: SegmentId,
        prompt: EntryId,
    ) -> Result<Option<String>, Error> {
        let thread_key = thread.stored();
        let segment_key = segment.stored();
        let seeded = sqlx::query!(
            "SELECT s.harness, s.cwd, earlier.harness AS earlier_harness,
                earlier.cwd AS earlier_cwd,
                (s.origin = 'fork'
                 OR EXISTS (SELECT 1 FROM runs_taken taken WHERE taken.segment = s.id))
                    AS \"taken!: bool\"
             FROM segments s
             LEFT JOIN segments earlier ON earlier.id = (
                SELECT before.id FROM segments before
                 WHERE before.thread = s.thread AND before.id <> s.id
                 ORDER BY before.opened_at DESC, before.id DESC LIMIT 1)
             WHERE s.id = ?1 AND s.thread = ?2",
            segment_key,
            thread_key
        )
        .fetch_one(&mut *db)
        .await?;
        if seeded.taken {
            return Ok(None);
        }
        let harness = seeded.harness.unwrap_or_default();
        let changes = [
            ("harness", seeded.earlier_harness, harness),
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
}
