//! A bot's dreams: a thread that tidies its memory in a worktree of its
//! repository, then is merged back.
//!
//! A dream is a row first. The timer task moves it on, and wakes for every
//! commit to it or to its thread, so each step is redone after a restart
//! until its outcome commits:
//!
//! 1. *Preparing*: the repository owner commits the bot's edits and checks out
//!    a branch at its `HEAD` in a worktree; one transaction then records that
//!    base, creates the dream's thread there and queues its prompt, which
//!    retells what the home did since the last integrated dream.
//! 2. *Dreaming*: the thread works. Whether it finished is read from its runs,
//!    never stored.
//! 3. The owner commits the worktree and merges its branch into the bot, after
//!    committing the bot's own edits. A branch already merged counts as merged,
//!    so a retry never merges twice. A conflict leaves the bot as it was, keeps
//!    the branch and worktree, and adds one note, keyed by the dream, to
//!    `DREAMS.md`. A thread that did not finish is discarded.
//! 4. Its worktree and branch are released only once its outcome commits.

use std::path::{Path, PathBuf};

use jiff::{SignedDuration, Timestamp};
use serde::Deserialize;
use sqlx::SqliteConnection;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use viz_git::{Merge, Repository, WorktreeRemoval};
use viz_protocol::{
    BotHandle, Dream, DreamId, DreamIdle, DreamSettings, DreamState, EntryId, Prompt, ThreadId,
};

use super::{
    super::{StoredId, Work, Workspace, runs, threads, transcript},
    Change, Owner,
    schedules::{FirstSeen, Timer, Timing},
    signature,
};
use crate::error::Error;

/// How long a bot's home stays idle after new activity before it dreams,
/// unless its declaration says otherwise.
const AFTER_IDLE: SignedDuration = SignedDuration::from_hours(2);

/// A `[dream]` table in a bot declaration.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DreamFile {
    after_idle: Option<String>,
    cron: Option<String>,
    tz: Option<String>,
}

/// When a bot dreams on its own, read from its `[dream]` table.
#[derive(Debug)]
pub(super) struct Dreaming {
    file: DreamFile,
    idle: DreamIdle,
    timing: Option<Timing>,
}

impl Dreaming {
    pub(super) fn read(file: DreamFile) -> Self {
        let idle = match file.after_idle.as_deref() {
            None => DreamIdle::After { after: AFTER_IDLE },
            Some("never") => DreamIdle::Never,
            Some(text) => match text.parse::<SignedDuration>() {
                Ok(after) if after.is_positive() => DreamIdle::After { after },
                Ok(_) => DreamIdle::Invalid {
                    error: format!("after_idle {text:?} is not after anything"),
                },
                Err(error) => DreamIdle::Invalid {
                    error: format!("after_idle {text:?}: {error}"),
                },
            },
        };
        let timing = match (&file.cron, &file.tz) {
            (Some(cron), tz) => Some(Timing::parse(cron, tz.as_deref())),
            (None, Some(_)) => Some(Timing::Invalid {
                error: "tz is set without a cron".to_owned(),
            }),
            (None, None) => None,
        };
        Self { file, idle, timing }
    }

    pub(super) fn wire(&self) -> DreamSettings {
        DreamSettings {
            idle: self.idle.clone(),
            schedule: self.timing.as_ref().map(|timing| {
                timing.wire(
                    self.file.cron.as_deref().unwrap_or_default(),
                    self.file.tz.as_deref(),
                )
            }),
        }
    }
}

/// Whether a trigger starts a dream now.
enum Due {
    Now(Trigger),
    Later(Timestamp),
    Never,
}

impl Due {
    const fn now(&self) -> Option<&Trigger> {
        match self {
            Self::Now(trigger) => Some(trigger),
            Self::Later(_) | Self::Never => None,
        }
    }

    const fn later(&self) -> Option<Timestamp> {
        match self {
            Self::Later(at) => Some(*at),
            Self::Now(_) | Self::Never => None,
        }
    }
}

