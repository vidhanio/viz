//! `viz bot`: bots' repositories, their history, and editing their files.

use std::{future::ready, io, path::Path};

use clap::Subcommand;
use viz_client::{
    editor::Editor,
    protocol::{
        Bot, BotCommit, BotDefinition, BotHandle, BotHistory, BotHome, BotList, CancelReminder,
        CreateBot, DiscordConnection, DiscordSettings, Dream, DreamIdle, DreamList, DreamState,
        ListBots, ListDreams, ListReminders, OpenBotHome, ReadBotHistory, Reminder, ReminderList,
        ReminderState, RevertBot, ScheduleTiming, ShowBot, StartDream, TokenSource, UnsentState,
    },
};

use crate::{
    context::{Context, Exit},
    error::{Error, Result},
    operation::{BotOperation, Leaf},
};

/// `viz bot`.
#[derive(Debug, Subcommand)]
pub enum BotCommand {
    /// Open a bot's files in `$VISUAL` or `$EDITOR`. The bot's next commit
    /// records the edits.
    Edit {
        handle: BotHandle,
        /// A file within the bot, such as `SOUL.md`; the bot's directory
        /// when omitted.
        file: Option<String>,
    },
    #[command(flatten)]
    Operation(BotOperation),
}

impl BotCommand {
    pub async fn run(self, context: &Context) -> Result<Exit> {
        match self {
            Self::Edit { handle, file } => Self::edit(context, handle, file).await,
            Self::Operation(operation) => operation.run(context).await,
        }
    }

    async fn edit(context: &Context, handle: BotHandle, file: Option<String>) -> Result<Exit> {
        if !context.same_host {
            return Err(Error::RemoteBot(handle));
        }
        let bot = context.client.request(&ShowBot { handle }).await?;
        let path = Path::new(&bot.path).join(file.unwrap_or_default());
        let editor = Editor::from_env()?;
        let status = editor
            .open(&path)
            .status()
            .await
            .map_err(|source| Error::Editor {
                program: editor.program().to_owned(),
                source,
            })?;
        Ok(if status.success() {
            Exit::Success
        } else {
            Exit::Failure
        })
    }
}

fn write_bot(out: &mut dyn io::Write, bot: &Bot) -> io::Result<()> {
    match &bot.definition {
        BotDefinition::Valid(settings) => {
            writeln!(out, "{:<20} {:<24} {}", bot.handle, settings.name, bot.path)?;
            for schedule in &settings.schedules {
                write_timing(
                    out,
                    &format!("schedule {}", schedule.name),
                    &schedule.timing,
                )?;
            }
            match &settings.dreams.idle {
                DreamIdle::After { after } => writeln!(out, "  dreams after idle: {after:#}")?,
                DreamIdle::Never => writeln!(out, "  dreams after idle: never")?,
                DreamIdle::Invalid { error } => {
                    writeln!(out, "  dreams after idle: invalid: {error}")?;
                }
            }
            if let Some(timing) = &settings.dreams.schedule {
                write_timing(out, "dreams", timing)?;
            }
            if let Some(discord) = &settings.discord {
                write_discord(out, bot, discord)?;
            }
            Ok(())
        }
        BotDefinition::Invalid { error } => writeln!(
            out,
            "{:<20} {:<24} {}\n  invalid bot.toml: {error}",
            bot.handle, "?", bot.path
        ),
    }
}

fn write_discord(out: &mut dyn io::Write, bot: &Bot, discord: &DiscordSettings) -> io::Result<()> {
    let token = match &discord.token {
        TokenSource::Inline => {
            "inline (readable by anyone who can read this repository)".to_owned()
        }
        TokenSource::File { path } => format!("from {path}"),
        TokenSource::Env { name } => format!("from ${name}"),
    };
    let connection = match &bot.discord {
        None => "not connected".to_owned(),
        Some(DiscordConnection::Connecting) => "connecting".to_owned(),
        Some(DiscordConnection::Connected) => "connected".to_owned(),
        Some(DiscordConnection::Failed { error }) => format!("failed: {error}"),
    };
    writeln!(
        out,
        "  discord: owner {}, token {token}, {connection}",
        discord.owner
    )?;
    for unsent in &bot.unsent {
        let state = match &unsent.state {
            UnsentState::Pending => "pending".to_owned(),
            UnsentState::Sending => "sending".to_owned(),
            UnsentState::Uncertain => "uncertain: it may or may not have arrived".to_owned(),
            UnsentState::Failed { error } => format!("failed: {error}"),
        };
        writeln!(
            out,
            "  answer to {} (part {}): {state}",
            unsent.answers,
            unsent.part + 1
        )?;
    }
    Ok(())
}

fn write_timing(out: &mut dyn io::Write, what: &str, timing: &ScheduleTiming) -> io::Result<()> {
    match timing {
        ScheduleTiming::Cron { cron, tz } => writeln!(
            out,
            "  {what}: {cron} {}",
            tz.as_deref().unwrap_or("(server time)")
        ),
        ScheduleTiming::Invalid { error } => writeln!(out, "  {what}: invalid: {error}"),
    }
}

