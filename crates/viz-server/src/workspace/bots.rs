//! Bots' repositories under `<data dir>/bots/<handle>/`.
//!
//! A bot is a directory holding `bot.toml`, read whenever it is asked for:
//! the files are the truth, so nothing about a bot is stored in SQLite. Every
//! change to a bot's files becomes a commit, so its history is the undo. One
//! owner task makes every commit, so changes to one checkout never race.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use serde::Deserialize;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use viz_git::{Repository, Signature};
use viz_protocol::{Bot, BotCommit, BotDefinition, BotHandle, BotSettings, RunId, ThreadId};

use self::{
    dreams::{DreamFile, Dreaming},
    platforms::DiscordFile,
    schedules::{Schedule, ScheduleFile},
};
use super::{
    StoredId as _, Workspace,
    threads::{self, Checkout, NewThread, SavedSession},
};
use crate::{error::Error, rpc::CallCtx};

pub(super) mod context;
mod dreams;
pub(in crate::workspace) mod outbox;
pub(crate) mod platforms;
pub(in crate::workspace) mod reactions;
pub(crate) mod reminders;
mod replies;
mod schedules;
mod timers;

/// The file that makes a directory a bot.
const SETTINGS: &str = "bot.toml";

/// The bots of this server, and the owner of their checkouts.
#[derive(Debug)]
pub(crate) struct Bots {
    dir: PathBuf,
    /// The owner's profile every bot on this machine is told: `USER.md`.
    profile: PathBuf,
    owner: mpsc::UnboundedSender<Change>,
}

/// A change to bots' files, for the owner to make.
enum Change {
    Create {
        handle: BotHandle,
        name: String,
        reply: oneshot::Sender<Result<(), Error>>,
    },
    Revert {
        handle: BotHandle,
        revision: String,
        reply: oneshot::Sender<Result<BotCommit, Error>>,
    },
    /// Commits what changed in the bot's files, with `message`.
    Commit {
        handle: BotHandle,
        message: String,
        reply: oneshot::Sender<Result<(), Error>>,
    },
    /// Reads the revision at `HEAD`, after committing outstanding edits so
    /// it holds them.
    Head {
        handle: BotHandle,
        reply: oneshot::Sender<Result<String, Error>>,
    },
    /// Reads the latest `limit` commits, after committing outstanding
    /// edits so the history shows them.
    History {
        handle: BotHandle,
        limit: usize,
        reply: oneshot::Sender<Result<Vec<BotCommit>, Error>>,
    },
    Dream(dreams::DreamChange),
}

/// `bot.toml` as the bot's files spell it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SettingsFile {
    name: Option<String>,
    harness: Option<String>,
    model: Option<String>,
    #[serde(default)]
    schedule: Vec<ScheduleFile>,
    #[serde(default)]
    dream: DreamFile,
    discord: Option<DiscordFile>,
}

/// A bot's `bot.toml`, read.
struct Definition {
    handle: BotHandle,
    path: PathBuf,
    settings: Result<Settings, toml::de::Error>,
}

/// A bot's settings, its schedules read.
struct Settings {
    name: String,
    harness: Option<String>,
    model: Option<String>,
    schedules: Vec<Schedule>,
    dreams: Dreaming,
    discord: Option<DiscordFile>,
}

impl Definition {
    fn wire(&self) -> Bot {
        Bot {
            handle: self.handle.clone(),
            path: self.path.display().to_string(),
            definition: match &self.settings {
                Ok(settings) => BotDefinition::Valid(BotSettings {
                    name: settings.name.clone(),
                    harness: settings.harness.clone(),
                    model: settings.model.clone(),
                    schedules: settings.schedules.iter().map(Schedule::wire).collect(),
                    dreams: settings.dreams.wire(),
                    discord: settings.discord.as_ref().map(DiscordFile::wire),
                }),
                Err(error) => BotDefinition::Invalid {
                    error: error.to_string(),
                },
            },
            discord: None,
            unsent: Vec::new(),
        }
    }
}

