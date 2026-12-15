//! Bots: persistent agents whose personality, memory and skills are files in
//! a Git repository they edit themselves. Every change to a bot is a commit,
//! so its history is the undo.

use serde::{Deserialize, Serialize};

use crate::{BotHandle, DreamId, EntryId, ReminderId, RunId, ThreadId};

/// A bot, as its repository describes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bot {
    pub handle: BotHandle,
    /// The bot's repository on its server.
    pub path: String,
    pub definition: BotDefinition,
    /// Its Discord connection, when its declaration has a `[discord]` table.
    pub discord: Option<DiscordConnection>,
    /// The parts of its Discord answers not known to be sent, oldest first.
    pub unsent: Vec<UnsentPart>,
}

/// A bot's static identity, as the handshake describes it without live state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotDescriptor {
    pub handle: BotHandle,
    /// Its declared display name, or its handle when only a retained repository
    /// remains.
    pub name: String,
    /// Whether a `[bots.<handle>]` declaration configures it.
    pub declared: bool,
}

/// A part of a bot's answer to a Discord message that is not known to have
/// been sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsentPart {
    /// Discord's ID for the message it answers.
    pub answers: String,
    pub part: u32,
    pub text: String,
    pub state: UnsentState,
}

/// Why a part is not known to be sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnsentState {
    /// It waits for its turn or a connection.
    Pending,
    /// It is being sent, or sent again after a send went unanswered.
    Sending,
    /// Its send went unanswered too long ago to retry safely; it may or may
    /// not have arrived.
    Uncertain,
    /// Discord refused it.
    Failed { error: String },
}

/// How a bot's Discord connection is doing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscordConnection {
    Connecting,
    Connected,
    /// It failed, and is retried; `error` says why.
    Failed {
        error: String,
    },
}

/// What a bot's declaration says, read when asked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BotDefinition {
    Valid(Box<BotSettings>),
    /// A retained repository with no matching declaration.
    Undeclared,
}

/// A bot's settings from its declaration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotSettings {
    /// Display name.
    pub name: String,
    /// Configured avatar image bytes.
    pub avatar: Option<Vec<u8>>,
    /// The harness it runs on, or the server's default.
    pub harness: Option<String>,
    /// The model it runs, or the harness's default.
    pub model: Option<String>,
    /// Its `[[schedule]]` tables, in order.
    pub schedules: Vec<BotSchedule>,
    /// Its `[dream]` table.
    pub dreams: DreamSettings,
    /// Its `[discord]` table, when it has one.
    pub discord: Option<DiscordSettings>,
}

/// The Discord application a bot speaks through, from the `[discord]` table
/// of its declaration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscordSettings {
    /// The Discord user whose direct messages it accepts.
    pub owner: String,
    pub token: TokenSource,
}

/// Where a bot's token is read from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenSource {
    File { path: String },
    Env { name: String },
}

/// When a bot dreams on its own, from the `[dream]` table of its
/// declaration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DreamSettings {
    pub idle: DreamIdle,
    /// Its `cron` and `tz`, when it has a cron.
    pub schedule: Option<ScheduleTiming>,
}

/// Whether a bot dreams once its home is idle after new activity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DreamIdle {
    /// Once its home has been idle for `after`.
    After { after: jiff::SignedDuration },
    /// Never on its own: `after_idle = "never"`.
    Never,
    /// Never: `after_idle` is neither a duration nor `"never"`.
    Invalid { error: String },
}

/// A prompt a bot gets on a schedule, from a `[[schedule]]` table of its
/// declaration or from `schedules.toml` in its repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotSchedule {
    /// Unique within the bot and its source; its firings are kept under it.
    pub name: String,
    pub prompt: String,
    pub timing: ScheduleTiming,
    /// Where the schedule is declared.
    pub source: ScheduleSource,
    /// Where its runs execute: the bot's home thread or an isolated thread.
    pub target: ScheduleTarget,
    /// A skill whose `skills/<name>/SKILL.md` is included in the prompt.
    pub skill: Option<String>,
}

