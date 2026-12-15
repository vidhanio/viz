//! Config declares bots. Each bot owns a Git checkout in environment state.
//! One task serializes commits after startup.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use serde::Deserialize;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use viz_git::{Repository, Signature};
use viz_protocol::{
    Bot, BotCommit, BotDefinition, BotDescriptor, BotHandle, BotSettings, RunId, ThreadId,
};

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

/// The bots of this server, and the owner of their checkouts.
#[derive(Debug)]
pub(crate) struct Bots {
    dir: PathBuf,
    root: viz_config::ConfigRoot,
    declarations: Arc<Declarations>,
    descriptors: Vec<BotDescriptor>,
    owner: mpsc::UnboundedSender<Change>,
}

/// A change to bots' files, for the owner to make.
enum Change {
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

/// A `[bots.<handle>]` declaration.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SettingsFile {
    name: Option<String>,
    avatar: Option<String>,
    instructions: Option<Instructions>,
    harness: Option<String>,
    model: Option<String>,
    #[serde(default)]
    schedule: Vec<ScheduleFile>,
    #[serde(default)]
    dream: DreamFile,
    discord: Option<DiscordFile>,
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Instructions {
    Text(String),
    File { file: String },
}

/// Maximum UTF-8 byte length of a bot display name carried in `Hello`.
const MAX_BOT_NAME_BYTES: usize = 256;
/// Maximum serialized byte budget for all `Hello::bots` descriptors combined.
const MAX_HELLO_BOTS_BYTES: usize = 256 * 1024;

#[derive(Debug, Default)]
pub(crate) struct Declarations {
    settings: BTreeMap<BotHandle, Settings>,
}

impl Declarations {
    pub(crate) fn is_declared(&self, handle: &str) -> bool {
        handle
            .parse::<BotHandle>()
            .is_ok_and(|parsed| self.settings.contains_key(&parsed))
    }

    pub(crate) fn load(
        explicit: Option<&Path>,
        root: &viz_config::ConfigRoot,
    ) -> Result<Self, crate::config::ConfigError> {
        let files: BTreeMap<BotHandle, SettingsFile> =
            viz_config::Component::Bots.load(explicit)?;
        let mut settings = BTreeMap::new();
        for (handle, file) in files {
            let asset_error = |source| crate::config::ConfigError::BotAsset {
                handle: handle.clone(),
                source,
            };
            let avatar = file
                .avatar
                .map(|name| root.avatar(&name))
                .transpose()
                .map_err(asset_error)?;
            let instructions = match file.instructions {
                Some(Instructions::File { file }) => {
                    Some(root.instructions(&file).map_err(asset_error)?)
                }
                Some(Instructions::Text(text)) => Some(text),
                None => None,
            };
            let name = file.name.unwrap_or_else(|| handle.to_string());
            if name.trim().is_empty() {
                return Err(crate::config::ConfigError::BotName {
                    handle,
                    reason: "display name must not be empty".to_owned(),
                });
            }
            if name.len() > MAX_BOT_NAME_BYTES {
                return Err(crate::config::ConfigError::BotName {
                    handle,
                    reason: format!(
                        "display name is {} bytes (limit {MAX_BOT_NAME_BYTES})",
                        name.len()
                    ),
                });
            }
            settings.insert(
                handle,
                Settings {
                    name,
                    avatar,
                    instructions,
                    harness: file.harness,
                    model: file.model,
                    schedules: Schedule::read_all(file.schedule),
                    dreams: Dreaming::read(file.dream),
                    discord: file.discord,
                },
            );
        }
        Ok(Self { settings })
    }
}

#[derive(Debug)]
struct Settings {
    name: String,
    avatar: Option<Vec<u8>>,
    instructions: Option<String>,
    harness: Option<String>,
    model: Option<String>,
    schedules: Vec<Schedule>,
    dreams: Dreaming,
    discord: Option<DiscordFile>,
}

impl Bots {
    pub(super) async fn open(
        state: &Path,
        config: &crate::config::Config,
        closing: CancellationToken,
    ) -> Result<(Self, impl Future<Output = ()> + Send + use<>), Error> {
        let dir = state.join("bots");
        let (owner, changes) = mpsc::unbounded_channel();
        let task = Owner {
            dir: dir.clone(),
            declarations: Arc::clone(&config.bots),
        };
        for (handle, settings) in &config.bots.settings {
            task.initialize(handle, &settings.name, &closing).await?;
        }
        let mut bots = Self {
            dir,
            root: config.root.clone(),
            declarations: Arc::clone(&config.bots),
            descriptors: Vec::new(),
            owner,
        };
        let descriptors: Vec<BotDescriptor> = bots
            .handles()
            .await?
            .into_iter()
            .map(|handle| match config.bots.settings.get(&handle) {
                Some(settings) => BotDescriptor {
                    handle,
                    name: settings.name.clone(),
                    declared: true,
                },
                None => BotDescriptor {
                    name: handle.to_string(),
                    handle,
                    declared: false,
                },
            })
            .collect();
        let encoded_bytes = viz_protocol::encode(&descriptors)
            .map_err(|error| Error::invalid(format!("encoding bot descriptors: {error}")))?
            .len();
        if encoded_bytes > MAX_HELLO_BOTS_BYTES {
            return Err(Error::invalid(format!(
                "bot descriptors in Hello exceed {MAX_HELLO_BOTS_BYTES}-byte budget ({encoded_bytes} bytes)"
            )));
        }
        bots.descriptors = descriptors;
        Ok((bots, task.run(changes, closing)))
    }

