//! Config declares bots. Each bot owns a Git checkout in environment state.
//! Every change to its files is a home `repo` run or a home run's checked
//! pre-settlement commit, all serialized by the home FIFO.

use std::{
    collections::BTreeMap,
    future::Future,
    path::{Path, PathBuf},
    sync::Arc,
};

use serde::Deserialize;
use tokio_util::sync::CancellationToken;
use viz_git::{DreamOutcome, Repository, Signature};
use viz_protocol::{
    Bot, BotCommit, BotDefinition, BotDescriptor, BotHandle, BotSettings, DreamId, RunCheckpoint,
    RunId, RunStatus, SegmentId, ThreadId,
};

use self::{
    context::{Briefing, DEFAULT_MEMORY_CHARS},
    dreams::{DreamFile, Dreaming, INTEGRATION_RETRY_MS, IntegrateOutcome},
    platforms::DiscordFile,
    schedules::{Schedule, ScheduleFile},
};
use super::{
    Change, StoredId as _, Work, Workspace,
    columns::DesiredSession,
    db::Tx,
    delivery::ToldReaction,
    runs,
    threads::{self, Checkout, NewThread, SavedSession},
};
use crate::{
    acp::{Desired, Selection},
    error::Error,
};

pub(super) mod context;
mod dreams;
pub(in crate::workspace) mod outbox;
pub(crate) mod platforms;
pub(in crate::workspace) mod reactions;
pub(crate) mod reminders;
mod replies;
pub(in crate::workspace) mod schedules;
mod timers;

/// The bots of this server, and the owner of their checkouts.
#[derive(Debug)]
pub(crate) struct Bots {
    dir: PathBuf,
    root: viz_config::ConfigRoot,
    declarations: Arc<Declarations>,
    descriptors: Vec<BotDescriptor>,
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
    /// The Unicode-scalar cap on `MEMORY.md` in its capsule.
    memory_chars: Option<usize>,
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

/// The percentage of the context window at or above which a settled bot home
/// turn queues a silent pre-compaction flush.
const FLUSH_CONTEXT_PERCENT: i64 = 80;

/// Maximum UTF-8 byte length of a bot display name carried in `Hello`.
const MAX_BOT_NAME_BYTES: usize = 256;
/// Maximum serialized byte budget for all `Hello::bots` descriptors combined.
const MAX_HELLO_BOTS_BYTES: usize = 256 * 1024;

#[derive(Debug, Default)]
pub(crate) struct Declarations {
    settings: BTreeMap<BotHandle, Settings>,
}

impl SettingsFile {
    fn memory_chars(&self, handle: &BotHandle) -> Result<usize, crate::config::ConfigError> {
        match self.memory_chars {
            Some(0) => Err(crate::config::ConfigError::BotSetting {
                handle: handle.clone(),
                field: "memory_chars",
                reason: "must be positive".to_owned(),
            }),
            Some(chars) => Ok(chars),
            None => Ok(DEFAULT_MEMORY_CHARS),
        }
    }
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
            let memory_chars = file.memory_chars(&handle)?;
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
                    memory_chars,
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
    memory_chars: usize,
    schedules: Vec<Schedule>,
    dreams: Dreaming,
    discord: Option<DiscordFile>,
}

impl Settings {
    /// The session a bot's thread starts with.
    fn saved_session(&self) -> SavedSession {
        SavedSession {
            desired: DesiredSession::new(
                Desired::new(),
                Some(Selection {
                    model: self.model.clone(),
                    thinking: None,
                }),
            ),
            ..SavedSession::default()
        }
    }
}

/// A repository operation a bot's home `repo` run applies.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::workspace) enum RepoOp {
    /// Undoes `revision` with a commit of its inverse.
    Revert { revision: String },
    /// Merges a dream's branch back into the bot.
    IntegrateDream { dream: DreamId },
}

impl RepoOp {
    pub(in crate::workspace) fn decode(text: &str) -> Result<Self, Error> {
        serde_json::from_str(text).map_err(Error::corrupt)
    }
}

/// A repository operation failure at its boundary with the run supervisor.
#[derive(Debug)]
enum RepoFailure {
    /// A definitive pre-effect failure: settle the run failed immediately.
    Definitive(Error),
    /// An indeterminate or post-effect failure: leave the claimed run
    /// running for the supervisor to retry.
    Recoverable(Error),
}

impl From<Error> for RepoFailure {
    fn from(error: Error) -> Self {
        if matches!(
            error,
            Error::Git(viz_git::Error::Cancelled | viz_git::Error::PostCommit(_))
        ) {
            Self::Recoverable(error)
        } else {
            Self::Definitive(error)
        }
    }
}

impl From<viz_git::Error> for RepoFailure {
    fn from(error: viz_git::Error) -> Self {
        Self::from(Error::from(error))
    }
}

/// How a bot repository operation ended.
#[derive(Debug, Clone)]
pub(in crate::workspace) enum RepoOutcome {
    /// The operation completed with no dream state to update.
    Completed { checkpoint: Option<RunCheckpoint> },
    /// A dream was merged or found already merged.
    Integrated {
        dream: DreamId,
        integration: IntegrateOutcome,
    },
    /// The operation failed.
    Failed {
        error: String,
        checkpoint: Option<RunCheckpoint>,
    },
}

/// A bot-side consequence of a run's durable state changing.
#[derive(Debug)]
pub(in crate::workspace) enum BotEvent {
    /// The run settled; answer the Discord message it answers, if one.
    Settled {
        run: RunId,
        status: RunStatus,
        answer: Option<String>,
    },
    /// Recovery stopped resuming `run` after repeated interruptions.
    GaveUp { run: RunId },
    /// `continuation` answers the same message `interrupted` did.
    Continued {
        interrupted: RunId,
        continuation: RunId,
    },
}

