//! `viz harness` and `viz env`: what an environment can run, and where.

use std::{future::ready, io};

use clap::Subcommand;
use viz_client::protocol::{
    EnvironmentList, Harness, HarnessOptions, HarnessOptionsResult, ListEnvironments,
};

use crate::{
    context::{Context, Exit, WireName as _, WriteText},
    error::Result,
    operation::{HarnessOperation, Leaf},
};

/// `viz harness`.
#[derive(Debug, Subcommand)]
pub enum HarnessCommand {
    /// List configured harnesses and their options.
    List,
    #[command(flatten)]
    Operation(HarnessOperation),
}

impl HarnessCommand {
    pub async fn run(self, context: &Context) -> Result<Exit> {
        match self {
            Self::List => Self::list(context),
            Self::Operation(operation) => operation.run(context).await,
        }
    }

    fn list(context: &Context) -> Result<Exit> {
        let harnesses = &context.hello.harnesses;
        context.print(harnesses, |out| {
            for harness in harnesses {
                harness.write_text(out)?;
            }
            Ok(())
        })
    }
}

impl Leaf for HarnessOptions {
    type Args = Self;

    fn params(args: &Self, _: &Context) -> impl Future<Output = Result<Self>> {
        ready(Ok(args.clone()))
    }

    fn present(
        _: Self,
        _: Self,
        response: HarnessOptionsResult,
        context: &Context,
    ) -> Result<Exit> {
        let harness = response.harness;
        context.print(&harness, |out| harness.write_text(out))
    }
}

/// Lists environments. A selected peer still gets the configured server's
/// list: only the gateway knows the whole network.
impl Leaf for ListEnvironments {
    type Args = Self;

    fn params(args: &Self, _: &Context) -> impl Future<Output = Result<Self>> {
        ready(Ok(*args))
    }

    fn present(_: Self, _: Self, response: EnvironmentList, context: &Context) -> Result<Exit> {
        let environments = response.environments;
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
                .choices()
                .iter()
                .map(|choice| choice.value.as_str())
                .collect();
            if !choices.is_empty() {
                writeln!(out, "    {}: {}", option.id, choices.join(", "))?;
            }
            for choice in option.choices() {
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
