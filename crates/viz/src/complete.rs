//! Shell completions. Every shell calls back into `viz` (`COMPLETE=<shell>
//! viz -- <words>`), so ids of threads, subagents, harnesses, environments,
//! and projects come live from the server.
//!
//! Print a shell's registration with `COMPLETE=<shell> viz`: bash, zsh, fish,
//! elvish, and powershell come from clap; nushell is [`Nushell`] below.

use std::{ffi::OsString, io, path::Path, time::Duration};

use clap::{Command, CommandFactory as _};
use clap_complete::{
    ArgValueCandidates, CompletionCandidate,
    env::{Bash, CompleteEnv, Elvish, EnvCompleter, Fish, Powershell, Shells, Zsh},
};
use serde::{Deserialize, Serialize};
use viz_client::{
    Client,
    protocol::{ListChildren, ListEnvironments, ListHarnesses, ListProjects, ListThreads},
};

use crate::{Cli, Setup};

/// How long a completion waits for the server before offering nothing.
const SERVER_TIMEOUT: Duration = Duration::from_millis(800);

const SHELLS: Shells<'static> = Shells(&[&Bash, &Elvish, &Fish, &Nushell, &Powershell, &Zsh]);

/// Answers a completion request and exits, when the shell made one.
pub fn handle() {
    CompleteEnv::with_factory(|| with_candidates(Cli::command(), Scope::Threads))
        .shells(SHELLS)
        // By name, so the shell finds the same wrapper it runs.
        .bin("viz")
        .completer("viz")
        .complete();
}

/// Which threads a bare `thread` argument names in part of the tree.
#[derive(Debug, Clone, Copy)]
enum Scope {
    Threads,
    /// Under `viz agent`, where threads are subagents.
    Subagents,
}

/// Attaches live candidates to every argument by what it names. One table
/// covers the whole tree, so commands derived from protocol params complete
/// like hand-written ones.
fn with_candidates(command: Command, scope: Scope) -> Command {
    let scope = if command.get_name() == "agent" {
        Scope::Subagents
    } else {
        scope
    };
    // `mut_args` keeps the arguments in order, which fixes positional indices.
    command
        .mut_args(|arg| match source(arg.get_id().as_str(), scope) {
            Some(source) => arg.add(ArgValueCandidates::new(source)),
            None => arg,
        })
        .mut_subcommands(|subcommand| with_candidates(subcommand, scope))
}

/// Reads one kind of live value from the server.
type Source = fn() -> Vec<CompletionCandidate>;

/// The live values of an argument with this ID.
fn source(id: &str, scope: Scope) -> Option<Source> {
    match (id, scope) {
        ("thread", Scope::Subagents) | ("to", _) => Some(subagents),
        ("thread" | "parent", _) => Some(threads),
        ("project", _) => Some(projects),
        ("harness", _) => Some(harnesses),
        ("model", _) => Some(models),
        ("environment" | "env", _) => Some(environments),
        _ => None,
    }
}

/// Threads, newest first, described by their titles.
fn threads() -> Vec<CompletionCandidate> {
    query(async |client| {
        let threads = client.request(&ListThreads::default()).await?.threads;
        Ok(threads
            .into_iter()
            .map(|thread| candidate(thread.id.to_string(), &thread.title))
            .collect())
    })
}

/// Every subagent this environment's threads started.
fn subagents() -> Vec<CompletionCandidate> {
    query(async |client| {
        let tasks = client.request(&ListChildren::default()).await?.children;
        Ok(tasks
            .into_iter()
            .map(|task| candidate(task.id.to_string(), &task.title))
            .collect())
    })
}

fn harnesses() -> Vec<CompletionCandidate> {
    query(async |client| {
        let harnesses = client.request(&ListHarnesses {}).await?.harnesses;
        Ok(harnesses
            .into_iter()
            .map(|harness| candidate(harness.id, &harness.name))
            .collect())
    })
}

/// Model choices offered by any harness.
fn models() -> Vec<CompletionCandidate> {
    query(async |client| {
        let harnesses = client.request(&ListHarnesses {}).await?.harnesses;
        let mut models: Vec<_> = harnesses
            .iter()
            .flat_map(|harness| {
                harness
                    .options
                    .iter()
                    .filter(|option| {
                        option.id == "model" || option.category.as_deref() == Some("model")
                    })
                    .flat_map(move |option| {
                        option.choices.iter().map(move |choice| {
                            candidate(
                                choice.value.clone(),
                                &format!("{} ({})", choice.name, harness.name),
                            )
                        })
                    })
            })
            .collect();
        models.dedup_by(|later, earlier| later.get_value() == earlier.get_value());
        Ok(models)
    })
}