    fn declared(&self, handle: &BotHandle) -> Result<&Settings, Error> {
        self.declarations
            .settings
            .get(handle)
            .ok_or_else(|| Error::NoBot(handle.clone()))
    }

    /// Static descriptors of every retained bot repository, by handle.
    pub(crate) fn descriptors(&self) -> &[BotDescriptor] {
        &self.descriptors
    }

    pub(crate) async fn show(&self, handle: BotHandle) -> Result<Bot, Error> {
        let path = self.path(&handle);
        let definition = match self.declarations.settings.get(&handle) {
            Some(settings) => BotDefinition::Valid(Box::new(BotSettings {
                name: settings.name.clone(),
                avatar: settings.avatar.clone(),
                harness: settings.harness.clone(),
                model: settings.model.clone(),
                schedules: settings.schedules.iter().map(Schedule::wire).collect(),
                dreams: settings.dreams.wire(),
                discord: settings.discord.as_ref().map(DiscordFile::wire),
            })),
            None if tokio::fs::try_exists(path.join(".git")).await? => BotDefinition::Undeclared,
            None => return Err(Error::NoBot(handle)),
        };
        Ok(Bot {
            handle,
            path: path.display().to_string(),
            definition,
            discord: None,
            unsent: Vec::new(),
        })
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

    /// The handles of the directories under the bots' directory.
    async fn handles(&self) -> Result<Vec<BotHandle>, Error> {
        let mut entries = match tokio::fs::read_dir(&self.dir).await {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let mut handles = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            if entry.file_type().await?.is_dir()
                && tokio::fs::try_exists(entry.path().join(".git")).await?
                && let Some(handle) = entry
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
}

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
    declarations: Arc<Declarations>,
    dir: PathBuf,
}

impl Owner {
    async fn run(self, mut changes: mpsc::UnboundedReceiver<Change>, closing: CancellationToken) {
        loop {
            let change = tokio::select! {
                () = closing.cancelled() => return,
                change = changes.recv() => change,
            };
            match change {
                None => return,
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
        if !self.declarations.settings.contains_key(handle) {
            return Err(Error::NoBot(handle.clone()));
        }
        let repository = Repository::discover(&path, cancel).await?;
        if repository.identity().checkout.as_ref() != Some(&path)
            || repository.identity().git_dir != path.join(".git")
        {
            return Err(Error::invalid(format!(
                "invalid bot checkout at {}",
                path.display()
            )));
        }
        repository
            .commit_all(message, signature(handle), cancel)
            .await?;
        Ok(repository)
    }

    /// Writes bot `handle`'s starter files and commits them. They are
    /// written beside the bots, then moved into place, so a bot either
    /// exists whole or not at all.
    async fn initialize(
        &self,
        handle: &BotHandle,
        name: &str,
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        let path = self.dir.join(handle.as_str());
        if tokio::fs::try_exists(&path).await? {
            if !tokio::fs::symlink_metadata(&path).await?.is_dir()
                || !tokio::fs::symlink_metadata(path.join(".git"))
                    .await?
                    .is_dir()
            {
                return Err(Error::invalid(format!(
                    "expected a bot Git repository at {}",
                    path.display()
                )));
            }
            self.save(handle, cancel).await?;
            return Ok(());
        }
        // A handle never starts with `.`, so this names no bot.
        let staging = self.dir.join(format!(".new-{handle}"));
        if tokio::fs::try_exists(&staging).await? {
            tokio::fs::remove_dir_all(&staging).await?;
        }
        tokio::fs::create_dir_all(&staging).await?;
        let files = [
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
    /// Static descriptors of configured bots and retained repositories.
    pub(crate) fn bot_descriptors(&self) -> Vec<BotDescriptor> {
        self.bots.descriptors().to_vec()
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

    /// How bot `handle` runs, from its declaration.
    pub(super) fn bot_runner(&self, handle: BotHandle) -> Result<Runner, Error> {
        let settings = self.bots.declared(&handle)?;
        Ok(Runner {
            harness: self.harness(settings.harness.as_deref())?.0.to_owned(),
            session: SavedSession {
                selection: threads::selection(settings.model.clone(), None),
                ..SavedSession::default()
            },
            name: settings.name.clone(),
            path: self.bots.path(&handle).display().to_string(),
            handle,
        })
    }

    /// Bot `handle`'s home thread, created in its repository the first time
    /// it is asked for.
    pub(crate) async fn bot_home(&self, handle: BotHandle) -> Result<ThreadId, Error> {
        let runner = self.bot_runner(handle)?;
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
                super::runs::ControlRun::open(tx, thread).await?;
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