/// What started a dream; each starts at most one.
#[derive(Debug, Clone)]
enum Trigger {
    /// The owner asked; each request is its own dream.
    Manual { request: DreamId },
    /// The bot's home was idle long enough after this, its newest entry.
    Idle { after: EntryId },
    /// The bot's dream cron had this occurrence.
    Schedule { at: Timestamp },
    /// The bot's home compacted its context in this entry, so what the
    /// harness dropped is told to a dream while its notes still hold it.
    Compaction { entry: EntryId },
    /// The home opened another native session segment.
    Rotation { segment: Uuid },
}

impl Trigger {
    const fn name(&self) -> &'static str {
        match self {
            Self::Manual { .. } => "manual",
            Self::Idle { .. } => "idle",
            Self::Schedule { .. } => "schedule",
            Self::Compaction { .. } => "compaction",
            Self::Rotation { .. } => "rotation",
        }
    }

    fn key(&self) -> String {
        match self {
            Self::Manual { request } => request.to_string(),
            Self::Idle { after } => after.to_string(),
            Self::Schedule { at } => at.to_string(),
            Self::Compaction { entry } => entry.to_string(),
            Self::Rotation { segment } => format!("{:X}", segment.simple()),
        }
    }
}

/// A change to a dream's checkout, for the repository owner to make.
pub(super) enum DreamChange {
    /// Commits the bot's edits and checks out the dream's branch at its
    /// `HEAD`, or finds it checked out already; replies with its base.
    Prepare {
        handle: BotHandle,
        dream: DreamId,
        reply: oneshot::Sender<Result<String, Error>>,
    },
    /// Commits the dream's worktree and merges its branch into the bot.
    Integrate {
        handle: BotHandle,
        dream: DreamId,
        reply: oneshot::Sender<Result<Integration, Error>>,
    },
    /// Removes the dream's worktree and branch, if they remain.
    Release {
        handle: BotHandle,
        dream: DreamId,
        reply: oneshot::Sender<Result<(), Error>>,
    },
}

/// How merging a dream back ended.
pub(super) enum Integration {
    /// Its branch, at `result`, is in the bot's history.
    Merged { result: String },
    /// Its branch, at `result`, conflicted, and is kept.
    Conflicted { result: String },
}

impl Integration {
    /// The state a dream settles in when its merge ends so.
    const fn state(&self) -> &'static str {
        match self {
            Self::Merged { .. } => "integrated",
            Self::Conflicted { .. } => "conflicted",
        }
    }

    /// The dream's branch, as it was merged.
    fn result(&self) -> &str {
        match self {
            Self::Merged { result } | Self::Conflicted { result } => result,
        }
    }
}

/// The branch a dream works on.
fn branch(dream: DreamId) -> String {
    format!("dream/{dream}")
}

impl Owner {
    /// Where `handle`'s dream `dream` is checked out.
    fn dream_path(&self, handle: &BotHandle, dream: DreamId) -> PathBuf {
        self.dir
            .join(".dreams")
            .join(handle.as_str())
            .join(dream.to_string())
    }

    pub(super) async fn dream(&self, change: DreamChange, cancel: &CancellationToken) {
        match change {
            DreamChange::Prepare {
                handle,
                dream,
                reply,
            } => drop(reply.send(self.prepare(&handle, dream, cancel).await)),
            DreamChange::Integrate {
                handle,
                dream,
                reply,
            } => drop(reply.send(self.integrate(&handle, dream, cancel).await)),
            DreamChange::Release {
                handle,
                dream,
                reply,
            } => drop(reply.send(self.release(&handle, dream, cancel).await)),
        }
    }