/// The narrow bot lifecycle the run engine knows.
pub(in crate::workspace) trait BotHooks {
    /// Reads the bot context a home run claims with.
    fn prepare_context(
        &self,
        thread: ThreadId,
        segment: SegmentId,
    ) -> impl Future<Output = Result<Option<Briefing>, Error>> + Send;

    /// Commits the bot files `run` changed before it settles.
    fn before_settle(
        &self,
        thread: ThreadId,
        run: RunId,
    ) -> impl Future<Output = Option<RunCheckpoint>> + Send;

    /// Marks the owner reactions a delivered message told the bot of.
    fn on_delivered(
        tx: &mut Tx,
        run: RunId,
        reactions: &[ToldReaction],
    ) -> impl Future<Output = Result<(), Error>> + Send;

    /// Applies the bot's post-settlement side of `event` inside the writer
    /// transaction.
    fn on_settled(tx: &mut Tx, event: BotEvent) -> impl Future<Output = Result<(), Error>> + Send;
}

impl Bots {
    pub(super) async fn open(
        state: &Path,
        config: &crate::config::Config,
        closing: CancellationToken,
    ) -> Result<Self, Error> {
        let dir = state.join("bots");
        let mut bots = Self {
            dir,
            root: config.root.clone(),
            declarations: Arc::clone(&config.bots),
            descriptors: Vec::new(),
        };
        for (handle, settings) in &config.bots.settings {
            bots.initialize(handle, &settings.name, &closing).await?;
        }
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
        Ok(bots)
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
            Some(settings) => {
                let mut schedules: Vec<_> = settings.schedules.iter().map(Schedule::wire).collect();
                let repo = self.repo_schedules(&handle).await;
                schedules.extend(repo.iter().map(Schedule::wire));
                BotDefinition::Valid(Box::new(BotSettings {
                    name: settings.name.clone(),
                    avatar: settings.avatar.clone(),
                    harness: settings.harness.clone(),
                    model: settings.model.clone(),
                    schedules,
                    dreams: settings.dreams.wire(),
                    discord: settings.discord.as_ref().map(DiscordFile::wire),
                }))
            }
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
        let cancel = CancellationToken::new();
        let commits = self
            .repository(&handle, &cancel)
            .await?
            .log(limit, &cancel)
            .await?;
        Ok(commits.into_iter().map(Self::bot_commit).collect())
    }

    /// Bot `handle`'s revision at `HEAD`.
    pub(super) async fn head(&self, handle: BotHandle) -> Result<String, Error> {
        let cancel = CancellationToken::new();
        self.repository(&handle, &cancel)
            .await?
            .head(&cancel)
            .await?
            .ok_or_else(|| Error::corrupt(format!("bot {handle} has no commits")))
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

    /// Where `handle`'s dream `dream` is checked out.
    fn dream_path(&self, handle: &BotHandle, dream: DreamId) -> PathBuf {
        self.dreams().join(handle.as_str()).join(dream.to_string())
    }

    /// Where `handle`'s isolated schedule thread `thread` runs, beside the bot
    /// repositories and outside the home checkout.
    fn schedule_path(&self, handle: &BotHandle, thread: ThreadId) -> PathBuf {
        self.dir
            .join(".schedules")
            .join(handle.as_str())
            .join(thread.to_string())
    }

    /// The declared bot `handle`'s repository, refusing a checkout that is
    /// not the bot's own.
    async fn repository(
        &self,
        handle: &BotHandle,
        cancel: &CancellationToken,
    ) -> Result<Repository, Error> {
        self.declared(handle)?;
        self.read_repository(handle, cancel).await
    }

    /// Bot `handle`'s repository for a read that also serves retained bots.
    async fn read_repository(
        &self,
        handle: &BotHandle,
        cancel: &CancellationToken,
    ) -> Result<Repository, Error> {
        let path = self.path(handle);
        let repository = Repository::discover(&path, cancel).await?;
        if repository.identity().checkout.as_ref() != Some(&path)
            || repository.identity().git_dir != path.join(".git")
        {
            return Err(Error::invalid(format!(
                "invalid bot checkout at {}",
                path.display()
            )));
        }
        Ok(repository)
    }

    /// Commits what changed in bot `handle`'s files with `message`, and
    /// returns the commit, or `None` when nothing changed.
    async fn commit(
        &self,
        handle: &BotHandle,
        message: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<viz_git::Commit>, Error> {
        Ok(self
            .repository(handle, cancel)
            .await?
            .commit_all(message, Self::signature(handle), cancel)
            .await?)
    }

    /// The commit `revision` names, as the bot's history reads it.
    async fn commit_info(
        &self,
        handle: &BotHandle,
        revision: &str,
        cancel: &CancellationToken,
    ) -> Result<BotCommit, Error> {
        Ok(Self::bot_commit(
            self.repository(handle, cancel)
                .await?
                .commit(revision, cancel)
                .await?,
        ))
    }

    /// Undoes `revision` of bot `handle` with a commit of its inverse, for
    /// `run`, and returns that commit.
    #[expect(
        clippy::too_many_arguments,
        reason = "a bot revert names its handle, revision, run owner, recovery mode, and cancellation"
    )]
    async fn revert(
        &self,
        handle: &BotHandle,
        revision: &str,
        run: RunId,
        mode: viz_git::RevertMode,
        cancel: &CancellationToken,
    ) -> Result<BotCommit, RepoFailure> {
        let message = format!("Revert {revision}\n\nViz-Run: {run}");
        let run_text = run.to_string();
        let repository = self.repository(handle, cancel).await?;
        let commit = repository
            .revert(
                revision,
                &message,
                Self::signature(handle),
                &run_text,
                mode,
                cancel,
            )
            .await
            .map_err(|error| match error {
                viz_git::Error::Cancelled
                | viz_git::Error::RevertAbort(_)
                | viz_git::Error::PostCommit(_) => RepoFailure::Recoverable(Error::from(error)),
                viz_git::Error::Git { .. }
                | viz_git::Error::Io(_)
                | viz_git::Error::Worker(_)
                | viz_git::Error::Watch(_)
                | viz_git::Error::Busy
                | viz_git::Error::Conflicted
                | viz_git::Error::Dirty
                | viz_git::Error::Hook(_)
                | viz_git::Error::Invalid(_)
                | viz_git::Error::Bare
                | viz_git::Error::UncommittedChanges
                | viz_git::Error::NotRepository => RepoFailure::Definitive(Error::from(error)),
            })?;
        Ok(Self::bot_commit(commit))
    }

