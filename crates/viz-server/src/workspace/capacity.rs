//! Quota-group admission, held in memory by the thread supervisor.
//!
//! A quota group bounds how many turns of its harness or model run at once.
//! A thread asks for a slot before it claims its next run and holds the slot
//! until that turn ends. An admitted thread keeps its place in the line while
//! its SQLite claim is written; if the claim fails or the head changed, it
//! rolls the provisional slot back and retries, so leaving the line and
//! starting a run are not separate decisions. Nothing here is durable: startup
//! settles every run a previous process left running and refills every line,
//! in the order the queued runs were sent, before any thread can ask.
//!
//! Only runs take slots. Output a harness sends on its own between runs (a
//! background task reporting in) is recorded as it arrives and never waits
//! for or holds a slot.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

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
    /// The thread holds a provisional or confirmed slot, or its run belongs
    /// to no group.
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
    /// The group each thread with a confirmed slot holds it in.
    holders: HashMap<ThreadId, String>,
    /// Slots granted for a run whose SQLite claim has not committed yet.
    /// These threads stay in their line until [`Capacity::confirm`], so a
    /// failed claim does not lose their place.
    provisional: HashMap<ThreadId, String>,
    /// Which group each waiting thread waits in, for thread state.
    published: watch::Sender<HashMap<ThreadId, String>>,
    /// Threads whose published wait changed since the supervisor last
    /// announced them.
    changed: HashSet<ThreadId>,
}

impl Capacity {
    pub(super) fn new(limits: BTreeMap<String, i64>) -> (Self, Waits) {
        let (published, waits) = watch::channel(HashMap::new());
        let capacity = Self {
            limits,
            lines: BTreeMap::new(),
            holders: HashMap::new(),
            provisional: HashMap::new(),
            published,
            changed: HashSet::new(),
        };
        (capacity, Waits(waits))
    }

    /// Admits `thread` into `group` when a slot is free and nobody is ahead of
    /// it; otherwise keeps it in line. A thread whose run belongs to no group
    /// leaves any line and is admitted.
    pub(super) fn admit(&mut self, thread: ThreadId, group: Option<String>) -> Decision {
        let Some(group) = group else {
            self.holders.remove(&thread);
            self.provisional.remove(&thread);
            self.leave_line(thread);
            return Decision::Admitted;
        };
        let waiting_here = self.waits_in(thread, &group);
        if !waiting_here {
            self.leave_line(thread);
        }
        if self.provisional.contains_key(&thread) {
            return Decision::Admitted;
        }
        let first = self.first_in(&group).is_none_or(|front| front == thread);
        if first && self.has_room(&group) {
            // A provisional slot keeps a place at the front of the line, so
            // a claim that rolls back is still first.
            if !waiting_here {
                self.lines
                    .entry(group.clone())
                    .or_default()
                    .push_back(thread);
            }
            self.provisional.insert(thread, group);
            self.publish(thread);
            return Decision::Admitted;
        }
        if waiting_here {
            return Decision::StillQueued;
        }
        self.lines.entry(group).or_default().push_back(thread);
        self.publish(thread);
        Decision::Queued
    }

    /// Puts `thread` at the back of `group`'s line without admitting it, to
    /// restore the order queued runs were sent in after a restart.
    pub(super) fn enqueue(&mut self, thread: ThreadId, group: String) {
        if !self.waits_in(thread, &group)
            && !self.holders.contains_key(&thread)
            && !self.provisional.contains_key(&thread)
        {
            self.lines.entry(group).or_default().push_back(thread);
            self.publish(thread);
        }
    }

    /// Confirms the provisional slot `thread` was granted once its run claim
    /// has committed, and takes it out of the line.
    pub(super) fn confirm(&mut self, thread: ThreadId) {
        let Some(group) = self.provisional.remove(&thread) else {
            return;
        };
        self.holders.insert(thread, group);
        self.leave_line(thread);
    }

    /// Gives up a provisional slot without leaving the line, so the thread
    /// keeps its FIFO place while it retries or waits for a wake.
    pub(super) fn rollback(&mut self, thread: ThreadId) {
        if self.provisional.remove(&thread).is_some() {
            self.publish(thread);
        }
    }

