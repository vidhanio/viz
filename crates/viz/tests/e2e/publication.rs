//! What commits publish: a baseline continues exactly where it was read, a
//! commit publishes only the projections it changed, once, and no write
//! waits on another the same thread started.

use std::ops::RangeInclusive;

use viz_client::protocol::{Notification, RequestState, Watch, WorkspaceChange};

use crate::support::*;

/// A raw subscription to the directory, and optionally one thread, that
/// checks every directory delta continues from the revision before it, keeps
/// what each delta carried with its revision, and folds the thread's state
/// and live preview.
struct Watcher {
    client: TestClient,
    stream: WatchGeneration,
    seq: u64,
    changes: Vec<(u64, WorkspaceChange)>,
    /// The revisions of the thread's state and entry records.
    states: Vec<u64>,
    entries: Vec<u64>,
    /// The thread's state and live preview as its records leave them.
    state: Option<ThreadState>,
    live: Option<LiveTurn>,
}

impl Watcher {
    async fn open(server: &mut Child, endpoint: &Endpoint, stream: u64) -> Result<Self> {
        let client = connect(server, endpoint).await?;
        let stream = WatchGeneration(stream);
        let page = client
            .request(&WatchWorkspace {
                stream,
                next: false,
            })
            .await?;
        ensure!(!page.more, "a small directory fits one page");
        Ok(Self {
            client,
            stream,
            seq: page.seq,
            changes: page
                .state
                .into_iter()
                .map(|change| (page.seq, change))
                .collect(),
            states: Vec::new(),
            entries: Vec::new(),
            state: None,
            live: None,
        })
    }

    /// Also follows `thread`, from its baseline.
    async fn watch(&mut self, thread: ThreadId) -> Result<()> {
        let stream = self.stream;
        let mut snapshot = self.client.request(&Watch { stream, thread }).await?;
        self.live = snapshot.state.state.live.take();
        self.state = Some(snapshot.state.state);
        Ok(())
    }

    async fn recv(&mut self) -> Result<Notification> {
        self.client
            .connection
            .notifications
            .recv()
            .await
            .context("the watch closed")
    }

    /// Folds the next notification.
    async fn next(&mut self) -> Result<()> {
        let notification = self.recv().await?;
        self.fold(notification)
    }

    fn fold(&mut self, notification: Notification) -> Result<()> {
        if let Notification::WorkspaceDelta(delta) = &notification
            && delta.stream == self.stream
        {
            let continues = delta.base == self.seq;
            ensure!(
                continues && delta.seq > delta.base,
                "a delta from {} to {} does not continue revision {}",
                delta.base,
                delta.seq,
                self.seq
            );
            self.seq = delta.seq;
            self.changes.extend(
                delta
                    .change
                    .iter()
                    .map(|change| (delta.seq, change.clone())),
            );
            return Ok(());
        }
        let Notification::ThreadDelta(delta) = notification else {
            return Ok(());
        };
        if delta.stream != self.stream {
            return Ok(());
        }
        match delta.change {
            ThreadChange::State(state) => {
                self.states.push(delta.seq);
                self.state = Some(*state);
            }
            ThreadChange::Upsert(_) => self.entries.push(delta.seq),
            ThreadChange::Live(live) => live.apply(&mut self.live),
            ThreadChange::Reset | ThreadChange::Notice(_) => {}
        }
        Ok(())
    }

    /// Folds until the directory reflects revision `rev`, which a read
    /// returned.
    async fn reach(&mut self, rev: u64) -> Result<()> {
        while self.seq < rev {
            self.next().await?;
        }
        ensure!(self.seq == rev, "the watch passed revision {rev}");
        Ok(())
    }

    /// Folds until the directory and the watched `thread` both reflect
    /// revision `rev` exactly. A thread's records arrive in order, so the
    /// first one a later turn publishes fences every record before it; that
    /// one is left unfolded.
    async fn fence(&mut self, client: &TestClient, thread: ThreadId, rev: u64) -> Result<()> {
        self.reach(rev).await?;
        send(client, thread, "fence").await?;
        loop {
            let notification = self.recv().await?;
            if let Notification::ThreadDelta(delta) = &notification
                && delta.stream == self.stream
                && delta.seq > rev
            {
                return Ok(());
            }
            self.fold(notification)?;
        }
    }