/// Where a bot's schedule is declared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleSource {
    /// A `[[bots.<handle>.schedule]]` table in `config.toml`.
    Config,
    /// A `[[schedule]]` table in the bot repository's `schedules.toml` at
    /// `HEAD`.
    Repo,
}

impl ScheduleSource {
    /// Its stored name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Config => "config",
            Self::Repo => "repo",
        }
    }

    /// Parses its stored name.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "config" => Some(Self::Config),
            "repo" => Some(Self::Repo),
            _ => None,
        }
    }
}

/// Where a scheduled run executes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleTarget {
    /// The bot's home thread.
    #[default]
    Home,
    /// An isolated thread parented to the bot's home, keeping scheduled
    /// background work out of the home transcript.
    Isolated,
}

impl ScheduleTarget {
    /// Parses its configuration spelling.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "home" => Some(Self::Home),
            "isolated" => Some(Self::Isolated),
            _ => None,
        }
    }
}

/// When a schedule fires.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleTiming {
    /// At each occurrence of `cron` in time zone `tz`, the server's own
    /// when unset.
    Cron { cron: String, tz: Option<String> },
    /// Never: the table cannot be read as a schedule.
    Invalid { error: String },
}

/// One commit in a bot's history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotCommit {
    /// The full Git object name.
    pub revision: String,
    /// The message's first line.
    pub summary: String,
    /// Unix seconds.
    pub at: i64,
}

/// Show a bot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "cli", derive(clap::Args))]
pub struct ShowBot {
    pub handle: BotHandle,
}

/// A bot's latest commits, newest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "cli", derive(clap::Args))]
pub struct ReadBotHistory {
    pub handle: BotHandle,
    /// At most this many.
    #[cfg_attr(feature = "cli", arg(short = 'n', long, default_value_t = 20))]
    pub limit: u16,
}

/// Commits returned by `bot.history`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotHistory {
    pub commits: Vec<BotCommit>,
}

/// Undo one commit of a bot by committing its inverse.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "cli", derive(clap::Args))]
pub struct RevertBot {
    pub handle: BotHandle,
    /// The commit to undo.
    pub revision: String,
}

/// A bot's home thread, where it talks with its owner, created on first use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "cli", derive(clap::Args))]
pub struct OpenBotHome {
    pub handle: BotHandle,
}

/// The home thread `bot.home` opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotHome {
    pub thread: ThreadId,
}

/// Search your home transcript for earlier messages and entries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SearchHistory {
    /// Full-text query over the bot's home transcript.
    pub query: String,
    /// At most this many hits, 1 to 50 (10 when omitted).
    #[serde(default)]
    pub limit: Option<u16>,
}

/// One matching entry from a bot's home transcript.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryHit {
    /// The entry's message reference in the bot's home, such as `[m42]`.
    pub message: MessageRef,
    /// The entry's id.
    pub entry: EntryId,
    /// When the entry was recorded.
    pub created_at: jiff::Timestamp,
    /// Matching text with control characters replaced by spaces.
    pub snippet: String,
}

/// Matches from a bot's home transcript search.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryHits {
    pub hits: Vec<HistoryHit>,
}

/// Remind yourself of something later. When it is due, your home thread
/// gets `text` as a new message, even after the server restarts. Returns
/// the reminder, whose id cancels it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SetReminder {
    /// When, as an RFC 3339 instant with its offset, such as
    /// `2026-12-12T09:00:00-05:00`.
    #[schemars(with = "String")]
    pub at: jiff::Timestamp,
    /// What to remind yourself of.
    pub text: String,
}

/// React to a message with an emoji, as in a chat. On Discord the reaction
/// shows on the message itself. Reacting again with the same emoji changes
/// nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct React {
    /// The message, by the reference it was introduced with, such as
    /// `[m42]`; the latest message you were sent when omitted.
    #[serde(default)]
    #[schemars(with = "Option<String>")]
    pub message: Option<MessageRef>,
    /// One emoji, such as `👍`.
    pub emoji: String,
}

