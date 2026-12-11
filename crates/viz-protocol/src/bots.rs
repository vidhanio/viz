//! Bots: persistent agents whose personality, memory and skills are files in
//! a Git repository they edit themselves. Every change to a bot is a commit,
//! so its history is the undo.

use serde::{Deserialize, Serialize};

use crate::{BotHandle, ThreadId};

/// A bot, as its repository describes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bot {
    pub handle: BotHandle,
    /// The bot's repository on its server.
    pub path: String,
    pub definition: BotDefinition,
}

/// What a bot's `bot.toml` says, read when asked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BotDefinition {
    Valid(BotSettings),
    /// The file cannot be read as a bot's settings.
    Invalid {
        error: String,
    },
}

/// A bot's settings from its `bot.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotSettings {
    /// Display name.
    pub name: String,
    /// The harness it runs on, or the server's default.
    pub harness: Option<String>,
    /// The model it runs, or the harness's default.
    pub model: Option<String>,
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

/// List this environment's bots.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "cli", derive(clap::Args))]
#[expect(
    clippy::empty_structs_with_brackets,
    reason = "empty params read as an empty JSON object"
)]
pub struct ListBots {}

/// Bots returned by `bots.list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotList {
    pub bots: Vec<Bot>,
}

/// Show a bot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "cli", derive(clap::Args))]
pub struct ShowBot {
    pub handle: BotHandle,
}

/// Create a bot: a repository with starter files, committed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "cli", derive(clap::Args))]
pub struct CreateBot {
    pub handle: BotHandle,
    /// Display name; defaults to the handle.
    #[cfg_attr(feature = "cli", arg(long))]
    pub name: Option<String>,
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
