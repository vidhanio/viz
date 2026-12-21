use std::{collections::BTreeMap, path::Path};

use clap::Subcommand;
use serde::Serialize;
use viz_config::{Component, Environment};

use crate::{
    context::Context,
    error::{Exit, Result},
    output::{Output, Text},
};
#[derive(Debug, Subcommand)]
pub enum HarnessCommand {
    /// List configured harnesses and their options.
    List,
}
impl HarnessCommand {
    pub async fn run(self, context: &Context) -> Result<Exit> {
        match self {
            Self::List => {
                let snapshot = context.snapshot().await?;
                context.print(snapshot.harnesses.as_slice())?;
                Ok(Exit::Success)
            }
        }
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
        let local = viz_client::Endpoint::resolve(None, config)?;
        let mut entries = vec![EnvironmentEntry {
            name: "local".to_owned(),
            endpoint: local.to_string(),
            local: true,
        }];
        let configured: BTreeMap<String, Environment> = Component::Environments.load(config)?;
        entries.extend(
            configured
                .into_iter()
                .filter(|(name, _)| name != "local")
                .map(|(name, environment)| {
                    let local = matches!(&environment.endpoint, viz_config::Endpoint::Local);
                    EnvironmentEntry {
                        endpoint: environment.endpoint.to_string(),
                        name,
                        local,
                    }
                }),
        );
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