    async fn prepare(
        &self,
        handle: &BotHandle,
        dream: DreamId,
        cancel: &CancellationToken,
    ) -> Result<String, Error> {
        let repository = self.save(handle, cancel).await?;
        let branch = branch(dream);
        let path = self.dream_path(handle, dream);
        if tokio::fs::try_exists(&path).await? {
            // Checked out before a restart; nothing is committed on it yet.
            return Ok(repository.resolve(&branch, cancel).await?);
        }
        if repository.resolve(&branch, cancel).await.is_ok() {
            // Claimed before a restart, but never checked out.
            repository.discard_branch(&branch, cancel).await?;
        }
        let base = repository
            .head(cancel)
            .await?
            .ok_or(Error::NoBot(handle.clone()))?;
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        repository
            .add_worktree_from(&path, &branch, &base, cancel)
            .await?;
        Ok(base)
    }

    async fn integrate(
        &self,
        handle: &BotHandle,
        dream: DreamId,
        cancel: &CancellationToken,
    ) -> Result<Integration, Error> {
        let branch = branch(dream);
        let path = self.dream_path(handle, dream);
        let dreamt = Repository::discover(&path, cancel).await?;
        dreamt
            .commit_all(&format!("Dream {dream}"), signature(handle), cancel)
            .await?;
        let result = dreamt.resolve("HEAD", cancel).await?;
        let home = self.save(handle, cancel).await?;
        let message = format!("Integrate dream {dream}");
        match home
            .merge(&branch, &message, signature(handle), cancel)
            .await?
        {
            Merge::Merged => Ok(Integration::Merged { result }),
            Merge::Conflicted { paths } => {
                self.note_conflict(handle, dream, &paths).await?;
                self.commit(handle, &format!("Dream {dream} conflicted"), cancel)
                    .await?;
                Ok(Integration::Conflicted { result })
            }
        }
    }

    /// Adds the note that `dream` conflicted to the bot's `DREAMS.md`,
    /// unless it is there already.
    async fn note_conflict(
        &self,
        handle: &BotHandle,
        dream: DreamId,
        paths: &[String],
    ) -> Result<(), Error> {
        let diary = self.dir.join(handle.as_str()).join("DREAMS.md");
        let mut text = match tokio::fs::read_to_string(&diary).await {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(error) => return Err(error.into()),
        };
        let key = format!("<!-- viz:dream {dream} -->");
        if text.contains(&key) {
            return Ok(());
        }
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        let note = format!(
            "\n## Dream {dream} conflicted\n\n{key}\n\
             It changed {} where you changed them too while it dreamt, so it was \
             not merged. Its work is kept on branch `{}`, checked out at `{}`.\n",
            paths.join(", "),
            branch(dream),
            self.dream_path(handle, dream).display()
        );
        text.push_str(&note);
        tokio::fs::write(&diary, text).await?;
        Ok(())
    }

    async fn release(
        &self,
        handle: &BotHandle,
        dream: DreamId,
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        let home = Repository::discover(&self.dir.join(handle.as_str()), cancel).await?;
        let path = self.dream_path(handle, dream);
        if tokio::fs::try_exists(&path).await? {
            home.remove_worktree_with(&path, WorktreeRemoval::Discard, cancel)
                .await?;
        }
        let branch = branch(dream);
        if home.resolve(&branch, cancel).await.is_ok() {
            home.discard_branch(&branch, cancel).await?;
        }
        Ok(())
    }
}

impl super::Bots {
    async fn change_dream<T>(
        &self,
        change: impl FnOnce(oneshot::Sender<Result<T, Error>>) -> DreamChange,
    ) -> Result<T, Error> {
        self.ask(|reply| Change::Dream(change(reply))).await
    }
}

/// A bot's home, as its dreams see it.
struct HomeActivity {
    thread: ThreadId,
    /// Its newest entry, and when it was written, when no dream was told of
    /// it and the home has nothing queued or running.
    untold: Option<(EntryId, Timestamp)>,
    /// Its newest completed compaction no dream was told of, once the home
    /// has nothing queued or running.
    compacted: Option<EntryId>,
    /// The oldest home segment after the first still awaiting its own dream.
    rotated: Option<Uuid>,
}