/// Reply to a message, quoting it, as in a chat: on Discord when that
/// message came from there, at once, while you keep working. Your final
/// answer still goes to the message that started this run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Reply {
    /// The message, by the reference it was introduced with, such as
    /// `[m42]`; the latest message you were sent when omitted.
    #[serde(default)]
    #[schemars(with = "Option<String>")]
    pub message: Option<MessageRef>,
    /// What to say, in Markdown.
    pub text: String,
}

/// A short name for a message in a bot's home, written `[m42]`, by which
/// the bot's tools refer to it. `m42` is read too.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct MessageRef(u64);

impl MessageRef {
    #[must_use]
    pub const fn new(seq: u64) -> Self {
        Self(seq)
    }

    /// The sequence number of the message's entry.
    #[must_use]
    pub const fn seq(self) -> u64 {
        self.0
    }
}

impl std::fmt::Display for MessageRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[m{}]", self.0)
    }
}

/// A message reference that does not read as `[m42]` or `m42`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0:?} is not a message reference such as [m42]")]
pub struct InvalidMessageRef(String);

impl std::str::FromStr for MessageRef {
    type Err = InvalidMessageRef;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let bare = text
            .trim()
            .strip_prefix('[')
            .and_then(|inner| inner.strip_suffix(']'))
            .unwrap_or_else(|| text.trim());
        bare.strip_prefix('m')
            .filter(|digits| digits.bytes().all(|byte| byte.is_ascii_digit()))
            .and_then(|digits| digits.parse().ok())
            .map(Self)
            .ok_or_else(|| InvalidMessageRef(text.to_owned()))
    }
}

impl TryFrom<String> for MessageRef {
    type Error = InvalidMessageRef;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        text.parse()
    }
}

impl From<MessageRef> for String {
    fn from(reference: MessageRef) -> Self {
        reference.to_string()
    }
}

/// Cancel a reminder that has not come due.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "cli", derive(clap::Args))]
pub struct CancelReminder {
    pub reminder: ReminderId,
}

/// List a bot's reminders, newest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "cli", derive(clap::Args))]
pub struct ListReminders {
    pub handle: BotHandle,
}

/// Reminders returned by `reminders.list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReminderList {
    pub reminders: Vec<Reminder>,
}

/// A bot's reminder to itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reminder {
    pub id: ReminderId,
    pub bot: BotHandle,
    pub due: jiff::Timestamp,
    pub text: String,
    pub state: ReminderState,
}

/// Whether a reminder came due. The first of cancelling and coming due wins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReminderState {
    Pending,
    /// It came due and started `run` in the bot's home.
    Fired {
        run: RunId,
    },
    Cancelled,
}

/// Start a dream: a thread that tidies the bot's memory in a worktree of
/// its repository, from what its home did since its last dream, and is
/// merged back when it finishes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "cli", derive(clap::Args))]
pub struct StartDream {
    pub handle: BotHandle,
}

/// List a bot's dreams, newest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "cli", derive(clap::Args))]
pub struct ListDreams {
    pub handle: BotHandle,
}

/// Dreams returned by `bot.dreams`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DreamList {
    pub dreams: Vec<Dream>,
}

/// A bot's dream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dream {
    pub id: DreamId,
    pub bot: BotHandle,
    pub state: DreamState,
}

/// Where a dream stands. A bot dreams one dream at a time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DreamState {
    /// Its worktree and thread are being made.
    Preparing,
    /// Its thread is working.
    Dreaming { thread: ThreadId },
    /// Its changes are in the bot, as of `revision`.
    Integrated { revision: String },
    /// Its changes conflicted with the bot's own since it started. They are
    /// kept on `branch`, checked out at `path`, and `DREAMS.md` says so.
    Conflicted { branch: String, path: String },
    /// Its thread did not finish, so nothing of it was kept.
    Discarded,
}
