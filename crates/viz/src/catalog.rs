//! `viz harness` and `viz env`: what an environment can run, and where.

use std::io;

use clap::Subcommand;
use clap_complete::ArgValueCandidates;
use viz_client::protocol::{
    Harness, HarnessOptions, ImportSession, ListEnvironments, ListHarnessSessions, ListHarnesses,
};

use crate::{
    complete,
    context::{Context, Exit, WireName as _, WriteText},
    error::Result,
    project::ProjectRef,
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
    /// List the sessions a harness saved for a project, or for its default
    /// directory.
    Sessions {
        #[arg(add = ArgValueCandidates::new(complete::harnesses))]
        harness: String,
        /// The project (path, name, or ID).
        #[arg(long, add = ArgValueCandidates::new(complete::projects))]
        project: Option<ProjectRef>,
        /// Continue from a previous page's cursor.
        #[arg(long)]
        cursor: Option<String>,
    },
    /// Open a harness's saved session as a thread, and print its ID.
    Import {
        #[arg(add = ArgValueCandidates::new(complete::harnesses))]
        harness: String,
        session: String,
        /// The project (path, name, or ID) to file it under.
        #[arg(long, add = ArgValueCandidates::new(complete::projects))]
        project: Option<ProjectRef>,
        /// A title; defaults to the session's.
        #[arg(long)]
        title: Option<String>,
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
            Self::Sessions {
                harness,
                project,
                cursor,
            } => Self::sessions(context, harness, project, cursor).await,
            Self::Import {
                harness,
                session,
                project,
                title,
            } => {
                let project = ProjectRef::optional_path(project, &context.client).await?;
                let launched = context
                    .client
                    .request(&ImportSession {
                        harness,
                        session,
                        project,
                        title,
                    })
                    .await?;
                context.print(&launched, |out| writeln!(out, "{}", launched.thread))
            }
        }
    }

    async fn sessions(
        context: &Context,
        harness: String,
        project: Option<ProjectRef>,
        cursor: Option<String>,
    ) -> Result<Exit> {
        let project = ProjectRef::optional_path(project, &context.client).await?;
        let sessions = context
            .client
            .request(&ListHarnessSessions {
                harness,
                project,
                cursor,
            })
            .await?;
        context.print(&sessions, |out| {
            if !sessions.supported {
                return writeln!(out, "this harness cannot list its sessions");
            }
            for session in &sessions.sessions {
                let title = session.title.as_deref().unwrap_or("Untitled");
                write!(out, "{}  {title}  {}", session.id, session.cwd)?;
                match session.thread {
                    Some(thread) => writeln!(out, "  (thread {thread})")?,
                    None => writeln!(out)?,
                }
            }
            if let Some(next) = &sessions.next {
                writeln!(out, "more: --cursor {next}")?;
            }
            Ok(())
        })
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
        writeln!(out, "{:<16} {}{default}", self.id, self.name)?;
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