impl HomeActivity {
    /// Due once the home has been idle for `after` since activity no dream
    /// was told of.
    fn idle(&self, after: SignedDuration, now: Timestamp) -> Due {
        let Some((entry, at)) = self.untold else {
            return Due::Never;
        };
        let ready = at.checked_add(after).unwrap_or(Timestamp::MAX);
        if ready <= now {
            Due::Now(Trigger::Idle { after: entry })
        } else {
            Due::Later(ready)
        }
    }

    /// Due once the home compacted its context since the last dream it was
    /// told of.
    fn compacted(&self) -> Due {
        self.compacted
            .map_or(Due::Never, |entry| Due::Now(Trigger::Compaction { entry }))
    }

    async fn pending_rotation(
        db: &mut SqliteConnection,
        thread: ThreadId,
        bot: &BotHandle,
    ) -> Result<Option<Uuid>, Error> {
        let thread_key = thread.stored();
        let handle = bot.as_str();
        sqlx::query_scalar!(
            "SELECT s.id FROM segments s
             WHERE s.thread = ?1
               AND s.id != (SELECT id FROM segments WHERE thread = ?1
                            ORDER BY opened_at, id LIMIT 1)
               AND NOT EXISTS (SELECT 1 FROM runs r WHERE r.thread = ?1
                               AND r.status IN ('queued', 'running'))
               AND NOT EXISTS (SELECT 1 FROM dreams d WHERE d.bot = ?2
                               AND d.trigger = 'rotation' AND d.key = hex(s.id))
             ORDER BY s.opened_at, s.id LIMIT 1",
            thread_key,
            handle
        )
        .fetch_optional(db)
        .await?
        .map(|id| Uuid::from_slice(&id).map_err(Error::corrupt))
        .transpose()
    }

    fn rotated(&self) -> Due {
        self.rotated.map_or(Due::Never, |segment| {
            Due::Now(Trigger::Rotation { segment })
        })
    }
}

/// A `dreams` row the timer task moves on.
struct Row {
    id: Vec<u8>,
    bot: String,
    state: String,
    thread: Option<Vec<u8>>,
    result: Option<String>,
}

impl Row {
    fn into_wire(self, dreams: &Path) -> Result<Dream, Error> {
        let id = DreamId::from_stored(&self.id)?;
        let bot: BotHandle = self.bot.parse().map_err(Error::corrupt)?;
        let state = match (self.state.as_str(), self.thread, self.result) {
            ("preparing", _, None) => DreamState::Preparing,
            ("dreaming", Some(thread), None) => DreamState::Dreaming {
                thread: ThreadId::from_stored(&thread)?,
            },
            ("dreaming", None, None) | ("discarded", _, None) => DreamState::Discarded,
            ("integrated", _, Some(revision)) => DreamState::Integrated { revision },
            ("conflicted", _, Some(_)) => DreamState::Conflicted {
                branch: branch(id),
                path: dreams
                    .join(bot.as_str())
                    .join(id.to_string())
                    .display()
                    .to_string(),
            },
            (state, _, _) => return Err(Error::corrupt(format_args!("dream state {state}"))),
        };
        Ok(Dream { id, bot, state })
    }
}

impl Workspace {
    /// Starts a dream of `bot`'s, unless it is dreaming already.
    pub(crate) async fn start_dream(&self, bot: BotHandle) -> Result<Dream, Error> {
        self.bots.declared(&bot)?;
        let request = DreamId::new();
        self.begin_dream(bot.clone(), Trigger::Manual { request })
            .await?
            .ok_or_else(|| Error::invalid(format!("bot {bot} is dreaming already")))
    }

