//! `viz harness` and `viz env`: what an environment can run, and where.

use std::io;

use clap::Subcommand;
use clap_complete::ArgValueCandidates;
use viz_client::protocol::{Harness, HarnessOptions, ListEnvironments, ListHarnesses};

use crate::{
    complete,
    context::{Context, Exit, WireName as _, WriteText},
    error::Result,
};

/// `viz harness`.
#[derive(Debug, Subcommand)]
pub enum HarnessCommand {
    /// List the harnesses this environment runs, and their options.
    List,
    /// Show a harness's options for a model, such as its thinking levels.
    Options {
        #[arg(add = ArgValueCandidates::new(complete::harnesses))]
        harness: String,
        #[arg(add = ArgValueCandidates::new(complete::models))]
        model: String,
    },
}

/// `viz env`.
#[derive(Debug, Clone, Copy, Subcommand)]
pub enum EnvCommand {
    /// List the configured server's environment and its peers.
    List,
}

impl HarnessCommand {
    pub async fn run(self, context: &Context) -> Result<Exit> {
        match self {
            Self::List => {
                let harnesses = context.client.request(&ListHarnesses {}).await?.harnesses;
                context.print(&harnesses, |out| {
                    for harness in &harnesses {
                        harness.write_text(out)?;
                    }
                    Ok(())
                })
            }
            Self::Options { harness, model } => {
                let harness = context
                    .client
                    .request(&HarnessOptions { harness, model })
                    .await?
                    .harness;
                context.print(&harness, |out| harness.write_text(out))
            }
        }
    }
}

impl EnvCommand {
    /// Lists environments. A selected peer still gets the configured
    /// server's list: only the gateway knows the whole network.
    pub async fn run(self, context: &Context) -> Result<Exit> {
        match self {
            Self::List => {
                let environments = context
                    .client
                    .request(&ListEnvironments {})
                    .await?
                    .environments;
                context.print(&environments, |out| {
                    for environment in &environments {
                        writeln!(
                            out,
                            "{:<16} {}",
                            environment.id,
                            environment.status.wire_name()
                        )?;
                    }
                    Ok(())
                })
            }
        }
    }
}

impl WriteText for Harness {
    /// The harness, then each option with choices.
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()> {
        let default = if self.default { "  (default)" } else { "" };
        write!(out, "{:<16} {}", self.id, self.name)?;
        if let Some(info) = &self.agent_info {
            let label = info.title.as_deref().unwrap_or(&info.name);
            write!(out, "  [{label} {}]", info.version)?;
        }
        writeln!(out, "{default}")?;
        for option in &self.options {
            let choices: Vec<_> = option
                .choices
                .iter()
                .map(|choice| choice.value.as_str())
                .collect();
            if !choices.is_empty() {
                writeln!(out, "    {}: {}", option.id, choices.join(", "))?;
            }
            for choice in &option.choices {
                if let Some(levels) = &choice.thinking {
                    let values: Vec<_> = levels
                        .choices
                        .iter()
                        .map(|level| level.value.as_str())
                        .collect();
                    writeln!(
                        out,
                        "      {} {}: {}",
                        choice.value,
                        levels.id,
                        values.join(", ")
                    )?;
                }
            }
        }
        Ok(())
    }
}
