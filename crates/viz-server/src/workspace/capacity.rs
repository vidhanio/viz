//! Quota-group admission, held in memory by the thread supervisor.
//!
//! A quota group bounds how many turns of its harness or model run at once.
//! A thread asks for a slot before it claims its next run and holds the slot
//! until that turn ends; a refused thread waits in its group's line, first come
//! first served, and the supervisor wakes whoever is first once a slot frees.
//! Nothing here is durable: startup settles every run a previous process left
//! running and refills the lines in the order the queued runs were sent.

use std::collections::{BTreeMap, HashMap, VecDeque};

use tokio::sync::{mpsc, oneshot, watch};
use viz_protocol::{CapacityWait, ThreadId, ThreadStatus};

use super::{
    StoredId, Workspace,
    supervisor::{SupervisorMsg, supervisor_closed},
    threads::StoredThread,
};
use crate::error::Error;

/// What admission decided for one thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Decision {
    /// The thread holds a slot, or its run belongs to no group.
    Admitted,
    /// The thread joined a line, or moved to another group's line.
    Queued,
    /// The thread was already in this line and still has to wait.
    StillQueued,
}

/// The waiting lines and held slots of every quota group.
#[derive(Debug)]
pub(super) struct Capacity {
    /// How many turns each group runs at once.
    limits: BTreeMap<String, i64>,
    /// The threads waiting in each group, first in line at the front.
    lines: BTreeMap<String, VecDeque<ThreadId>>,
    /// The group each thread holding a slot holds it in.
    holders: HashMap<ThreadId, String>,
    /// Which group each waiting thread waits in, for thread state.
    published: watch::Sender<HashMap<ThreadId, String>>,
}

impl Capacity {
    pub(super) fn new(limits: BTreeMap<String, i64>) -> (Self, Waits) {
        let (published, waits) = watch::channel(HashMap::new());
        let capacity = Self {
            limits,
            lines: BTreeMap::new(),
            holders: HashMap::new(),
            published,
        };
        (capacity, Waits(waits))
    }

    /// Admits `thread` into `group` when a slot is free and nobody is ahead of
    /// it; otherwise keeps it in line. A thread whose run belongs to no group
    /// leaves any line and is admitted.
    pub(super) fn admit(&mut self, thread: ThreadId, group: Option<String>) -> Decision {
        let Some(group) = group else {
            self.leave_line(thread);
            return Decision::Admitted;
        };
        let waiting_here = self.waits_in(thread, &group);
        if !waiting_here {
            self.leave_line(thread);
        }
        let first = self.first_in(&group).is_none_or(|front| front == thread);
        if first && self.has_room(&group) {
            self.leave_line(thread);
            self.holders.insert(thread, group);
            return Decision::Admitted;
        }
        if waiting_here {
            return Decision::StillQueued;
        }
        self.lines.entry(group).or_default().push_back(thread);
        self.publish();
        Decision::Queued
    }

    /// Puts `thread` at the back of `group`'s line without admitting it, to
    /// restore the order queued runs were sent in after a restart.
    pub(super) fn enqueue(&mut self, thread: ThreadId, group: String) {
        if !self.waits_in(thread, &group) {
            self.lines.entry(group).or_default().push_back(thread);
            self.publish();
        }
    }

    /// Frees the slot `thread` holds, if any, and takes it out of any line.
    pub(super) fn release(&mut self, thread: ThreadId) {
        self.holders.remove(&thread);
        self.leave_line(thread);
    }

    /// The first thread in each line whose group has a free slot. Each must be
    /// woken to ask again; one with nothing left to run releases its place.
    pub(super) fn startable(&self) -> Vec<ThreadId> {
        let mut startable = Vec::new();
        for group in self.lines.keys() {
            if let Some(front) = self.first_in(group)
                && self.has_room(group)
            {
                startable.push(front);
            }
        }
        startable
    }

    fn waits_in(&self, thread: ThreadId, group: &str) -> bool {
        self.lines
            .get(group)
            .is_some_and(|line| line.contains(&thread))
    }

    fn first_in(&self, group: &str) -> Option<ThreadId> {
        self.lines.get(group).and_then(|line| line.front().copied())
    }

    fn has_room(&self, group: &str) -> bool {
        let held = self
            .holders
            .values()
            .filter(|holder| holder.as_str() == group)
            .count();
        let limit = self.limits.get(group).copied().unwrap_or(i64::MAX);
        i64::try_from(held).is_ok_and(|held| held < limit)
    }