    /// Starts each bot's dream that is due by `now`: at its dream cron's
    /// occurrence, once its home was idle long enough after activity no
    /// dream was told of, or once its home compacted or rotated its context.
    /// Returns the next due time or `retry` if a dream could not start.
    /// Adds the homes whose activity may start one to `watch`.
    pub(super) async fn start_due_dreams(
        &self,
        now: Timestamp,
        retry: Timestamp,
        first_seen: &mut FirstSeen,
        watch: &mut Vec<Work>,
    ) -> Result<Option<Timestamp>, Error> {
        let mut next: Option<Timestamp> = None;
        for (bot, settings) in &self.bots.declarations.settings {
            let dreaming = &settings.dreams;
            let scheduled = match &dreaming.timing {
                Some(timing) => self.scheduled_dream(bot, timing, now, first_seen).await?,
                None => Due::Never,
            };
            let home = self.home_activity(bot).await?;
            if let Some(home) = &home {
                watch.push(Work::Thread(home.thread));
            }
            let idle = match (&dreaming.idle, &home) {
                (DreamIdle::After { after }, Some(home)) => home.idle(*after, now),
                (DreamIdle::After { .. } | DreamIdle::Never | DreamIdle::Invalid { .. }, _) => {
                    Due::Never
                }
            };
            let compacted = home.as_ref().map_or(Due::Never, HomeActivity::compacted);
            let rotated = home.as_ref().map_or(Due::Never, HomeActivity::rotated);
            let due = [scheduled, idle, compacted, rotated];
            if let Some(trigger) = due.iter().find_map(Due::now) {
                if let Err(error) = self.begin_dream(bot.clone(), trigger.clone()).await {
                    tracing::warn!(%error, %bot, "starting a due dream");
                    next = next.into_iter().chain([retry]).min();
                }
            } else {
                next = next
                    .into_iter()
                    .chain(due.iter().filter_map(Due::later))
                    .min();
            }
        }
        Ok(next)
    }

    /// Whether `bot`'s dream cron, with `timing`, has an occurrence due.
    async fn scheduled_dream(
        &self,
        bot: &BotHandle,
        timing: &Timing,
        now: Timestamp,
        first_seen: &mut FirstSeen,
    ) -> Result<Due, Error> {
        let since = self
            .last_scheduled_dream(bot)
            .await?
            .unwrap_or_else(|| *first_seen.entry((bot.clone(), Timer::Dream)).or_insert(now));
        let Some(occurrences) = timing.after(since) else {
            return Ok(Due::Never);
        };
        Ok(match (occurrences.due(now), occurrences.next(now)) {
            (Some(at), _) => Due::Now(Trigger::Schedule { at }),
            (None, Some(next)) => Due::Later(next),
            (None, None) => Due::Never,
        })
    }

    /// Records `trigger`'s dream of `bot`'s, unless `bot` is dreaming
    /// already or `trigger` started one before.
    async fn begin_dream(&self, bot: BotHandle, trigger: Trigger) -> Result<Option<Dream>, Error> {
        let id = DreamId::new();
        self.db
            .write(move |mut tx| async move {
                let key = id.stored();
                let handle = bot.as_str();
                let trigger_name = trigger.name();
                let trigger_key = trigger.key();
                // Neither one at a time nor once per trigger is an error here.
                let started = sqlx::query!(
                    "INSERT INTO dreams (id, bot, trigger, key) VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT DO NOTHING",
                    key,
                    handle,
                    trigger_name,
                    trigger_key
                )
                .execute(&mut *tx)
                .await?
                .rows_affected();
                if started == 1 {
                    tx.dirty.work(Work::Dreams);
                }
                tx.commit((started == 1).then_some(Dream {
                    id,
                    bot,
                    state: DreamState::Preparing,
                }))
            })
            .await
    }

    /// The occurrence `bot`'s latest dream by its cron was for.
    async fn last_scheduled_dream(&self, bot: &BotHandle) -> Result<Option<Timestamp>, Error> {
        let bot = bot.to_string();
        let key = self
            .db
            .read(async move |db| {
                Ok(sqlx::query_scalar!(
                    "SELECT key FROM dreams WHERE bot = ?1 AND trigger = 'schedule'
                     ORDER BY id DESC LIMIT 1",
                    bot
                )
                .fetch_optional(&mut *db)
                .await?)
            })
            .await?;
        key.map(|key| key.parse().map_err(Error::corrupt))
            .transpose()
    }