impl Bots {
    /// The bots under `data_dir`, and their owner, which first commits any
    /// edits left uncommitted, then makes changes until `closing`.
    pub(super) fn new(
        data_dir: &Path,
        closing: CancellationToken,
    ) -> (Self, impl Future<Output = ()> + Send + use<>) {
        let dir = data_dir.join("bots");
        let (owner, changes) = mpsc::unbounded_channel();
        let owner_task = Owner { dir: dir.clone() }.run(changes, closing);
        let profile = data_dir.join("USER.md");
        (
            Self {
                dir,
                profile,
                owner,
            },
            owner_task,
        )
    }

    /// Every bot, by handle.
    pub(crate) async fn list(&self) -> Result<Vec<Bot>, Error> {
        let mut bots = Vec::new();
        for handle in self.handles().await? {
            if let Some(bot) = self.read(handle).await? {
                bots.push(bot);
            }
        }
        Ok(bots)
    }

    /// The bot `handle`.
    pub(crate) async fn show(&self, handle: BotHandle) -> Result<Bot, Error> {
        let missing = handle.clone();
        self.read(handle).await?.ok_or(Error::NoBot(missing))
    }

    /// Creates the bot `handle` with starter files, committed.
    pub(crate) async fn create(&self, handle: BotHandle, name: String) -> Result<Bot, Error> {
        let created = handle.clone();
        self.ask(|reply| Change::Create {
            handle: created,
            name,
            reply,
        })
        .await?;
        self.show(handle).await
    }

    /// The latest `limit` commits of bot `handle`, newest first.
    pub(crate) async fn history(
        &self,
        handle: BotHandle,
        limit: usize,
    ) -> Result<Vec<BotCommit>, Error> {
        self.ask(|reply| Change::History {
            handle,
            limit,
            reply,
        })
        .await
    }

    /// Undoes `revision` of bot `handle` with a commit of its inverse.
    pub(crate) async fn revert(
        &self,
        handle: BotHandle,
        revision: String,
    ) -> Result<BotCommit, Error> {
        self.ask(|reply| Change::Revert {
            handle,
            revision,
            reply,
        })
        .await
    }

    /// Commits what changed in bot `handle`'s files, with `message`.
    async fn commit(&self, handle: BotHandle, message: String) -> Result<(), Error> {
        self.ask(|reply| Change::Commit {
            handle,
            message,
            reply,
        })
        .await
    }

    /// Bot `handle`'s revision at `HEAD`, with every edit committed.
    pub(super) async fn head(&self, handle: BotHandle) -> Result<String, Error> {
        self.ask(|reply| Change::Head { handle, reply }).await
    }

    /// Bot `handle`'s repository.
    pub(super) fn path(&self, handle: &BotHandle) -> PathBuf {
        self.dir.join(handle.as_str())
    }

    /// Where bots' dreams are checked out, beside the bots: its name starts
    /// with `.`, which no bot's does.
    fn dreams(&self) -> PathBuf {
        self.dir.join(".dreams")
    }

    /// The owner's profile, `USER.md`.
    pub(super) fn profile(&self) -> PathBuf {
        self.profile.clone()
    }

    /// Has the owner make `change`, and returns its outcome.
    async fn ask<T>(
        &self,
        change: impl FnOnce(oneshot::Sender<Result<T, Error>>) -> Change,
    ) -> Result<T, Error> {
        let stopping = || Error::unavailable("the server is stopping");
        let (reply, outcome) = oneshot::channel();
        self.owner
            .send(change(reply))
            .map_err(|_closed| stopping())?;
        outcome.await.map_err(|_dropped| stopping())?
    }

    /// The bot `handle`, when its directory holds a `bot.toml`.
    async fn read(&self, handle: BotHandle) -> Result<Option<Bot>, Error> {
        Ok(self
            .definition(handle)
            .await?
            .as_ref()
            .map(Definition::wire))
    }

    /// Every bot's settings, read now; a bot whose `bot.toml` cannot be
    /// read is left out.
    async fn settings(&self) -> Result<Vec<(BotHandle, Settings)>, Error> {
        let mut all = Vec::new();
        for handle in self.handles().await? {
            if let Some(Definition {
                settings: Ok(settings),
                ..
            }) = self.definition(handle.clone()).await?
            {
                all.push((handle, settings));
            }
        }
        Ok(all)
    }