    /// Removes the interrupted-revert ownership marker when `run` owns it.
    async fn clear_revert_marker(
        &self,
        handle: &BotHandle,
        run: RunId,
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        self.read_repository(handle, cancel)
            .await?
            .clear_revert_marker(&run.to_string())
            .await?;
        Ok(())
    }

    /// The commit carrying `run`'s trailer in bot `handle`'s history, if the
    /// repository operation already applied.
    pub(super) async fn find_run_commit(
        &self,
        handle: &BotHandle,
        run: RunId,
        cancel: &CancellationToken,
    ) -> Result<Option<String>, Error> {
        Ok(self
            .read_repository(handle, cancel)
            .await?
            .find_run_commit(&run.to_string(), cancel)
            .await?)
    }

    /// Prepares the branch and worktree for `handle`'s dream `dream`, and
    /// returns its base revision.
    async fn prepare_dream(
        &self,
        handle: &BotHandle,
        dream: DreamId,
        cancel: &CancellationToken,
    ) -> Result<String, Error> {
        let repository = self.repository(handle, cancel).await?;
        let branch = Self::branch(dream);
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
            .ok_or_else(|| Error::NoBot(handle.clone()))?;
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        repository
            .add_worktree_from(&path, &branch, &base, cancel)
            .await?;
        Ok(base)
    }

    /// Merges `handle`'s dream `dream` back into the bot for `run`, and
    /// returns the actual home commit the merge or conflict produced.
    async fn integrate_dream(
        &self,
        handle: &BotHandle,
        dream: DreamId,
        run: RunId,
        cancel: &CancellationToken,
    ) -> Result<IntegrateOutcome, RepoFailure> {
        let branch = Self::branch(dream);
        let path = self.dream_path(handle, dream);
        let dreamt = Repository::discover(&path, cancel).await?;
        dreamt
            .commit_all(&format!("Dream {dream}"), Self::signature(handle), cancel)
            .await?;
        let home = self.repository(handle, cancel).await?;
        let head = || async {
            home.head(cancel)
                .await?
                .ok_or_else(|| Error::corrupt("the bot has no HEAD commit"))
        };
        if home.is_merged(&branch, cancel).await? {
            return Ok(IntegrateOutcome::AlreadyMerged {
                commit: head().await.map_err(RepoFailure::Recoverable)?,
            });
        }
        let message =
            format!("Integrate dream {dream}\n\nViz-Dream-Outcome: integrated\nViz-Run: {run}");
        Ok(
            match home
                .merge(&branch, &message, Self::signature(handle), cancel)
                .await?
            {
                viz_git::Merge::Merged => IntegrateOutcome::Merged {
                    commit: head().await.map_err(RepoFailure::Recoverable)?,
                },
                viz_git::Merge::Conflicted { paths } => {
                    self.note_conflict(handle, dream, &paths).await?;
                    let message = format!(
                        "Dream {dream} conflicted\n\nViz-Dream-Outcome: conflicted\nViz-Run: {run}"
                    );
                    let commit = self
                        .commit(handle, &message, cancel)
                        .await?
                        .ok_or_else(|| {
                            RepoFailure::Definitive(Error::corrupt(
                                "the conflict commit was not created",
                            ))
                        })?;
                    IntegrateOutcome::Conflicted {
                        commit: commit.revision,
                    }
                }
            },
        )
    }

    /// The integration a prior `run` commit proves, for retrying a dream
    /// whose SQLite settlement never committed.
    async fn integration_from_commit(
        &self,
        handle: &BotHandle,
        commit: String,
        cancel: &CancellationToken,
    ) -> Result<IntegrateOutcome, Error> {
        let repository = self.repository(handle, cancel).await?;
        match repository.dream_outcome(&commit, cancel).await? {
            Some(DreamOutcome::Integrated) => Ok(IntegrateOutcome::Merged { commit }),
            Some(DreamOutcome::Conflicted) => Ok(IntegrateOutcome::Conflicted { commit }),
            None => Err(Error::corrupt(
                "a dream integration commit has no outcome trailer",
            )),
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
        let diary = self.path(handle).join("DREAMS.md");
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
            Self::branch(dream),
            self.dream_path(handle, dream).display()
        );
        text.push_str(&note);
        tokio::fs::write(&diary, text).await?;
        Ok(())
    }