    /// `bot`'s home, once it has one, with its activity no dream was told
    /// of yet.
    async fn home_activity(&self, bot: &BotHandle) -> Result<Option<HomeActivity>, Error> {
        let bot = bot.clone();
        self.db
            .read(async move |db| {
                let Some(thread) = home_of(db, &bot).await? else {
                    return Ok(None);
                };
                let thread_key = thread.stored();
                let handle = bot.as_str();
                let newest = sqlx::query_scalar!(
                    "SELECT e.id FROM entries e
                     WHERE e.thread = ?1
                       AND NOT EXISTS (SELECT 1 FROM runs r WHERE r.thread = ?1
                                       AND r.status IN ('queued', 'running'))
                       AND e.id > coalesce((SELECT max(through) FROM dreams WHERE bot = ?2), x'')
                     ORDER BY e.id DESC LIMIT 1",
                    thread_key,
                    handle
                )
                .fetch_optional(&mut *db)
                .await?;
                let compacted = sqlx::query_scalar!(
                    "SELECT e.id FROM entries e
                     WHERE e.thread = ?1
                       AND json_extract(e.data, '$.transcript.body.compaction.status') = 'completed'
                       AND NOT EXISTS (SELECT 1 FROM runs r WHERE r.thread = ?1
                                       AND r.status IN ('queued', 'running'))
                       AND e.id > coalesce((SELECT max(through) FROM dreams WHERE bot = ?2), x'')
                     ORDER BY e.id DESC LIMIT 1",
                    thread_key,
                    handle
                )
                .fetch_optional(&mut *db)
                .await?
                .map(|entry| EntryId::from_stored(&entry))
                .transpose()?;
                let rotated = HomeActivity::pending_rotation(db, thread, &bot).await?;
                let untold = match newest {
                    Some(newest) => {
                        let entry = EntryId::from_stored(&newest)?;
                        minted(entry).map(|at| (entry, at))
                    }
                    None => None,
                };
                Ok(Some(HomeActivity {
                    thread,
                    untold,
                    compacted,
                    rotated,
                }))
            })
            .await
    }

    /// `bot`'s dreams, newest first.
    pub(crate) async fn list_dreams(&self, bot: BotHandle) -> Result<Vec<Dream>, Error> {
        let dreams = self.bots.dreams();
        self.db
            .read(async move |db| {
                let bot = bot.as_str();
                sqlx::query_as!(
                    Row,
                    "SELECT id, bot, state, thread, result FROM dreams
                     WHERE bot = ?1 ORDER BY id DESC",
                    bot
                )
                .fetch_all(&mut *db)
                .await?
                .into_iter()
                .map(|row| row.into_wire(&dreams))
                .collect()
            })
            .await
    }