    /// The handles of the directories under the bots' directory.
    async fn handles(&self) -> Result<Vec<BotHandle>, Error> {
        let mut entries = match tokio::fs::read_dir(&self.dir).await {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let mut handles = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            if let Some(handle) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse().ok())
            {
                handles.push(handle);
            }
        }
        handles.sort();
        Ok(handles)
    }

    /// Bot `handle`'s `bot.toml`, read, when its directory holds one.
    async fn definition(&self, handle: BotHandle) -> Result<Option<Definition>, Error> {
        let path = self.dir.join(handle.as_str());
        let text = match tokio::fs::read_to_string(path.join(SETTINGS)).await {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let settings = toml::from_str::<SettingsFile>(&text).map(|file| Settings {
            name: file.name.unwrap_or_else(|| handle.to_string()),
            harness: file.harness,
            model: file.model,
            schedules: Schedule::read_all(file.schedule),
            dreams: Dreaming::read(file.dream),
            discord: file.discord,
        });
        Ok(Some(Definition {
            handle,
            path,
            settings,
        }))
    }
}

/// How a bot runs, from its `bot.toml`.
pub(super) struct Runner {
    handle: BotHandle,
    name: String,
    /// The bot's repository.
    path: String,
    harness: String,
    session: SavedSession,
}

impl Runner {
    /// A new thread of this bot's, `id`, in `checkout`.
    fn thread<'a>(&'a self, id: ThreadId, checkout: &'a Checkout, title: &'a str) -> NewThread<'a> {
        NewThread {
            id,
            harness: &self.harness,
            checkout,
            project: None,
            parent: None,
            parent_environment: None,
            title: Some(title),
            additional_directories: &[],
            session: self.session.clone(),
            bot: None,
        }
    }
}

/// The task that makes every change to bots' files.
struct Owner {
    dir: PathBuf,
}

impl Owner {
    async fn run(self, mut changes: mpsc::UnboundedReceiver<Change>, closing: CancellationToken) {
        if let Err(error) = self.save_all(&closing).await {
            tracing::warn!(%error, "saving bots' uncommitted edits");
        }
        loop {
            let change = tokio::select! {
                () = closing.cancelled() => return,
                change = changes.recv() => change,
            };
            match change {
                None => return,
                Some(Change::Create {
                    handle,
                    name,
                    reply,
                }) => drop(reply.send(self.create(&handle, &name, &closing).await)),
                Some(Change::Revert {
                    handle,
                    revision,
                    reply,
                }) => drop(reply.send(self.revert(&handle, &revision, &closing).await)),
                Some(Change::Commit {
                    handle,
                    message,
                    reply,
                }) => drop(reply.send(self.commit(&handle, &message, &closing).await.map(drop))),
                Some(Change::Head { handle, reply }) => {
                    drop(reply.send(self.head(&handle, &closing).await));
                }
                Some(Change::History {
                    handle,
                    limit,
                    reply,
                }) => drop(reply.send(self.history(&handle, limit, &closing).await)),
                Some(Change::Dream(change)) => self.dream(change, &closing).await,
            }
        }
    }

    /// Commits edits made to any bot since its last commit, such as the
    /// user's own, or a bot's from a run the server stopped during.
    async fn save_all(&self, cancel: &CancellationToken) -> Result<(), Error> {
        let mut entries = match tokio::fs::read_dir(&self.dir).await {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        while let Some(entry) = entries.next_entry().await? {
            let Some(handle) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<BotHandle>().ok())
            else {
                continue;
            };
            if let Err(error) = self.save(&handle, cancel).await {
                tracing::warn!(%error, %handle, "saving a bot's uncommitted edits");
            }
        }
        Ok(())
    }

    /// Commits bot `handle`'s uncommitted edits, and returns its checkout.
    async fn save(
        &self,
        handle: &BotHandle,
        cancel: &CancellationToken,
    ) -> Result<Repository, Error> {
        self.commit(handle, "Save edits", cancel).await
    }

    /// Commits what changed in bot `handle`'s files with `message`, and
    /// returns its checkout.
    async fn commit(
        &self,
        handle: &BotHandle,
        message: &str,
        cancel: &CancellationToken,
    ) -> Result<Repository, Error> {
        let path = self.dir.join(handle.as_str());
        if !tokio::fs::try_exists(path.join(SETTINGS)).await? {
            return Err(Error::NoBot(handle.clone()));
        }
        let repository = Repository::discover(&path, cancel).await?;
        repository
            .commit_all(message, signature(handle), cancel)
            .await?;
        Ok(repository)
    }