    /// Removes `handle`'s dream `dream` worktree and branch, if they remain.
    async fn release_dream(
        &self,
        handle: &BotHandle,
        dream: DreamId,
        cancel: &CancellationToken,
    ) -> Result<(), Error> {
        let home = Repository::discover(&self.path(handle), cancel).await?;
        let path = self.dream_path(handle, dream);
        if tokio::fs::try_exists(&path).await? {
            home.remove_worktree_with(&path, viz_git::WorktreeRemoval::Discard, cancel)
                .await?;
        }
        let branch = Self::branch(dream);
        if home.resolve(&branch, cancel).await.is_ok() {
            home.discard_branch(&branch, cancel).await?;
        }
        Ok(())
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
        let path = self.path(handle);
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
            // Opening a retained bot only validates its checkout. Its files
            // change through home runs, never through a read.
            self.repository(handle, cancel).await?;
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
            .commit_all(&format!("Create {name}"), Self::signature(handle), cancel)
            .await?;
        tokio::fs::rename(&staging, &path).await?;
        Ok(())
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
    name: String,
    harness: String,
    session: SavedSession,
}

impl Runner {
    /// A new thread of this bot's, `id`, in `checkout`.
    fn thread<'a>(&'a self, id: ThreadId, checkout: &'a Checkout, title: &'a str) -> NewThread<'a> {
        NewThread {
            id,
            harness: Some(&self.harness),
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

    /// A new isolated schedule thread of this bot's, parented to its `home`
    /// but not itself a bot home.
    fn isolated_thread<'a>(
        &'a self,
        id: ThreadId,
        checkout: &'a Checkout,
        home: ThreadId,
        title: &'a str,
    ) -> NewThread<'a> {
        NewThread {
            parent: Some(home),
            ..self.thread(id, checkout, title)
        }
    }
}
/// Whether a transaction found or created a bot's home thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HomeThread {
    Existing(ThreadId),
    Created(ThreadId),
}

impl HomeThread {
    const fn thread(self) -> ThreadId {
        match self {
            Self::Existing(thread) | Self::Created(thread) => thread,
        }
    }
}

/// A bot's home thread before its durable row exists: everything the row
/// needs, without resolving or launching a harness.
struct Home {
    handle: BotHandle,
    name: String,
    path: String,
    harness: Option<String>,
    session: SavedSession,
}

impl Home {
    /// The bot's home thread, existing or created in this transaction.
    async fn ensure_home_row(&self, tx: &mut Tx) -> Result<HomeThread, Error> {
        let key = self.handle.as_str();
        let home = sqlx::query!("SELECT id FROM threads WHERE bot = ?1", key)
            .fetch_optional(&mut **tx)
            .await?;
        if let Some(home) = home {
            return Ok(HomeThread::Existing(ThreadId::from_stored(&home.id)?));
        }
        let thread = ThreadId::new();
        let checkout = Checkout {
            cwd: self.path.clone(),
            worktree: None,
        };
        threads::create_thread_record(
            tx,
            &NewThread {
                id: thread,
                harness: self.harness.as_deref(),
                checkout: &checkout,
                project: None,
                parent: None,
                parent_environment: None,
                title: Some(&self.name),
                additional_directories: &[],
                session: self.session.clone(),
                bot: Some(&self.handle),
            },
        )
        .await?;
        Ok(HomeThread::Created(thread))
    }
}

impl Bots {
    /// Every commit to a bot's files is the bot's.
    fn signature(handle: &BotHandle) -> Signature<'_> {
        Signature {
            name: handle.as_str(),
            email: "bot@viz.invalid",
        }
    }

    /// `commit` as a bot's history reads it.
    fn bot_commit(commit: viz_git::Commit) -> BotCommit {
        BotCommit {
            revision: commit.revision,
            summary: commit.summary,
            at: commit.time,
        }
    }

    /// The branch a dream works on.
    pub(super) fn branch(dream: DreamId) -> String {
        format!("dream/{dream}")
    }
}

impl BotHooks for Workspace {
    async fn prepare_context(
        &self,
        thread: ThreadId,
        segment: SegmentId,
    ) -> Result<Option<Briefing>, Error> {
        self.brief_bot(thread, segment).await
    }

    async fn before_settle(&self, thread: ThreadId, run: RunId) -> Option<RunCheckpoint> {
        let handle = match self.bot_of(thread).await {
            Ok(Some(handle)) => handle,
            Ok(None) => return None,
            Err(error) => {
                return Some(RunCheckpoint::Failed {
                    error: viz_rpc::report(&error),
                });
            }
        };
        match self.bots.find_run_commit(&handle, run, &self.closing).await {
            Ok(Some(commit)) => {
                return Some(RunCheckpoint::Committed { commit });
            }
            Ok(None) => {}
            Err(error) => {
                return Some(RunCheckpoint::Failed {
                    error: viz_rpc::report(&error),
                });
            }
        }
        let message = format!("Run {run}\n\nViz-Run: {run}");
        match self.bots.commit(&handle, &message, &self.closing).await {
            Ok(Some(commit)) => Some(RunCheckpoint::Committed {
                commit: commit.revision,
            }),
            Ok(None) => None,
            Err(error) => Some(RunCheckpoint::Failed {
                error: viz_rpc::report(&error),
            }),
        }
    }

    async fn on_delivered(
        tx: &mut Tx,
        run: RunId,
        reactions: &[ToldReaction],
    ) -> Result<(), Error> {
        reactions::mark_told(tx, run, reactions).await
    }

    async fn on_settled(tx: &mut Tx, event: BotEvent) -> Result<(), Error> {
        match event {
            BotEvent::Settled {
                run,
                status,
                answer,
            } => {
                let answer = match status {
                    RunStatus::Completed => answer.as_deref().map(outbox::Answer::Final),
                    RunStatus::Cancelled => Some(outbox::Answer::Stopped),
                    RunStatus::Failed => Some(outbox::Answer::Failed),
                    // Recovery continues it, or gives up on it.
                    RunStatus::Queued | RunStatus::Running | RunStatus::Interrupted => None,
                };
                if let Some(answer) = answer {
                    outbox::queue_answer(tx, run, answer).await?;
                }
                Self::flush_if_needed(tx, run, status).await
            }
            BotEvent::GaveUp { run } => outbox::queue_answer(tx, run, outbox::Answer::GaveUp).await,
            BotEvent::Continued {
                interrupted,
                continuation,
            } => outbox::continue_answering(tx, interrupted, continuation).await,
        }
    }
}

