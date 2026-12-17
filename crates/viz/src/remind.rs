use std::time::{SystemTime, UNIX_EPOCH};

use clap::{ArgGroup, Args, Subcommand};
use viz_protocol::{Request, Response, TimerId};

use crate::{
    context::Context,
    error::{Error, Exit, Result},
};
#[derive(Debug, Subcommand)]
pub enum RemindCommand {
    /// Schedule a reminder or recurring timer.
    Add(AddArgs),
    /// List scheduled reminders and timers.
    List(ListArgs),
    /// Cancel a scheduled reminder or timer.
    Cancel {
        /// Timer identifier.
        id: TimerId,
    },
}
impl RemindCommand {
    pub async fn run(self, context: &Context) -> Result<Exit> {
        match self {
            Self::Add(args) => Self::add(context, args).await,
            Self::List(args) => Self::list(context, args).await,
            Self::Cancel { id } => Self::cancel(context, id).await,
        }
    }

    async fn add(context: &Context, args: AddArgs) -> Result<Exit> {
        let prompt = args.prompt.join(" ");
        if prompt.trim().is_empty() {
            return Err(Error::InvalidInput("reminder prompt is empty".into()));
        }
        let due_at = args.due_at()?;
        let bot = match args.bot {
            Some(bot) => bot,
            None => Self::calling_bot(context).await?,
        };
        let response = context
            .request(Request::BotRemind {
                bot,
                due_at,
                recurrence: args.recurrence,
                prompt,
                reply_to: args.reply_to,
            })
            .await?;
        let Response::Timer(timer) = response else {
            return Err(Error::unexpected("bot.remind", &response));
        };
        context.print(&timer)?;
        Ok(Exit::Success)
    }

    /// The bot whose home thread runs this command (`$VIZ_THREAD`).
    async fn calling_bot(context: &Context) -> Result<String> {
        let thread = Context::calling_thread(None, "--bot")?;
        let response = context
            .request(Request::ThreadGet { id: thread.clone() })
            .await?;
        let Response::Thread(detail) = response else {
            return Err(Error::unexpected("thread.get", &response));
        };
        detail.summary.bot.ok_or_else(|| {
            Error::InvalidInput(format!(
                "thread {thread} is not a bot's home thread; pass --bot"
            ))
        })
    }

    async fn list(context: &Context, args: ListArgs) -> Result<Exit> {
        let response = context
            .request(Request::BotReminders { bot: args.bot })
            .await?;
        let Response::Timers { timers } = response else {
            return Err(Error::unexpected("bot.reminders", &response));
        };
        context.print(timers.as_slice())?;
        Ok(Exit::Success)
    }

    async fn cancel(context: &Context, id: TimerId) -> Result<Exit> {
        let response = context
            .request(Request::BotCancelReminder { id: id.clone() })
            .await?;
        context.expect_ok("bot.cancel_reminder", &response, |out| {
            writeln!(out, "cancelled {id}")
        })
    }
}
#[derive(Debug, Args)]
#[command(group(ArgGroup::new("when").required(true).args(["at", "in_seconds"])))]
pub struct AddArgs {
    /// Bot handle; defaults to the bot whose home thread runs this command
    /// (`$VIZ_THREAD`).
    #[arg(long)]
    bot: Option<String>,
    /// Trigger time as Unix milliseconds.
    #[arg(long, value_name = "UNIX_MS", conflicts_with = "in_seconds")]
    at: Option<i64>,
    /// Trigger after this many seconds.
    #[arg(long = "in", value_name = "SECONDS", conflicts_with = "at")]
    in_seconds: Option<u64>,
    /// Five-field cron expression for a recurring timer.
    #[arg(long)]
    recurrence: Option<String>,
    /// Discord channel identifier for replies.
    #[arg(long)]
    reply_to: Option<String>,
    /// Prompt delivered when the timer fires.
    prompt: Vec<String>,
}
impl AddArgs {
    fn due_at(&self) -> Result<i64> {
        if let Some(at) = self.at {
            return Ok(at);
        }
        let overflow = || Error::InvalidInput("reminder time overflows".into());
        let seconds = self.in_seconds.ok_or_else(overflow)?;
        let millis = seconds
            .checked_mul(1000)
            .and_then(|millis| i64::try_from(millis).ok())
            .ok_or_else(overflow)?;
        Self::now_ms().checked_add(millis).ok_or_else(overflow)
    }

    fn now_ms() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| {
                i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
            })
    }
}
#[derive(Debug, Args)]
pub struct ListArgs {
    /// Only this bot's reminders.
    #[arg(long)]
    bot: Option<String>,
}