fn environments() -> Vec<CompletionCandidate> {
    query(async |client| {
        let environments = client.request(&ListEnvironments {}).await?.environments;
        Ok(environments
            .into_iter()
            .map(|environment| CompletionCandidate::new(environment.id))
            .collect())
    })
}

fn projects() -> Vec<CompletionCandidate> {
    query(async |client| {
        let projects = client.request(&ListProjects {}).await?.projects;
        Ok(projects
            .into_iter()
            .map(|project| candidate(project.name, &project.path))
            .collect())
    })
}

fn candidate(value: impl Into<OsString>, help: &str) -> CompletionCandidate {
    CompletionCandidate::new(value).help((!help.is_empty()).then(|| help.to_owned().into()))
}

/// Runs `request` against the configured server, offering nothing when it is
/// unreachable or slow: a completion must never hang the shell.
fn query(
    request: impl AsyncFnOnce(&Client) -> Result<Vec<CompletionCandidate>, viz_client::Error>,
) -> Vec<CompletionCandidate> {
    let Ok(endpoint) = Setup::default().endpoint() else {
        return Vec::new();
    };
    let Ok(runtime) = Setup::runtime() else {
        return Vec::new();
    };
    runtime
        .block_on(async {
            tokio::time::timeout(SERVER_TIMEOUT, async {
                let connection = Client::connect(&endpoint, None).await?;
                request(&connection.client).await
            })
            .await
        })
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default()
}

/// Nushell, which has one global external completer: the registration wraps
/// whichever completer is already set and answers only for `viz`.
pub struct Nushell;

impl EnvCompleter for Nushell {
    fn name(&self) -> &'static str {
        "nushell"
    }

    fn is(&self, name: &str) -> bool {
        matches!(name, "nushell" | "nu")
    }

    fn write_registration(
        &self,
        var: &str,
        _name: &str,
        bin: &str,
        completer: &str,
        buf: &mut dyn io::Write,
    ) -> io::Result<()> {
        let bin = nu_string(bin);
        let completer = nu_string(completer);
        write!(
            buf,
            r#"# Completions for viz. Chains onto any external completer set before it.
$env.config.completions.external.enable = true
$env.config.completions.external.completer = do {{
    let previous = $env.config.completions.external.completer?
    {{|spans|
        if ($spans | is-not-empty) and (($spans | first | path basename) == {bin}) {{
            with-env {{ {var}: "nushell" }} {{ ^{completer} -- ...$spans }} | from json
        }} else if $previous != null {{
            do $previous $spans
        }}
    }}
}}
"#
        )
    }

    fn write_complete(
        &self,
        cmd: &mut Command,
        args: Vec<OsString>,
        current_dir: Option<&Path>,
        buf: &mut dyn io::Write,
    ) -> io::Result<()> {
        let index = args.len() - 1;
        let completions = clap_complete::engine::complete(cmd, args, index, current_dir)?;
        let records: Vec<_> = completions
            .iter()
            .filter(|candidate| !candidate.is_hide_set())
            .map(|candidate| Record {
                value: candidate.get_value().to_string_lossy().into_owned(),
                description: candidate
                    .get_help()
                    .and_then(|help| help.to_string().lines().next().map(str::to_owned)),
            })
            .collect();
        serde_json::to_writer(&mut *buf, &records)?;
        writeln!(buf)
    }
}

/// One completion, in the record shape nushell's external completers return.
#[derive(Debug, Serialize, Deserialize)]
struct Record {
    value: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
}

/// A nushell string literal.
fn nu_string(text: &str) -> String {
    serde_json::to_string(text).expect("strings serialize")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every command's arguments are consistent: unique IDs, and conflicts
    /// and requirements that name arguments that exist. Clap only checks
    /// this when a command is built, so a mistake would otherwise surface as
    /// a panic in that command alone.
    #[test]
    fn the_command_tree_is_consistent() {
        with_candidates(Cli::command(), Scope::Threads).debug_assert();
    }

    /// Nushell gets JSON records for subcommands and flags, from the same
    /// command tree the other shells use.
    #[test]
    fn nushell_completes_subcommands_as_records() {
        let mut out = Vec::new();
        Nushell
            .write_complete(
                &mut Cli::command(),
                ["viz", "agent", "sp"].map(OsString::from).to_vec(),
                None,
                &mut out,
            )
            .unwrap();
        let records: Vec<Record> = serde_json::from_slice(&out).unwrap();
        assert_eq!(records[0].value, "spawn");
        assert!(
            records[0]
                .description
                .as_deref()
                .is_some_and(|text| !text.is_empty())
        );
    }
}
