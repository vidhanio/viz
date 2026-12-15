//! The task that fires bots' reminders, schedules and dreams, and moves
//! their dreams on.
//!
//! It keeps nothing a restart must remember: each time it wakes it reads
//! the due reminders, every bot's schedules and dream settings, and the
//! unsettled dreams again, does what is due, and sleeps until the soonest
//! next one. A commit that sets or settles a reminder, changes a dream, or
//! touches the work of a dreaming thread or of a home that may dream wakes
//! it early. Periodic checks account for wall clock changes.

use std::{sync::Arc, time::Duration};

use jiff::{SignedDuration, Timestamp};
use tokio::sync::broadcast;

use super::{
    super::{Change, Work, Workspace},
    schedules::FirstSeen,
};

/// Maximum delay before rechecking wall time.
const POLL: SignedDuration = SignedDuration::from_mins(1);

/// How long a timer that could not fire waits before it is tried again.
const RETRY: SignedDuration = SignedDuration::from_mins(1);

impl Workspace {
    /// Fires reminders and schedules as they come due until the server
    /// closes. `changes` is subscribed before the first look.
    pub(in crate::workspace) async fn run_timers(
        self: Arc<Self>,
        mut changes: broadcast::Receiver<Change>,
    ) {
        let mut first_seen = FirstSeen::new();
        loop {
            let now = Timestamp::now();
            let later = |by: SignedDuration| now.checked_add(by).unwrap_or(Timestamp::MAX);
            let retry = later(RETRY);
            let mut next = later(POLL);
            match self.fire_reminders(now, retry).await {
                Ok(reminder) => next = next.min(reminder.unwrap_or(next)),
                Err(error) => tracing::warn!(%error, "firing due reminders"),
            }
            match self.fire_schedules(now, retry, &mut first_seen).await {
                Ok(schedule) => next = next.min(schedule.unwrap_or(next)),
                Err(error) => tracing::warn!(%error, "firing due schedules"),
            }
            let mut wakes = vec![Work::Reminders, Work::Dreams];
            match self
                .start_due_dreams(now, retry, &mut first_seen, &mut wakes)
                .await
            {
                Ok(dream) => next = next.min(dream.unwrap_or(next)),
                Err(error) => tracing::warn!(%error, "starting due dreams"),
            }
            match self.advance_dreams(now).await {
                Ok((dreaming, dream_next)) => {
                    wakes.extend(dreaming);
                    if let Some(at) = dream_next {
                        next = next.min(at);
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "moving dreams on");
                    next = next.min(retry);
                }
            }
            let wait =
                Duration::try_from(next.duration_since(Timestamp::now())).unwrap_or_default();
            tokio::select! {
                () = self.closing.cancelled() => return,
                () = Change::next_touching(&mut changes, &wakes) => {}
                () = tokio::time::sleep(wait) => {}
            }
        }
    }
}