fn write_commit(out: &mut dyn io::Write, commit: &BotCommit) -> io::Result<()> {
    let short = commit.revision.get(..12).unwrap_or(&commit.revision);
    writeln!(out, "{short}  {}", commit.summary)
}

fn write_reminder(out: &mut dyn io::Write, reminder: &Reminder) -> io::Result<()> {
    let state = match reminder.state {
        ReminderState::Pending => "pending".to_owned(),
        ReminderState::Fired { run } => format!("fired {run}"),
        ReminderState::Cancelled => "cancelled".to_owned(),
    };
    writeln!(
        out,
        "{}  {}  {state}\n  {}",
        reminder.id, reminder.due, reminder.text
    )
}

fn write_dream(out: &mut dyn io::Write, dream: &Dream) -> io::Result<()> {
    let state = match &dream.state {
        DreamState::Preparing => "preparing".to_owned(),
        DreamState::Dreaming { thread } => format!("dreaming in {thread}"),
        DreamState::Integrated { revision } => format!("integrated at {revision}"),
        DreamState::Conflicted { branch, path } => {
            format!("conflicted; kept on {branch} at {path}")
        }
        DreamState::Discarded => "discarded".to_owned(),
    };
    writeln!(out, "{}  {state}", dream.id)
}

impl Leaf for ListBots {
    type Args = Self;

    fn params(args: &Self, _: &Context) -> impl Future<Output = Result<Self>> {
        ready(Ok(*args))
    }

    fn present(_: Self, _: Self, response: BotList, context: &Context) -> Result<Exit> {
        let bots = response.bots;
        context.print(&bots, |out| {
            bots.iter().try_for_each(|bot| write_bot(out, bot))
        })
    }
}

impl Leaf for ShowBot {
    type Args = Self;

    fn params(args: &Self, _: &Context) -> impl Future<Output = Result<Self>> {
        ready(Ok(args.clone()))
    }

    fn present(_: Self, _: Self, response: Bot, context: &Context) -> Result<Exit> {
        context.print(&response, |out| write_bot(out, &response))
    }
}

impl Leaf for CreateBot {
    type Args = Self;

    fn params(args: &Self, _: &Context) -> impl Future<Output = Result<Self>> {
        ready(Ok(args.clone()))
    }

    fn present(_: Self, _: Self, response: Bot, context: &Context) -> Result<Exit> {
        context.print(&response, |out| write_bot(out, &response))
    }
}

impl Leaf for ReadBotHistory {
    type Args = Self;

    fn params(args: &Self, _: &Context) -> impl Future<Output = Result<Self>> {
        ready(Ok(args.clone()))
    }

    fn present(_: Self, _: Self, response: BotHistory, context: &Context) -> Result<Exit> {
        let commits = response.commits;
        context.print(&commits, |out| {
            commits
                .iter()
                .try_for_each(|commit| write_commit(out, commit))
        })
    }
}

impl Leaf for RevertBot {
    type Args = Self;

    fn params(args: &Self, _: &Context) -> impl Future<Output = Result<Self>> {
        ready(Ok(args.clone()))
    }

    fn present(_: Self, _: Self, response: BotCommit, context: &Context) -> Result<Exit> {
        context.print(&response, |out| write_commit(out, &response))
    }
}

impl Leaf for OpenBotHome {
    type Args = Self;

    fn params(args: &Self, _: &Context) -> impl Future<Output = Result<Self>> {
        ready(Ok(args.clone()))
    }

    fn present(_: Self, _: Self, response: BotHome, context: &Context) -> Result<Exit> {
        context.print(&response, |out| writeln!(out, "{}", response.thread))
    }
}

impl Leaf for ListReminders {
    type Args = Self;

    fn params(args: &Self, _: &Context) -> impl Future<Output = Result<Self>> {
        ready(Ok(args.clone()))
    }

    fn present(_: Self, _: Self, response: ReminderList, context: &Context) -> Result<Exit> {
        let reminders = response.reminders;
        context.print(&reminders, |out| {
            reminders
                .iter()
                .try_for_each(|reminder| write_reminder(out, reminder))
        })
    }
}

impl Leaf for CancelReminder {
    type Args = Self;

    fn params(args: &Self, _: &Context) -> impl Future<Output = Result<Self>> {
        ready(Ok(*args))
    }

    fn present(_: Self, _: Self, response: Reminder, context: &Context) -> Result<Exit> {
        context.print(&response, |out| write_reminder(out, &response))
    }
}

impl Leaf for StartDream {
    type Args = Self;

    fn params(args: &Self, _: &Context) -> impl Future<Output = Result<Self>> {
        ready(Ok(args.clone()))
    }

    fn present(_: Self, _: Self, response: Dream, context: &Context) -> Result<Exit> {
        context.print(&response, |out| write_dream(out, &response))
    }
}

impl Leaf for ListDreams {
    type Args = Self;

    fn params(args: &Self, _: &Context) -> impl Future<Output = Result<Self>> {
        ready(Ok(args.clone()))
    }

    fn present(_: Self, _: Self, response: DreamList, context: &Context) -> Result<Exit> {
        let dreams = response.dreams;
        context.print(&dreams, |out| {
            dreams.iter().try_for_each(|dream| write_dream(out, dream))
        })
    }
}
