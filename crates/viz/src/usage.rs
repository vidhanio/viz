//! `viz usage`: subscription usage limits for providers configured here.

use clap::Args;
use viz_protocol::{Request, Response};

use crate::{
    context::Context,
    error::{Error, Exit, Result},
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
            let response = context.request(Request::SubscriptionsRefresh).await?;
            let Response::Subscriptions { subscriptions } = response else {
                return Err(Error::unexpected("subscriptions.refresh", &response));
            };
            subscriptions
        } else {
            let response = context.request(Request::WorkspaceSnapshot).await?;
            let Response::WorkspaceSnapshot(snapshot) = response else {
                return Err(Error::unexpected("workspace.snapshot", &response));
            };
            snapshot.subscriptions
        };
        if subscriptions.is_empty() && !context.is_json() {
            context.print_ok(|out| writeln!(out, "No subscription usage limits available."))?;
        } else {
            context.print(subscriptions.as_slice())?;
        }
        Ok(Exit::Success)
    }
}