    /// Writes bot `handle`'s starter files and commits them. They are
    /// written beside the bots, then moved into place, so a bot either
    /// exists whole or not at all.
    async fn create(
        &self,
        handle: &BotHandle,
        name: &str,
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        let path = self.dir.join(handle.as_str());
        if tokio::fs::try_exists(&path).await? {
            return Err(Error::BotExists(handle.clone()));
        }
        // A handle never starts with `.`, so this names no bot.
        let staging = self.dir.join(format!(".new-{handle}"));
        if tokio::fs::try_exists(&staging).await? {
            tokio::fs::remove_dir_all(&staging).await?;
        }
        tokio::fs::create_dir_all(&staging).await?;
        let name_line = toml::Value::String(name.to_owned());
        let files = [
            (
                SETTINGS,
                format!(
                    "name = {name_line}\n\
                     # The harness and model it runs on; the server's defaults when unset.\n\
                     # harness = \"claude\"\n\
                     # model = \"claude-opus-5-5\"\n\
                     \n\
                     # A prompt your home gets on a schedule. `tz` is the server's when unset.\n\
                     # [[schedule]]\n\
                     # name = \"morning\"\n\
                     # cron = \"0 9 * * 1-5\"\n\
                     # tz = \"America/Toronto\"\n\
                     # prompt = \"Check what needs me today.\"\n\
                     \n\
                     # When you dream: tidy your memory in a worktree that is merged back.\n\
                     # You dream once your home is idle this long after new activity\n\
                     # (\"never\" to turn it off), at each occurrence of `cron`, and\n\
                     # when your home compacts or rotates its context.\n\
                     # [dream]\n\
                     # after_idle = \"2h\"\n\
                     # cron = \"0 4 * * *\"\n\
                     # tz = \"America/Toronto\"\n\
                     \n\
                     # Your own Discord application, which takes direct messages from `owner`\n\
                     # (a Discord user ID) only. Keep the token out of this repository.\n\
                     # [discord]\n\
                     # token = {{ file = \"/run/secrets/discord-bot\" }}\n\
                     # owner = \"123456789012345678\"\n"
                ),
            ),
            (
                "SOUL.md",
                format!("# {name}\n\nWho you are, how you speak and what you care about.\n"),
            ),
            ("MEMORY.md", "# Memory\n".to_owned()),
            ("DREAMS.md", "# Dreams\n".to_owned()),
        ];
        for (file, contents) in files {
            tokio::fs::write(staging.join(file), contents).await?;
        }
        let repository = Repository::init(&staging, cancel).await?;
        repository
            .commit_all(&format!("Create {name}"), signature(handle), cancel)
            .await?;
        tokio::fs::rename(&staging, &path).await?;
        Ok(())
    }

    async fn head(&self, handle: &BotHandle, cancel: &CancellationToken) -> Result<String, Error> {
        self.save(handle, cancel)
            .await?
            .head(cancel)
            .await?
            .ok_or_else(|| Error::corrupt(format!("bot {handle} has no commits")))
    }

    async fn history(
        &self,
        handle: &BotHandle,
        limit: usize,
        cancel: &CancellationToken,
    ) -> Result<Vec<BotCommit>, Error> {
        let commits = self.save(handle, cancel).await?.log(limit, cancel).await?;
        Ok(commits.into_iter().map(commit).collect())
    }

    async fn revert(
        &self,
        handle: &BotHandle,
        revision: &str,
        cancel: &CancellationToken,
    ) -> Result<BotCommit, Error> {
        let repository = self.save(handle, cancel).await?;
        let reverted = repository
            .revert(revision, signature(handle), cancel)
            .await?;
        Ok(commit(reverted))
    }
}

/// Every commit to a bot's files is the bot's.
fn signature(handle: &BotHandle) -> Signature<'_> {
    Signature {
        name: handle.as_str(),
        email: "bot@viz.invalid",
    }
}

fn commit(commit: viz_git::Commit) -> BotCommit {
    BotCommit {
        revision: commit.revision,
        summary: commit.summary,
        at: commit.time,
    }
}

impl Workspace {
    /// Every bot, by handle, with how its connection is doing.
    pub(crate) async fn list_bots(&self) -> Result<Vec<Bot>, Error> {
        let mut bots = self.bots.list().await?;
        let mut connections = self.platforms.connections().await;
        for bot in &mut bots {
            bot.discord = connections.remove(&bot.handle);
            bot.unsent = self.unsent(&bot.handle).await?;
        }
        Ok(bots)
    }