    fn leave_line(&mut self, thread: ThreadId) {
        let mut left = false;
        self.lines.retain(|_, line| {
            let before = line.len();
            line.retain(|waiting| *waiting != thread);
            left |= line.len() != before;
            !line.is_empty()
        });
        if left {
            self.publish();
        }
    }

    fn publish(&self) {
        let mut waiting = HashMap::new();
        for (group, line) in &self.lines {
            for thread in line {
                waiting.insert(*thread, group.clone());
            }
        }
        self.published.send_replace(waiting);
    }
}

/// Read access to which group each thread waits in.
#[derive(Debug, Clone)]
pub(super) struct Waits(watch::Receiver<HashMap<ThreadId, String>>);

impl Waits {
    /// The wait to show for `thread`. A line keeps a thread until it next
    /// asks, so a wait shows only while the thread still has work under way.
    pub(super) fn of(&self, thread: ThreadId, status: ThreadStatus) -> Option<CapacityWait> {
        if status != ThreadStatus::Working {
            return None;
        }
        let group = self.0.borrow().get(&thread)?.clone();
        Some(CapacityWait { group })
    }
}

/// A quota slot a thread holds for one turn. Dropping it frees the slot, so
/// every way a turn ends gives it back.
#[derive(Debug)]
pub(super) struct QuotaSlot {
    thread: ThreadId,
    supervisor: mpsc::UnboundedSender<SupervisorMsg>,
}

impl Drop for QuotaSlot {
    fn drop(&mut self) {
        drop(self.supervisor.send(SupervisorMsg::Release(self.thread)));
    }
}

impl Workspace {
    /// Asks for a slot for `thread`'s next run. `None` means the thread waits
    /// in its group's line; the supervisor wakes it once it is first and a
    /// slot frees.
    pub(super) async fn admit(&self, thread: ThreadId) -> Result<Option<QuotaSlot>, Error> {
        let record = self
            .db
            .read(async move |db| StoredThread::require(db, thread).await)
            .await?;
        let (reply, decided) = oneshot::channel();
        let admit = SupervisorMsg::Admit {
            thread,
            group: self.quota_group(&record),
            reply,
        };
        if self.supervisor.send(admit).is_err() {
            return Err(supervisor_closed());
        }
        let decision = decided.await.map_err(|error| {
            tracing::debug!(%error, "the thread supervisor stopped before deciding admission");
            supervisor_closed()
        })?;
        match decision {
            Decision::Admitted => Ok(Some(QuotaSlot {
                thread,
                supervisor: self.supervisor.clone(),
            })),
            Decision::Queued => {
                self.announce_wait(thread).await?;
                Ok(None)
            }
            Decision::StillQueued => Ok(None),
        }
    }

    /// Takes a thread that has nothing to run out of any line.
    pub(super) fn release_quota(&self, thread: ThreadId) {
        drop(self.supervisor.send(SupervisorMsg::Release(thread)));
    }

    /// Restores the lines after a restart: each thread with runnable queued
    /// work rejoins its group in the order its oldest such run was sent.
    pub(super) async fn restore_lines(&self, queued: &[ThreadId]) -> Result<(), Error> {
        for thread in queued.iter().copied() {
            let record = self
                .db
                .read(async move |db| StoredThread::require(db, thread).await)
                .await?;
            if let Some(group) = self.quota_group(&record) {
                drop(
                    self.supervisor
                        .send(SupervisorMsg::Enqueue { thread, group }),
                );
            }
        }
        Ok(())
    }

    /// The quota group the thread's next run belongs to, from its harness's
    /// configuration and the model the session last chose.
    fn quota_group(&self, record: &StoredThread) -> Option<String> {
        let harness = self.harnesses.get(&record.harness)?;
        let model = record.chosen_model().or(harness.model.as_deref());
        model
            .and_then(|model| harness.quota_models.get(model))
            .or(harness.quota_group.as_ref())
            .cloned()
    }

    /// Commits a change marker for `thread`, so subscribers project its new
    /// wait: the wait itself lives only in memory.
    async fn announce_wait(&self, thread: ThreadId) -> Result<(), Error> {
        self.db
            .write(async move |tx| {
                let thread_key = thread.stored();
                sqlx::query!(
                    "INSERT OR IGNORE INTO change_keys (kind, key) VALUES ('thread', ?1)",
                    thread_key,
                )
                .execute(&mut **tx)
                .await?;
                Ok(())
            })
            .await
    }
}
