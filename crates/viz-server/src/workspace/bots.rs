//! Bots' repositories under `<data dir>/bots/<handle>/`.
//!
//! A bot is a directory holding `bot.toml`, read whenever it is asked for:
//! the files are the truth, so nothing about a bot is stored in SQLite. Every
//! change to a bot's files becomes a commit, so its history is the undo. One
//! owner task makes every commit, so changes to one checkout never race.

use std::path::{Path, PathBuf};

use serde::Deserialize;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use viz_git::{Repository, Signature};
use viz_protocol::{Bot, BotCommit, BotDefinition, BotHandle, BotSettings};

use crate::error::Error;

/// The file that makes a directory a bot.
const SETTINGS: &str = "bot.toml";

/// The bots of this server, and the owner of their checkouts.
#[derive(Debug)]
pub(crate) struct Bots {
    dir: PathBuf,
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
    /// Reads the latest `limit` commits, after committing outstanding
    /// edits so the history shows them.
    History {
        handle: BotHandle,
        limit: usize,
        reply: oneshot::Sender<Result<Vec<BotCommit>, Error>>,
    },
}

/// `bot.toml` as the bot's files spell it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SettingsFile {
    name: Option<String>,
    harness: Option<String>,
    model: Option<String>,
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
        (Self { dir, owner }, owner_task)
    }

    /// Every bot, by handle.
    pub(crate) async fn list(&self) -> Result<Vec<Bot>, Error> {
        let mut entries = match tokio::fs::read_dir(&self.dir).await {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let mut bots = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            let Some(handle) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse().ok())
            else {
                continue;
            };
            if let Some(bot) = self.read(handle).await? {
                bots.push(bot);
            }
        }
        bots.sort_by(|left, right| left.handle.cmp(&right.handle));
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
        let path = self.dir.join(handle.as_str());
        let text = match tokio::fs::read_to_string(path.join(SETTINGS)).await {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let definition = match toml::from_str::<SettingsFile>(&text) {
            Ok(file) => BotDefinition::Valid(BotSettings {
                name: file.name.unwrap_or_else(|| handle.to_string()),
                harness: file.harness,
                model: file.model,
            }),
            Err(error) => BotDefinition::Invalid {
                error: error.to_string(),
            },
        };
        Ok(Some(Bot {
            handle,
            path: path.display().to_string(),
            definition,
        }))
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
                Some(Change::History {
                    handle,
                    limit,
                    reply,
                }) => drop(reply.send(self.history(&handle, limit, &closing).await)),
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
        let path = self.dir.join(handle.as_str());
        if !tokio::fs::try_exists(path.join(SETTINGS)).await? {
            return Err(Error::NoBot(handle.clone()));
        }
        let repository = Repository::discover(&path, cancel).await?;
        repository
            .commit_all("Save edits", signature(handle), cancel)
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
                     # model = \"claude-opus-5-5\"\n"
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