    /// The bot `handle`, with how its connection is doing.
    pub(crate) async fn show_bot(&self, handle: BotHandle) -> Result<Bot, Error> {
        let mut bot = self.bots.show(handle).await?;
        bot.discord = self.platforms.connections().await.remove(&bot.handle);
        bot.unsent = self.unsent(&bot.handle).await?;
        Ok(bot)
    }

    /// The context `thread`'s agent calls its tools in: a bot's, when the
    /// thread is a bot's home.
    pub(crate) async fn agent(&self, thread: ThreadId) -> Result<CallCtx, Error> {
        let key = thread.stored();
        let bot = self
            .db
            .read(async move |db| {
                sqlx::query_scalar!("SELECT bot FROM threads WHERE id = ?1", key)
                    .fetch_optional(&mut *db)
                    .await?
                    .ok_or(Error::NoThread(thread))
            })
            .await?;
        let bot = bot
            .map(|bot| bot.parse())
            .transpose()
            .map_err(Error::corrupt)?;
        Ok(CallCtx::agent(thread, bot))
    }

    /// How bot `handle` runs, from its `bot.toml`.
    pub(super) async fn bot_runner(&self, handle: BotHandle) -> Result<Runner, Error> {
        let bot = self.bots.show(handle).await?;
        let settings = match bot.definition {
            BotDefinition::Valid(settings) => settings,
            BotDefinition::Invalid { error } => {
                return Err(Error::invalid(format!(
                    "bot {}'s bot.toml is invalid: {error}",
                    bot.handle
                )));
            }
        };
        Ok(Runner {
            harness: self.harness(settings.harness.as_deref())?.0.to_owned(),
            session: SavedSession {
                selection: threads::selection(settings.model, None),
                ..SavedSession::default()
            },
            name: settings.name,
            handle: bot.handle,
            path: bot.path,
        })
    }

    /// Bot `handle`'s home thread, created in its repository the first time
    /// it is asked for.
    pub(crate) async fn bot_home(&self, handle: BotHandle) -> Result<ThreadId, Error> {
        let runner = self.bot_runner(handle).await?;
        self.db
            .write(async move |tx| {
                let key = runner.handle.as_str();
                let home = sqlx::query_scalar!("SELECT id FROM threads WHERE bot = ?1", key)
                    .fetch_optional(&mut **tx)
                    .await?;
                if let Some(home) = home {
                    return ThreadId::from_stored(&home);
                }
                let thread = ThreadId::new();
                let checkout = Checkout {
                    cwd: runner.path.clone(),
                    worktree: None,
                };
                threads::create_thread_record(
                    tx,
                    &NewThread {
                        bot: Some(&runner.handle),
                        ..runner.thread(thread, &checkout, &runner.name)
                    },
                )
                .await?;
                threads::request_preparation(tx, thread).await?;
                Ok(thread)
            })
            .await
    }

    /// Commits what `thread`'s ending `run` changed in its bot's files, when
    /// it is a bot's home. A crash before the run settles leaves the commit,
    /// and startup saves anything a crash before it left uncommitted.
    pub(super) async fn commit_bot_run(self: &Arc<Self>, thread: ThreadId, run: RunId) {
        let key = thread.stored();
        let bot = self
            .db
            .read(async move |db| {
                Ok(
                    sqlx::query_scalar!("SELECT bot FROM threads WHERE id = ?1", key)
                        .fetch_optional(&mut *db)
                        .await?
                        .flatten(),
                )
            })
            .await;
        let handle = match bot.map(|bot| bot.map(|text| text.parse::<BotHandle>())) {
            Ok(Some(Ok(handle))) => handle,
            Ok(None) => return,
            Ok(Some(Err(error))) => {
                tracing::error!(%thread, %error, "a home thread names an invalid bot");
                return;
            }
            Err(error) => {
                tracing::warn!(%thread, %error, "reading a thread's bot");
                return;
            }
        };
        if let Err(error) = self.bots.commit(handle, format!("Run {run}")).await {
            tracing::warn!(%thread, %run, %error, "committing a bot's run");
        }
    }
}