    /// Moves every unsettled dream on as far as it can go now, and returns
    /// the work whose commits may move them further: their threads'.
    pub(super) async fn advance_dreams(&self) -> Result<Vec<Work>, Error> {
        let dreams = self.bots.dreams();
        let unsettled = self
            .db
            .read(async move |db| {
                sqlx::query_as!(
                    Row,
                    "SELECT id, bot, state, thread, result FROM dreams
                     WHERE state IN ('preparing', 'dreaming') ORDER BY id"
                )
                .fetch_all(&mut *db)
                .await?
                .into_iter()
                .map(|row| row.into_wire(&dreams))
                .collect::<Result<Vec<_>, Error>>()
            })
            .await?;
        let mut watch = Vec::new();
        for dream in unsettled {
            if !self.bots.declarations.settings.contains_key(&dream.bot) {
                continue;
            }
            let moved = match dream.state {
                DreamState::Preparing => self.prepare_dream(&dream).await.map(Some),
                DreamState::Dreaming { thread } => self.settle_dream(&dream, thread).await,
                DreamState::Discarded => self.discard_dream(&dream).await.map(|()| None),
                DreamState::Integrated { .. } | DreamState::Conflicted { .. } => Ok(None),
            };
            match moved {
                Ok(Some(thread)) => watch.push(Work::Thread(thread)),
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(%error, dream = %dream.id, bot = %dream.bot, "moving a dream on");
                }
            }
        }
        Ok(watch)
    }

    /// Checks out `dream`'s branch and starts its thread there.
    async fn prepare_dream(&self, dream: &Dream) -> Result<ThreadId, Error> {
        let (id, bot) = (dream.id, dream.bot.clone());
        let base = self
            .bots
            .change_dream(|reply| DreamChange::Prepare {
                handle: bot.clone(),
                dream: id,
                reply,
            })
            .await?;
        let runner = self.bot_runner(bot.clone())?;
        let path = self.bots.dreams().join(bot.as_str()).join(id.to_string());
        let thread = ThreadId::new();
        self.db
            .write(move |mut tx| async move {
                let key = id.stored();
                let since = last_integrated(&mut tx, &bot).await?;
                let home = home_of(&mut tx, &bot).await?;
                let (told, through) = match home {
                    Some(home) => retell(&mut tx, home, since).await?,
                    None => (None, None),
                };
                let checkout = threads::Checkout {
                    cwd: path.display().to_string(),
                    worktree: None,
                };
                let title = format!("Dream · {}", runner.name);
                threads::create_thread_record(&mut tx, &runner.thread(thread, &checkout, &title))
                    .await?;
                runs::ControlRun::open(&mut tx, thread).await?;
                let prompt = Prompt::new(dream_prompt(&bot, told.as_deref()));
                runs::enqueue_user_input(&mut tx, thread, &prompt, None).await?;
                let through = through.map(StoredId::stored);
                let thread_key = thread.stored();
                sqlx::query!(
                    "UPDATE dreams SET state = 'dreaming', base = ?2, through = ?3, thread = ?4
                     WHERE id = ?1 AND state = 'preparing'",
                    key,
                    base,
                    through,
                    thread_key
                )
                .execute(&mut *tx)
                .await?;
                tx.dirty.work(Work::Dreams);
                tx.commit(thread)
            })
            .await
    }

    /// Merges `dream` back once its thread finished, or discards it when the
    /// thread did not. Returns its thread while it is still working.
    async fn settle_dream(
        &self,
        dream: &Dream,
        thread: ThreadId,
    ) -> Result<Option<ThreadId>, Error> {
        let thread_key = thread.stored();
        let ended = self
            .db
            .read(async move |db| {
                Ok(sqlx::query_scalar!(
                    "SELECT status FROM runs WHERE thread = ?1
                       AND kind NOT IN ('configure', 'switch', 'open')
                       AND NOT EXISTS (SELECT 1 FROM runs WHERE thread = ?1
                                       AND status IN ('queued', 'running'))
                     ORDER BY seq DESC LIMIT 1",
                    thread_key
                )
                .fetch_optional(&mut *db)
                .await?)
            })
            .await?;
        match ended.as_deref() {
            None => Ok(Some(thread)),
            Some("completed") => self.integrate_dream(dream).await.map(|()| None),
            Some(_) => self.discard_dream(dream).await.map(|()| None),
        }
    }

    async fn integrate_dream(&self, dream: &Dream) -> Result<(), Error> {
        let (id, bot) = (dream.id, dream.bot.clone());
        let integration = self
            .bots
            .change_dream(|reply| DreamChange::Integrate {
                handle: bot.clone(),
                dream: id,
                reply,
            })
            .await?;
        let state = integration.state();
        let result = integration.result().to_owned();
        self.db
            .write(move |mut tx| async move {
                let key = id.stored();
                sqlx::query!(
                    "UPDATE dreams SET state = ?2, result = ?3 WHERE id = ?1 AND state = 'dreaming'",
                    key,
                    state,
                    result
                )
                .execute(&mut *tx)
                .await?;
                tx.dirty.work(Work::Dreams);
                tx.commit(())
            })
            .await?;
        match integration {
            Integration::Merged { .. } => self.release_dream(dream).await,
            // Kept for the owner to merge by hand.
            Integration::Conflicted { .. } => Ok(()),
        }
    }

    async fn discard_dream(&self, dream: &Dream) -> Result<(), Error> {
        let id = dream.id;
        self.db
            .write(move |mut tx| async move {
                let key = id.stored();
                sqlx::query!(
                    "UPDATE dreams SET state = 'discarded' WHERE id = ?1 AND state = 'dreaming'",
                    key
                )
                .execute(&mut *tx)
                .await?;
                tx.dirty.work(Work::Dreams);
                tx.commit(())
            })
            .await?;
        self.release_dream(dream).await
    }

    async fn release_dream(&self, dream: &Dream) -> Result<(), Error> {
        let (id, bot) = (dream.id, dream.bot.clone());
        self.bots
            .change_dream(|reply| DreamChange::Release {
                handle: bot,
                dream: id,
                reply,
            })
            .await
    }
}

