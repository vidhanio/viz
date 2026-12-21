//! `viz usage`: subscription usage limits for providers configured here.

use clap::Args;
use viz_protocol::methods;

use crate::{
    context::Context,
    error::{Exit, Result},
};

/// `viz usage`.
#[derive(Debug, Args)]
pub struct UsageArgs {
    /// Force a fresh probe before printing.
    #[arg(long)]
    refresh: bool,
}

impl UsageArgs {
    pub async fn run(self, context: &Context) -> Result<Exit> {
        let subscriptions = if self.refresh {
            context.call(methods::SubscriptionsRefresh).await?
        } else {
            context.snapshot().await?.subscriptions
        };
        if subscriptions.is_empty() && !context.is_json() {
            context.print_ok(|out| writeln!(out, "No subscription usage limits available."))?;
        } else {
            context.print(subscriptions.as_slice())?;
        }
        Ok(Exit::Success)
    }
}