    /// `thread`'s summary as the folded changes leave it.
    fn summary(&self, thread: ThreadId) -> Option<&ThreadSummary> {
        self.changes.iter().fold(None, |summary, (_, change)| {
            if let WorkspaceChange::ThreadUpsert { thread: upsert } = change
                && upsert.id == thread
            {
                Some(upsert)
            } else if matches!(
                change,
                WorkspaceChange::ThreadRemoved { thread: removed } if *removed == thread
            ) {
                None
            } else {
                summary
            }
        })
    }

    /// How many directory changes in `revisions` match `matches`.
    fn count(
        &self,
        revisions: &RangeInclusive<u64>,
        matches: impl Fn(&WorkspaceChange) -> bool,
    ) -> usize {
        self.changes
            .iter()
            .filter(|(seq, change)| revisions.contains(seq) && matches(change))
            .count()
    }

    /// The questions the watched thread has open.
    fn pending(&self) -> Vec<HarnessRequestId> {
        self.state
            .iter()
            .flat_map(|state| &state.requests)
            .filter(|request| request.state == RequestState::Pending)
            .map(|request| request.id)
            .collect()
    }
}

/// How many of `seqs` fall in `revisions`.
fn within(seqs: &[u64], revisions: &RangeInclusive<u64>) -> usize {
    seqs.iter().filter(|seq| revisions.contains(seq)).count()
}

/// Runs one turn of `prompt` on `thread` to its end and returns the
/// revision after it.
async fn turn(client: &TestClient, thread: ThreadId, prompt: &str) -> Result<u64> {
    let run = send(client, thread, prompt).await?;
    wait_answer(client, thread, run).await?;
    Ok(client.request(&ListThreads::default()).await?.rev)
}

/// Runs `count` turns on `thread`, one after another.
async fn turns(client: Client, thread: ThreadId, count: usize) -> Result<()> {
    for turn in 0..count {
        let run = client
            .request(&SendInput {
                thread,
                prompt: Some(Prompt::new(format!("turn {turn}"))),
                request_id: None,
            })
            .await?
            .run;
        client
            .request(&WaitThread {
                until: WaitUntil::Done,
                thread,
                run: Some(run),
                timeout_ms: Some(10_000),
            })
            .await?;
    }
    Ok(())
}

/// Baselines read while another client keeps committing continue exactly
/// where they were read: every later delta starts at the revision before it,
/// and folding them reproduces a read taken afterwards.
#[tokio::test]
async fn baselines_read_during_writes_continue_without_gaps() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(60), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        let writes = tokio::spawn(turns(client.requests(), thread, 16));
        let mut watchers = Vec::new();
        for stream in 0..8 {
            watchers.push(Watcher::open(&mut server, &endpoint, stream).await?);
            time::sleep(Duration::from_millis(20)).await;
        }
        writes.await??;
        let list = client.request(&ListThreads::default()).await?;
        let expected = list
            .threads
            .iter()
            .find(|summary| summary.id == thread)
            .context("the thread is missing from the list")?;
        for watcher in &mut watchers {
            watcher.reach(list.rev).await?;
            ensure!(
                watcher.summary(thread) == Some(expected),
                "baseline {} folded to {:?}, not {expected:?}",
                watcher.stream.0,
                watcher.summary(thread)
            );
        }
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("concurrent baseline test timed out")?
}