impl Workspace {
    /// Queues a silent pre-compaction flush when a completed home turn leaves
    /// context at or above [`FLUSH_CONTEXT_PERCENT`] and the open segment has
    /// not flushed since its last completed compaction.
    #[expect(
        clippy::too_many_lines,
        reason = "one settlement check reads the turn, open segment, last compaction, and prior flush together"
    )]
    async fn flush_if_needed(tx: &mut Tx, run: RunId, status: RunStatus) -> Result<(), Error> {
        if status != RunStatus::Completed {
            return Ok(());
        }
        let run_key = run.stored();
        let row = sqlx::query!(
            "SELECT r.thread, r.kind, r.usage_context_used, r.usage_context_size, t.bot
             FROM runs r JOIN threads t ON t.id = r.thread
             WHERE r.id = ?1",
            run_key
        )
        .fetch_optional(&mut **tx)
        .await?;
        let Some(row) = row else {
            return Ok(());
        };
        if row.bot.is_none() || row.kind == "flush" {
            return Ok(());
        }
        let (Some(used), Some(size)) = (row.usage_context_used, row.usage_context_size) else {
            return Ok(());
        };
        if size <= 0
            || i128::from(used) * 100 < i128::from(size) * i128::from(FLUSH_CONTEXT_PERCENT)
        {
            return Ok(());
        }
        let Some(open) = sqlx::query_scalar!(
            "SELECT id FROM segments WHERE thread = ?1 AND closed_at IS NULL",
            row.thread
        )
        .fetch_optional(&mut **tx)
        .await?
        else {
            return Ok(());
        };
        let compaction: Option<i64> = sqlx::query_scalar!(
            "SELECT max(e.seq) AS \"seq: i64\" FROM entries e
             WHERE e.thread = ?1
               AND json_extract(e.data, '$.transcript.body.compaction.status') = 'completed'",
            row.thread
        )
        .fetch_one(&mut **tx)
        .await?;
        let flushed = sqlx::query_scalar!(
            "SELECT EXISTS (
                 SELECT 1 FROM runs f
                 WHERE f.thread = ?1 AND f.kind = 'flush'
                   AND (
                       f.status IN ('queued', 'running')
                       OR (
                           f.segment = ?2
                           AND f.status = 'completed'
                           AND f.end_entry IS NOT NULL
                           AND (SELECT seq FROM entries WHERE id = f.end_entry) > COALESCE(?3, 0)
                           AND (f.checkpoint IS NULL
                                OR json_extract(f.checkpoint, '$.failed') IS NULL)
                       )
                   )
             ) AS \"flushed!: bool\"",
            row.thread,
            open,
            compaction,
        )
        .fetch_one(&mut **tx)
        .await?;
        if !flushed {
            runs::enqueue_flush(tx, ThreadId::from_stored(&row.thread)?).await?;
        }
        Ok(())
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

    /// How bot `handle` runs, from its declaration.
    pub(super) fn bot_runner(&self, handle: &BotHandle) -> Result<Runner, Error> {
        let settings = self.bots.declared(handle)?;
        Ok(Runner {
            harness: self.harness(settings.harness.as_deref())?.0.to_owned(),
            session: settings.saved_session(),
            name: settings.name.clone(),
        })
    }

    /// The bot whose home `thread` is.
    async fn bot_of(&self, thread: ThreadId) -> Result<Option<BotHandle>, Error> {
        let key = thread.stored();
        let bot: Option<String> = self
            .db
            .read(async move |db| {
                Ok(
                    sqlx::query_scalar!("SELECT bot FROM threads WHERE id = ?1", key)
                        .fetch_optional(&mut *db)
                        .await?
                        .flatten(),
                )
            })
            .await?;
        bot.map(|text| text.parse().map_err(Error::corrupt))
            .transpose()
    }

    /// The durable data a bot's home row needs, without resolving a harness.
    fn home_spec(&self, handle: BotHandle) -> Result<Home, Error> {
        let settings = self.bots.declared(&handle)?;
        Ok(Home {
            harness: settings
                .harness
                .clone()
                .or_else(|| self.default_harness.clone()),
            name: settings.name.clone(),
            path: self.bots.path(&handle).display().to_string(),
            session: settings.saved_session(),
            handle,
        })
    }

    /// Resolves a bot home's harness once a declaration or default configures
    /// one, updating its thread and open segment together.
    pub(super) async fn resolve_home_harness(&self, thread: ThreadId) -> Result<(), Error> {
        let key = thread.stored();
        let read_key = key.clone();
        let row = self
            .db
            .read(async move |db| {
                Ok(
                    sqlx::query!("SELECT bot, harness FROM threads WHERE id = ?1", read_key)
                        .fetch_optional(&mut *db)
                        .await?,
                )
            })
            .await?;
        let Some(row) = row else {
            return Ok(());
        };
        let Some(bot) = row.bot else {
            return Ok(());
        };
        let harness = if let Some(harness) = row.harness {
            harness
        } else {
            let bot: BotHandle = bot.parse().map_err(Error::corrupt)?;
            let Some(harness) = self.home_spec(bot)?.harness else {
                return Ok(());
            };
            harness
        };
        self.db
            .write(move |mut tx| async move {
                let thread_changed = sqlx::query!(
                    "UPDATE threads SET harness = ?2 WHERE id = ?1 AND harness IS NULL",
                    key,
                    harness,
                )
                .execute(&mut *tx)
                .await?
                .rows_affected();
                let segment_changed = sqlx::query!(
                    "UPDATE segments SET harness = ?2
                     WHERE thread = ?1 AND closed_at IS NULL AND harness IS NULL",
                    key,
                    harness,
                )
                .execute(&mut *tx)
                .await?
                .rows_affected();
                if thread_changed != 0 || segment_changed != 0 {
                    tx.dirty.thread(thread);
                }
                tx.commit(())
            })
            .await
    }

    /// Bot `handle`'s home thread, created in its repository the first time
    /// it is asked for. Only this RPC opens its session.
    pub(crate) async fn bot_home(&self, handle: BotHandle) -> Result<ThreadId, Error> {
        let home = self.home_spec(handle)?;
        let thread = self
            .db
            .write(move |mut tx| async move {
                let thread = home.ensure_home_row(&mut tx).await?;
                if let HomeThread::Created(thread) = thread {
                    runs::ControlRun::open(&mut tx, thread).await?;
                }
                tx.commit(thread.thread())
            })
            .await?;
        self.resolve_home_harness(thread).await?;
        Ok(thread)
    }

    /// Reverts `revision` of bot `handle` through a home `repo` run, and
    /// returns the commit that undoes it.
    pub(crate) async fn revert_bot(
        &self,
        handle: BotHandle,
        revision: String,
    ) -> Result<BotCommit, Error> {
        let (thread, run) = self
            .enqueue_repo(handle.clone(), &RepoOp::Revert { revision })
            .await?;
        match self.await_repo(thread, run).await? {
            RepoOutcome::Completed {
                checkpoint: Some(RunCheckpoint::Committed { commit }),
            } => self.bots.commit_info(&handle, &commit, &self.closing).await,
            RepoOutcome::Completed {
                checkpoint: Some(RunCheckpoint::Failed { error }),
            }
            | RepoOutcome::Failed { error, .. } => Err(Error::invalid(error)),
            RepoOutcome::Completed { checkpoint: None } => Err(Error::invalid(format!(
                "reverting {handle} changed no files"
            ))),
            RepoOutcome::Integrated { .. } => {
                Err(Error::corrupt("a revert settled as a dream integration"))
            }
        }
    }

    /// Queues `op` as a home `repo` run of `handle`, in one transaction that
    /// creates the durable home row without resolving a harness.
    async fn enqueue_repo(
        &self,
        handle: BotHandle,
        op: &RepoOp,
    ) -> Result<(ThreadId, RunId), Error> {
        let home = self.home_spec(handle)?;
        let op = op.clone();
        let run = RunId::new();
        let thread = self
            .db
            .write(move |mut tx| async move {
                let thread = home.ensure_home_row(&mut tx).await?.thread();
                runs::ControlRun::repo(&mut tx, thread, run, &op).await?;
                tx.commit(thread)
            })
            .await?;
        Ok((thread, run))
    }

    /// Waits, bounded, for queued `repo` run `run` of `thread` to settle.
    async fn await_repo(&self, thread: ThreadId, run: RunId) -> Result<RepoOutcome, Error> {
        const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
        let deadline = tokio::time::Instant::now() + TIMEOUT;
        let mut changes = self.subscribe();
        loop {
            let (status, error, checkpoint) = self
                .repo_state(thread, run)
                .await?
                .ok_or(Error::NoRun { thread, run })?;
            match status {
                RunStatus::Completed => {
                    return Ok(RepoOutcome::Completed { checkpoint });
                }
                RunStatus::Failed => {
                    return Ok(RepoOutcome::Failed {
                        error: error
                            .unwrap_or_else(|| "the bot repository operation failed".to_owned()),
                        checkpoint,
                    });
                }
                RunStatus::Cancelled | RunStatus::Interrupted => {
                    return Ok(RepoOutcome::Failed {
                        error: "the bot repository operation did not finish".to_owned(),
                        checkpoint,
                    });
                }
                RunStatus::Queued | RunStatus::Running => {}
            }
            let watched = [Work::Thread(thread)];
            tokio::select! {
                () = self.closing.cancelled() => {
                    return Err(Error::unavailable("the server is stopping"));
                }
                () = tokio::time::sleep_until(deadline) => {
                    return self.cancel_timed_out_repo(thread, run).await;
                }
                () = Change::next_touching(&mut changes, &watched) => {}
            }
        }
    }

    /// The status, error, and checkpoint of a repo run, if it still exists.
    async fn repo_state(
        &self,
        thread: ThreadId,
        run: RunId,
    ) -> Result<Option<(RunStatus, Option<String>, Option<RunCheckpoint>)>, Error> {
        self.db
            .read(async move |db| {
                let row = sqlx::query!(
                    "SELECT status, error, checkpoint FROM runs
                     WHERE id = ?1 AND thread = ?2",
                    run.stored(),
                    thread.stored(),
                )
                .fetch_optional(&mut *db)
                .await?;
                let Some(row) = row else {
                    return Ok(None);
                };
                let checkpoint = row
                    .checkpoint
                    .map(|text| serde_json::from_str(&text))
                    .transpose()
                    .map_err(Error::corrupt)?;
                Ok(Some((
                    runs::decode_status(&row.status)?,
                    row.error,
                    checkpoint,
                )))
            })
            .await
    }

    /// Cancels a timed-out repo run if it is still queued, or returns the
    /// outcome it reached first.
    async fn cancel_timed_out_repo(
        &self,
        thread: ThreadId,
        run: RunId,
    ) -> Result<RepoOutcome, Error> {
        let message = "timed out waiting for the bot repository operation";
        let cancelled = self
            .db
            .write(move |mut tx| async move {
                let changed = sqlx::query!(
                    "UPDATE runs SET status = 'cancelled', error = ?3
                     WHERE id = ?1 AND thread = ?2 AND status = 'queued'",
                    run.stored(),
                    thread.stored(),
                    message,
                )
                .execute(&mut *tx)
                .await?
                .rows_affected();
                if changed != 0 {
                    tx.dirty.run(thread);
                }
                tx.commit(changed == 1)
            })
            .await?;
        let (status, error, checkpoint) = self
            .repo_state(thread, run)
            .await?
            .ok_or(Error::NoRun { thread, run })?;
        match status {
            RunStatus::Completed => Ok(RepoOutcome::Completed { checkpoint }),
            RunStatus::Failed => Ok(RepoOutcome::Failed {
                error: error.unwrap_or_else(|| message.to_owned()),
                checkpoint,
            }),
            RunStatus::Cancelled | RunStatus::Interrupted if cancelled => {
                Err(Error::unavailable(format!("{message}: run {run}")))
            }
            RunStatus::Cancelled | RunStatus::Interrupted => Ok(RepoOutcome::Failed {
                error: "the bot repository operation did not finish".to_owned(),
                checkpoint,
            }),
            RunStatus::Queued | RunStatus::Running => Err(Error::unavailable(format!(
                "timed out waiting for bot repository run {run}"
            ))),
        }
    }

    /// Records a completed dream integration from its repo run.
    pub(super) async fn settle_integration(
        tx: &mut Tx,
        dream: DreamId,
        run: RunId,
        integration: &IntegrateOutcome,
    ) -> Result<(), Error> {
        let changed = sqlx::query!(
            "UPDATE dreams
             SET state = ?2, result = ?3, integration_run = NULL, integration_retry_at = NULL
             WHERE id = ?1 AND integration_run = ?4",
            dream.stored(),
            integration.state(),
            integration.commit(),
            run.stored(),
        )
        .execute(&mut **tx)
        .await?
        .rows_affected();
        if changed != 0 {
            tx.dirty.work(Work::Dreams);
        }
        Ok(())
    }

    /// Keeps a failed integration linked for its retry cooldown.
    async fn defer_integration(
        tx: &mut Tx,
        dream: DreamId,
        run: RunId,
        now: i64,
    ) -> Result<(), Error> {
        let changed = sqlx::query!(
            "UPDATE dreams SET integration_retry_at = ?3
             WHERE id = ?1 AND integration_run = ?2",
            dream.stored(),
            run.stored(),
            now + INTEGRATION_RETRY_MS,
        )
        .execute(&mut **tx)
        .await?
        .rows_affected();
        if changed != 0 {
            tx.dirty.work(Work::Dreams);
        }
        Ok(())
    }

    /// Claims the queued `repo` run at the head of `thread`'s FIFO and runs
    /// the shared idempotent executor.
    pub(super) async fn apply_repo(
        self: &Arc<Self>,
        thread: ThreadId,
        run: runs::ControlRun,
    ) -> Result<bool, Error> {
        match self.queued_repo(thread, run).await {
            Ok(Some(_)) => {}
            Ok(None) => return Ok(true),
            Err(error) => {
                self.fail_queued_repo(run, &viz_rpc::report(&error)).await?;
                return Ok(true);
            }
        }
        let claimed = self
            .db
            .write(move |mut tx| async move {
                let claimed = run.claim_repo(&mut tx).await?;
                tx.commit(claimed)
            })
            .await?;
        let Some(claimed) = claimed else {
            return Ok(true);
        };
        self.execute_and_settle_repo(claimed, viz_git::RevertMode::Fresh)
            .await
    }

    /// Executes and settles a claimed repository run, whether freshly claimed
    /// or recovered after shutdown or a failed settlement.
    #[expect(
        clippy::too_many_lines,
        reason = "idempotent lookup, execution, typed settlement, and best-effort cleanup form one repo run"
    )]
    pub(in crate::workspace) async fn execute_and_settle_repo(
        self: &Arc<Self>,
        repo: runs::ClaimedRepo,
        mode: viz_git::RevertMode,
    ) -> Result<bool, Error> {
        if self.closing.is_cancelled() {
            return Ok(true);
        }
        let Some((handle, op)) = self.claimed_repo(repo).await? else {
            return Ok(true);
        };
        let run_id = repo.id();
        let result: Result<RepoOutcome, RepoFailure> = async {
            match self
                .bots
                .find_run_commit(&handle, run_id, &self.closing)
                .await
            {
                Ok(Some(commit)) => {
                    if matches!(op, RepoOp::Revert { .. })
                        && let Err(error) = self
                            .bots
                            .clear_revert_marker(&handle, run_id, &self.closing)
                            .await
                    {
                        tracing::warn!(%run_id, %error, "clearing a recovered revert marker");
                    }
                    self.already_applied(&handle, &op, commit).await
                }
                Ok(None) => self.execute_repo(&handle, &op, run_id, mode).await,
                Err(error) => Err(RepoFailure::Recoverable(error)),
            }
        }
        .await;
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(RepoFailure::Definitive(error)) => {
                if self.closing.is_cancelled() {
                    return Ok(true);
                }
                RepoOutcome::Failed {
                    error: viz_rpc::report(&error),
                    checkpoint: None,
                }
            }
            Err(RepoFailure::Recoverable(error)) => {
                if self.closing.is_cancelled()
                    || matches!(error, Error::Git(viz_git::Error::Cancelled))
                {
                    return Ok(true);
                }
                return Err(error);
            }
        };
        if self.closing.is_cancelled() && matches!(outcome, RepoOutcome::Failed { .. }) {
            return Ok(true);
        }
        let dream = match &op {
            RepoOp::Revert { .. } => None,
            RepoOp::IntegrateDream { dream } => Some(*dream),
        };
        let now = super::now();
        let written = outcome.clone();
        let settled = self
            .db
            .write(move |mut tx| async move {
                let settled = match &written {
                    RepoOutcome::Completed { checkpoint } => {
                        repo.complete(&mut tx, checkpoint.as_ref()).await?
                    }
                    RepoOutcome::Integrated { dream, integration } => {
                        let checkpoint = integration.checkpoint();
                        if repo.complete(&mut tx, checkpoint.as_ref()).await? {
                            Self::settle_integration(&mut tx, *dream, run_id, integration).await?;
                            true
                        } else {
                            false
                        }
                    }
                    RepoOutcome::Failed { error, checkpoint } => {
                        let failed = repo.fail(&mut tx, error, checkpoint.as_ref()).await?;
                        if failed && let Some(dream) = dream {
                            Self::defer_integration(&mut tx, dream, run_id, now).await?;
                        }
                        failed
                    }
                };
                tx.commit(settled)
            })
            .await?;
        if settled
            && let RepoOutcome::Integrated { dream, integration } = &outcome
            && integration.is_merged()
            && let Err(error) = self
                .bots
                .release_dream(&handle, *dream, &self.closing)
                .await
        {
            tracing::warn!(%run_id, %error, "cleaning up an integrated dream");
        }
        Ok(true)
    }

    /// Fails a queued repository run whose row cannot be decoded.
    async fn fail_queued_repo(&self, run: runs::ControlRun, error: &str) -> Result<(), Error> {
        let error = error.to_owned();
        self.db
            .write(move |mut tx| async move {
                run.fail(&mut tx, &error).await?;
                tx.commit(())
            })
            .await
    }

    /// The outcome of a repository run whose `Viz-Run` commit already exists.
    async fn already_applied(
        &self,
        handle: &BotHandle,
        op: &RepoOp,
        commit: String,
    ) -> Result<RepoOutcome, RepoFailure> {
        let checkpoint = Some(RunCheckpoint::Committed {
            commit: commit.clone(),
        });
        Ok(match op {
            RepoOp::Revert { .. } => RepoOutcome::Completed { checkpoint },
            RepoOp::IntegrateDream { dream } => RepoOutcome::Integrated {
                dream: *dream,
                integration: self
                    .bots
                    .integration_from_commit(handle, commit, &self.closing)
                    .await
                    .map_err(RepoFailure::Recoverable)?,
            },
        })
    }

    /// The checkpoint a home run already produced in Git, if any.
    pub(super) async fn existing_checkpoint(
        &self,
        thread: ThreadId,
        run: RunId,
    ) -> Option<RunCheckpoint> {
        let handle = self.bot_of(thread).await.ok().flatten()?;
        match self.bots.find_run_commit(&handle, run, &self.closing).await {
            Ok(commit) => commit.map(|commit| RunCheckpoint::Committed { commit }),
            Err(error) => {
                tracing::warn!(%thread, %run, %error, "reading a run's checkpoint commit");
                None
            }
        }
    }

    /// The bot and operation of queued `repo` run `run` of `thread`.
    async fn queued_repo(
        &self,
        thread: ThreadId,
        run: runs::ControlRun,
    ) -> Result<Option<(BotHandle, RepoOp)>, Error> {
        self.db
            .read(async move |db| {
                let row = sqlx::query!(
                    "SELECT t.bot AS \"bot?: String\", r.repo_op AS \"repo_op?: String\"
                     FROM runs r JOIN threads t ON t.id = r.thread
                     WHERE r.id = ?1 AND r.thread = ?2 AND r.status = 'queued'",
                    run.id().stored(),
                    thread.stored(),
                )
                .fetch_optional(&mut *db)
                .await?;
                let Some(row) = row else {
                    return Ok(None);
                };
                Self::decode_repo_row(row.bot, row.repo_op.as_deref()).map(Some)
            })
            .await
    }

    /// The bot and operation of claimed `repo` run `repo`.
    async fn claimed_repo(
        &self,
        repo: runs::ClaimedRepo,
    ) -> Result<Option<(BotHandle, RepoOp)>, Error> {
        self.db
            .read(async move |db| {
                let row = sqlx::query!(
                    "SELECT t.bot AS \"bot?: String\", r.repo_op AS \"repo_op?: String\"
                     FROM runs r JOIN threads t ON t.id = r.thread
                     WHERE r.id = ?1 AND r.thread = ?2
                       AND r.status = 'running' AND r.kind = 'repo'",
                    repo.id().stored(),
                    repo.thread().stored(),
                )
                .fetch_optional(&mut *db)
                .await?;
                let Some(row) = row else {
                    return Ok(None);
                };
                Self::decode_repo_row(row.bot, row.repo_op.as_deref()).map(Some)
            })
            .await
    }

    fn decode_repo_row(
        bot: Option<String>,
        repo_op: Option<&str>,
    ) -> Result<(BotHandle, RepoOp), Error> {
        let bot = bot
            .ok_or_else(|| Error::corrupt("a repo run is not on a bot's home"))?
            .parse()
            .map_err(Error::corrupt)?;
        let op =
            RepoOp::decode(repo_op.ok_or_else(|| Error::corrupt("a repo run has no repo_op"))?)?;
        Ok((bot, op))
    }

    /// Applies `op` to `handle`'s repository for `run`.
    async fn execute_repo(
        &self,
        handle: &BotHandle,
        op: &RepoOp,
        run: RunId,
        mode: viz_git::RevertMode,
    ) -> Result<RepoOutcome, RepoFailure> {
        let cancel = self.closing.child_token();
        match op {
            RepoOp::Revert { revision } => {
                let commit = self
                    .bots
                    .revert(handle, revision, run, mode, &cancel)
                    .await?;
                Ok(RepoOutcome::Completed {
                    checkpoint: Some(RunCheckpoint::Committed {
                        commit: commit.revision,
                    }),
                })
            }
            RepoOp::IntegrateDream { dream } => {
                let integration = self
                    .bots
                    .integrate_dream(handle, *dream, run, &cancel)
                    .await?;
                Ok(RepoOutcome::Integrated {
                    dream: *dream,
                    integration,
                })
            }
        }
    }
}