    /// Frees the slot `thread` holds, if any, and takes it out of any line.
    pub(super) fn release(&mut self, thread: ThreadId) {
        self.holders.remove(&thread);
        self.provisional.remove(&thread);
        self.leave_line(thread);
    }

    /// The first thread in each line whose group has a free slot. Each must be
    /// woken to ask again; one with nothing left to run releases its place.
    pub(super) fn startable(&self) -> Vec<ThreadId> {
        let mut startable = Vec::new();
        for group in self.lines.keys() {
            if let Some(front) = self.first_in(group)
                && !self.provisional.contains_key(&front)
                && !self.holders.contains_key(&front)
                && self.has_room(group)
            {
                startable.push(front);
            }
        }
        startable
    }

    /// Threads whose announced wait changed since this was last called.
    pub(super) fn take_changed(&mut self) -> Vec<ThreadId> {
        self.changed.drain().collect()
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
            .chain(self.provisional.values())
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
            self.publish(thread);
        }
    }

    fn publish(&mut self, thread: ThreadId) {
        let waiting = self.waiting();
        if *self.published.borrow() == waiting {
            return;
        }
        self.published.send_replace(waiting);
        self.changed.insert(thread);
    }

    /// The threads waiting in each line; one holding a provisional slot is
    /// starting, not waiting.
    fn waiting(&self) -> HashMap<ThreadId, String> {
        let mut waiting = HashMap::new();
        for (group, line) in &self.lines {
            for thread in line {
                if !self.provisional.contains_key(thread) {
                    waiting.insert(*thread, group.clone());
                }
            }
        }
        waiting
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

/// A quota slot a thread holds for one turn. A provisional slot is rolled back
/// on drop; a confirmed one is released, so every way a turn ends gives the
/// slot back without leaving its line entry behind.
#[derive(Debug)]
pub(super) struct QuotaSlot {
    thread: ThreadId,
    supervisor: mpsc::UnboundedSender<SupervisorMsg>,
    confirmed: bool,
}

impl QuotaSlot {
    /// Creates the guard for a slot the supervisor just admitted. The slot is
    /// provisional until its run claim commits.
    pub(super) const fn new(
        thread: ThreadId,
        supervisor: mpsc::UnboundedSender<SupervisorMsg>,
    ) -> Self {
        Self {
            thread,
            supervisor,
            confirmed: false,
        }
    }

    /// Confirms the provisional slot after the run claim commits.
    pub(super) fn confirm(&mut self) -> Result<(), Error> {
        self.supervisor
            .send(SupervisorMsg::Confirm(self.thread))
            .map_err(|error| {
                tracing::debug!(%error, "confirming a quota slot");
                supervisor_closed()
            })?;
        self.confirmed = true;
        Ok(())
    }
}

impl Drop for QuotaSlot {
    fn drop(&mut self) {
        let message = if self.confirmed {
            SupervisorMsg::Release(self.thread)
        } else {
            SupervisorMsg::Rollback(self.thread)
        };
        drop(self.supervisor.send(message));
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
        decided.await.map_err(|error| {
            tracing::debug!(%error, "the thread supervisor stopped before deciding admission");
            supervisor_closed()
        })
    }

    /// Takes a thread that has nothing to run out of any line.
    pub(super) fn release_quota(&self, thread: ThreadId) {
        drop(self.supervisor.send(SupervisorMsg::Release(thread)));
    }

    /// Takes a thread out of its line before its next run can start. Called
    /// after a commit stopped or removed the last runnable input, so a stop or
    /// queue removal cannot leave a thread waiting for work it no longer has.
    pub(crate) fn withdraw(&self, thread: ThreadId) {
        drop(self.supervisor.send(SupervisorMsg::Withdraw(thread)));
    }

    /// The quota group the thread's next run belongs to, from its harness's
    /// configuration and the model the session last chose.
    pub(super) fn quota_group(&self, record: &StoredThread) -> Option<String> {
        let harness = self.harnesses.get(&record.harness)?;
        let model = record.chosen_model().or(harness.model.as_deref());
        model
            .and_then(|model| harness.quota_models.get(model))
            .or(harness.quota_group.as_ref())
            .cloned()
    }

    /// Commits a change marker for `thread`, so subscribers project its new
    /// wait: the wait itself lives only in memory.
    pub(super) async fn announce_wait(&self, thread: ThreadId) -> Result<(), Error> {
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