/// Deleting a parent while its subagent still runs removes both from the
/// directory once: the task that ends afterwards, its parent gone, publishes
/// nothing more.
#[tokio::test]
async fn an_orphaned_subagent_leaves_the_directory_once() -> Result<()> {
    use sqlx::Connection as _;

    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let parent = client.request(&LaunchThread::default()).await?.thread;
        let release = daemon.root.path().join("release");
        let started = daemon.root.path().join("release.started");
        let child = spawn_task(&client, parent, &format!("hold {}", release.display())).await?;
        while !started.exists() {
            time::sleep(Duration::from_millis(10)).await;
        }
        let mut watcher = Watcher::open(&mut server, &endpoint, 1).await?;
        let from = watcher.seq + 1;
        client
            .request(&DeleteThread {
                thread: parent,
                remove_worktree: false,
            })
            .await?;
        // The stopped task stays until its child's run ends, then goes with
        // its parent.
        let url = format!("sqlite://{}", daemon.database.display());
        let mut db = sqlx::SqliteConnection::connect(&url).await?;
        loop {
            let tasks: i64 = sqlx::query_scalar("SELECT count(*) FROM delegated_runs")
                .fetch_one(&mut db)
                .await?;
            if tasks == 0 {
                break;
            }
            time::sleep(Duration::from_millis(20)).await;
        }
        fs::write(&release, "")?;
        let rev = client.request(&ListThreads::default()).await?.rev;
        watcher.reach(rev).await?;
        let after = from..=rev;
        let parent_removed = watcher.count(&after, |change| {
            matches!(change, WorkspaceChange::ThreadRemoved { thread } if *thread == parent)
        });
        let child_removed = watcher.count(
            &after,
            |change| matches!(change, WorkspaceChange::ChildRemoved { thread } if *thread == child),
        );
        ensure!(
            parent_removed == 1 && child_removed == 1,
            "the parent left {parent_removed} times and its child {child_removed} times: {:?}",
            watcher.changes
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("orphaned subagent test timed out")?
}

/// A turn that streams its output in many commits publishes the thread's
/// summary and state no more often than one that answers at once: recording
/// what was published or delivered changes no projection and wakes no one.
#[tokio::test]
async fn streamed_output_publishes_only_its_entries() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        let opened = turn(&client, thread, "hello").await?;
        let mut watcher = Watcher::open(&mut server, &endpoint, 1).await?;
        watcher.watch(thread).await?;
        watcher.reach(opened).await?;

        let answered = turn(&client, thread, "hello again").await?;
        watcher.reach(answered).await?;

        let gate = daemon.root.path().join("gate");
        let run = send(&client, thread, &format!("paced {}", gate.display())).await?;
        // Each gate opens only once a step was published, so every step
        // commits on its own.
        let mut published = watcher.entries.len();
        for step in 1..6 {
            while watcher.entries.len() == published {
                watcher.next().await?;
            }
            published = watcher.entries.len();
            fs::write(format!("{}.{step}", gate.display()), "")?;
        }
        wait_answer(&client, thread, run).await?;
        let streamed = client.request(&ListThreads::default()).await?.rev;
        watcher.fence(&client, thread, streamed).await?;
        ensure!(
            watcher.live.is_none(),
            "the ended turn still shows a live preview: {:?}",
            watcher.live
        );

        let at_once = opened + 1..=answered;
        let paced = answered + 1..=streamed;
        let summaries = |revisions| {
            watcher.count(revisions, |change| {
                matches!(change, WorkspaceChange::ThreadUpsert { thread: upsert } if upsert.id == thread)
            })
        };
        ensure!(
            within(&watcher.entries, &paced) > within(&watcher.entries, &at_once) + 4,
            "the paced turn did not stream its steps apart: {:?}",
            watcher.entries
        );
        ensure!(
            summaries(&paced) <= summaries(&at_once),
            "streaming republished the summary: {} times, against {}",
            summaries(&paced),
            summaries(&at_once)
        );
        ensure!(
            within(&watcher.states, &paced) <= within(&watcher.states, &at_once),
            "streaming republished the state: {:?} in {paced:?}, against {at_once:?}",
            watcher.states
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("streamed output test timed out")?
}

/// A harness that streams output between many questions it leaves open
/// never stalls its thread: each question is recorded while its output keeps
/// committing, every answer reaches the harness, and the ended turn leaves no
/// question open and no live preview.
#[tokio::test]
async fn output_streamed_between_many_questions_never_stalls() -> Result<()> {
    const QUESTIONS: usize = 24;
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        let mut watcher = Watcher::open(&mut server, &endpoint, 1).await?;
        watcher.watch(thread).await?;
        let run = send(&client, thread, &format!("ask-flood {QUESTIONS}")).await?;
        let mut answered = std::collections::BTreeSet::new();
        while answered.len() < QUESTIONS {
            let pending: Vec<_> = watcher
                .pending()
                .into_iter()
                .filter(|request| answered.insert(*request))
                .collect();
            for request in pending {
                client
                    .request(&AnswerRequest {
                        thread,
                        request,
                        answer: RequestAnswer::Accept {
                            fields: BTreeMap::from([(
                                "color".into(),
                                FormValue::Text("green".into()),
                            )]),
                        },
                        on_behalf_of: None,
                    })
                    .await?;
            }
            if answered.len() < QUESTIONS {
                watcher.next().await?;
            }
        }
        let answer = wait_answer(&client, thread, run).await?;
        ensure!(
            answer.ends_with(&vec!["accept"; QUESTIONS].join(" ")),
            "the turn ended with {answer:?}"
        );
        let rev = client.request(&ListThreads::default()).await?.rev;
        watcher.fence(&client, thread, rev).await?;
        ensure!(
            watcher.entries.len() > 1 && watcher.pending().is_empty() && watcher.live.is_none(),
            "the ended turn streamed {} entries and left {:?} open and {:?} live",
            watcher.entries.len(),
            watcher.pending(),
            watcher.live
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("question flood test timed out")?
}
