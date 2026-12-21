use std::path::Path;

use clap::Subcommand;
use serde::Serialize;
use viz_protocol::methods;

use crate::{
    context::Context,
    error::{Exit, Result},
    output::{Output, Text},
};
#[derive(Debug, Subcommand)]
pub enum HarnessCommand {
    /// List configured harnesses, models, thinking levels, and options.
    List,
    /// Re-probe configured harnesses and print the refreshed catalog.
    Refresh,
}
impl HarnessCommand {
    pub async fn run(self, context: &Context) -> Result<Exit> {
        let harnesses = match self {
            Self::List => context.snapshot().await?.harnesses,
            Self::Refresh => context.call(methods::HarnessesRefresh).await?,
        };
        context.print(harnesses.as_slice())?;
        Ok(Exit::Success)
    }
}
#[derive(Debug, Subcommand)]
pub enum EnvCommand {
    /// List this machine and configured peer environments.
    List,
}
impl EnvCommand {
    pub fn run(self, config: Option<&Path>, json: bool) -> Result<Exit> {
        match self {
            Self::List => Self::list(config, json),
        }
    }

    fn list(config: Option<&Path>, json: bool) -> Result<Exit> {
        let entries: Vec<EnvironmentEntry> = viz_client::ClientConfig::endpoints(config)?
            .into_iter()
            .map(|target| EnvironmentEntry {
                name: target.id.to_string(),
                endpoint: target.endpoint.to_string(),
                local: target.local,
            })
            .collect();
        Output::new(json).print(entries.as_slice())?;
        Ok(Exit::Success)
    }
}
#[derive(Debug, Serialize)]
struct EnvironmentEntry {
    name: String,
    endpoint: String,
    local: bool,
}
impl Text for EnvironmentEntry {
    fn write_text(&self, out: &mut dyn std::io::Write) -> std::io::Result<()> {
        let local = if self.local { "  (local)" } else { "" };
        writeln!(out, "{:<16} {}{local}", self.name, self.endpoint)
    }
}