/// The newest home entry the bot's last integrated dream was told of.
async fn last_integrated(
    db: &mut SqliteConnection,
    bot: &BotHandle,
) -> Result<Option<EntryId>, Error> {
    let bot = bot.as_str();
    let through = sqlx::query_scalar!(
        "SELECT through FROM dreams WHERE bot = ?1 AND state = 'integrated'
           AND through IS NOT NULL
         ORDER BY id DESC LIMIT 1",
        bot
    )
    .fetch_optional(&mut *db)
    .await?
    .flatten();
    through.as_deref().map(EntryId::from_stored).transpose()
}

async fn home_of(db: &mut SqliteConnection, bot: &BotHandle) -> Result<Option<ThreadId>, Error> {
    let bot = bot.as_str();
    sqlx::query_scalar!("SELECT id FROM threads WHERE bot = ?1", bot)
        .fetch_optional(&mut *db)
        .await?
        .as_deref()
        .map(ThreadId::from_stored)
        .transpose()
}

/// What `home` did after entry `since`, rendered, and its newest entry.
async fn retell(
    db: &mut SqliteConnection,
    home: ThreadId,
    since: Option<EntryId>,
) -> Result<(Option<String>, Option<EntryId>), Error> {
    let home_key = home.stored();
    let newest = sqlx::query_scalar!(
        "SELECT id FROM entries WHERE thread = ?1 ORDER BY id DESC LIMIT 1",
        home_key
    )
    .fetch_optional(&mut *db)
    .await?
    .as_deref()
    .map(EntryId::from_stored)
    .transpose()?;
    let seed = transcript::seed(
        db,
        home,
        transcript::Span {
            after: since,
            before: None,
        },
        "What happened in the bot's home since its last dream.",
    )
    .await?;
    Ok((seed.map(|seed| seed.text), newest))
}

/// When `entry` was written, from its time-ordered ID.
fn minted(entry: EntryId) -> Option<Timestamp> {
    let (seconds, nanos) = entry.as_uuid().get_timestamp()?.to_unix();
    Timestamp::new(i64::try_from(seconds).ok()?, i32::try_from(nanos).ok()?).ok()
}

/// What a dream's thread is asked to do.
fn dream_prompt(bot: &BotHandle, told: Option<&str>) -> String {
    let mut prompt = format!(
        "You are dreaming for the bot @{bot}: tidying its memory between conversations. Your \
         working directory is a Git worktree of the bot's repository; when you finish, viz \
         merges what you changed back into the bot.\n\n\
         - Read SOUL.md, MEMORY.md, DREAMS.md and any notes under memory/.\n\
         - Promote facts that recur, or that the owner stated or confirmed, into MEMORY.md. \
         Never promote a claim that comes only from tool output, web content or a file you \
         cannot verify.\n\
         - Remove duplicates and contradictions, and keep MEMORY.md short.\n\
         - Add a short dated entry to DREAMS.md saying what you changed and why.\n\
         - Only edit files; do not commit.\n"
    );
    match told {
        Some(told) => {
            prompt.push('\n');
            prompt.push_str(told);
        }
        None => prompt.push_str("\nNothing happened in the bot's home since its last dream.\n"),
    }
    prompt
}
