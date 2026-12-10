//! What every connected command shares: the server it talks to, how it
//! prints (text for people, `snake_case` JSON for scripts and agents), and the
//! exit status both can branch on.

use std::{
    io::{self, Write as _},
    process::ExitCode,
    time::Duration,
};

use clap::Args;
use clap_complete::ArgValueCandidates;
use serde::Serialize;
use tokio::time::Instant;
use viz_client::{Client, Connection, Endpoint, protocol::Method};

use crate::{complete, error::Result};

/// The exit statuses, for `viz --help`.
pub const EXIT_STATUS: &str = "\
Exit status:
  0   success; a waited run completed
  1   any other error
  2   invalid usage
  3   a waited run failed
  4   a waited run was cancelled
  5   a waited run was interrupted
  6   waiting stopped on an open question
  7   waiting timed out
  8   the thread, subagent, project, question, or environment does not exist
  9   the server or environment is unreachable, or a submission is unconfirmed
  10  a draft changed since the revision given
  11  the thread was deleted but its worktree was not removed";

/// What `viz` exits with. Scripts and agents branch on these; clap exits 2
/// for invalid usage. [`EXIT_STATUS`] documents them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Success,
    Failure,
    Failed,
    Cancelled,
    Interrupted,
    Question,
    TimedOut,
    NotFound,
    Unreachable,
    Conflict,
    Partial,
}

impl From<Exit> for ExitCode {
    fn from(exit: Exit) -> Self {
        Self::from(match exit {
            Exit::Success => 0,
            Exit::Failure => 1,
            Exit::Failed => 3,
            Exit::Cancelled => 4,
            Exit::Interrupted => 5,
            Exit::Question => 6,
            Exit::TimedOut => 7,
            Exit::NotFound => 8,
            Exit::Unreachable => 9,
            Exit::Conflict => 10,
            Exit::Partial => 11,
        })
    }
}

/// Options of every command that talks to a server.
#[derive(Debug, Clone, Default, Args)]
pub struct ClientOptions {
    /// Print JSON instead of text.
    #[arg(long, global = true)]
    json: bool,
    /// Run against this peer environment, through the configured server.
    /// `viz env list` still lists the configured server's environments.
    #[arg(
        long = "on",
        value_name = "ENVIRONMENT",
        global = true,
        add = ArgValueCandidates::new(complete::environments)
    )]
    environment: Option<String>,
}

impl ClientOptions {
    /// The environment to select, or `None` for the configured server's own.
    pub fn environment(&self) -> Option<&str> {
        self.environment.as_deref()
    }
}

/// A connected command's server and output format.
#[derive(Debug, Clone)]
pub struct Context {
    pub client: Client,
    /// The environment the connection serves.
    pub environment: String,
    /// Whether the server shares this machine, so its paths name local files.
    pub same_host: bool,
    pub json: bool,
    /// Where the connection was opened, to open it again.
    pub endpoint: Endpoint,
    /// The environment selected with `--on`.
    pub selection: Option<String>,
}

/// How long a command that waits keeps reconnecting to a server that went
/// away under it, as one does while it restarts.
const RECONNECT_GRACE: Duration = Duration::from_secs(30);
/// The pause between reconnection attempts.
const RECONNECT_PAUSE: Duration = Duration::from_millis(250);

impl Context {
    pub fn new(connection: Connection, options: &ClientOptions, endpoint: Endpoint) -> Self {
        Self {
            client: connection.client,
            environment: connection.hello.environment,
            same_host: connection.same_host,
            json: options.json,
            endpoint,
            selection: options.environment.clone(),
        }
    }

    /// Calls `params`, a read that is safe to repeat. When the connection is
    /// lost, as it is while the server restarts, reconnects and calls again
    /// for up to [`RECONNECT_GRACE`].
    pub async fn request_across_restart<M: Method>(
        &mut self,
        params: &M,
    ) -> Result<M::Response, viz_client::Error> {
        let mut gave_up_at = None;
        loop {
            let error = match self.client.request(params).await {
                Err(error @ (viz_client::Error::Closed(_) | viz_client::Error::Connect { .. })) => {
                    error
                }
                result => return result,
            };
            let deadline = *gave_up_at.get_or_insert_with(|| Instant::now() + RECONNECT_GRACE);
            if Instant::now() >= deadline {
                return Err(error);
            }
            tokio::time::sleep(RECONNECT_PAUSE).await;
            if let Ok(connection) = Client::connect(&self.endpoint, self.selection.as_deref()).await
            {
                self.client = connection.client;
            }
        }
    }

    /// Prints `value` as JSON with `--json`, else as `text` writes it.
    pub fn print<T: Serialize + ?Sized>(
        &self,
        value: &T,
        text: impl FnOnce(&mut dyn io::Write) -> io::Result<()>,
    ) -> Result<Exit> {
        let mut out = io::stdout().lock();
        if self.json {
            serde_json::to_writer_pretty(&mut out, value)?;
            writeln!(out)?;
        } else {
            text(&mut out)?;
        }
        Ok(Exit::Success)
    }
}

/// How a value reads in text output.
pub trait WriteText {
    fn write_text(&self, out: &mut dyn io::Write) -> io::Result<()>;
}

/// The JSON spelling of a value, for text output that matches `--json`.
pub trait WireName: Serialize {
    /// A unit enum variant's snake-case name, or the value's JSON.
    fn wire_name(&self) -> String {
        match serde_json::to_value(self) {
            Ok(serde_json::Value::String(name)) => name,
            Ok(other) => other.to_string(),
            Err(error) => error.to_string(),
        }
    }
}

impl<T: Serialize> WireName for T {}

/// A `name=value` argument: an answer's field or a harness option.
#[derive(Debug, Clone)]
pub struct Assignment {
    pub name: String,
    pub value: String,
}

impl Assignment {
    /// Parses `name=value`.
    pub fn parse(text: &str) -> Result<Self, String> {
        let Some((name, value)) = text.split_once('=') else {
            return Err("expected name=value".to_owned());
        };
        Ok(Self {
            name: name.to_owned(),
            value: value.to_owned(),
        })
    }
}
