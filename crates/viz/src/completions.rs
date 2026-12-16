//! Dynamic shell completions: `COMPLETE=<shell> viz -- ...` and
//! `viz completions <shell>`.

use std::{ffi::OsString, io, path::Path};

use clap::CommandFactory as _;
use clap_complete::{
    CompleteEnv, CompletionCandidate,
    env::{Bash, Elvish, EnvCompleter, Fish, Powershell, Shells, Zsh},
};

const COMPLETE_VAR: &str = "COMPLETE";
const BIN: &str = "viz";

/// Shell to print a dynamic completion registration script for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Shell {
    Bash,
    Zsh,
    Fish,
    Elvish,
    Powershell,
    #[value(alias = "nu")]
    Nushell,
}

impl Shell {
    pub fn write_registration(self, buf: &mut dyn io::Write) -> io::Result<()> {
        self.completer()
            .write_registration(COMPLETE_VAR, BIN, BIN, BIN, buf)
    }

    fn completer(self) -> &'static dyn EnvCompleter {
        match self {
            Self::Bash => &Bash,
            Self::Zsh => &Zsh,
            Self::Fish => &Fish,
            Self::Elvish => &Elvish,
            Self::Powershell => &Powershell,
            Self::Nushell => &Nushell,
        }
    }
}

/// Handle a `COMPLETE=<shell>` completion request before normal CLI parsing.
pub fn complete() {
    CompleteEnv::with_factory(crate::Cli::command)
        .shells(Shells(&[
            &Bash,
            &Zsh,
            &Fish,
            &Elvish,
            &Powershell,
            &Nushell,
        ]))
        .complete();
}

/// Nushell dynamic completion adapter.
#[derive(Debug, Clone, Copy)]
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
        name: &str,
        bin: &str,
        completer: &str,
        buf: &mut dyn io::Write,
    ) -> io::Result<()> {
        writeln!(
            buf,
            r#"module completions {{
    def "nu-complete {name}" [place: record] {{
        try {{
            {var}={shell} ^{completer} -- ...$place.command | from json
        }} catch {{
            null
        }}
    }}

    @complete "nu-complete {name}"
    export def --wrapped {bin} [...args] {{
        ^{bin} ...$args
    }}
}}

export use completions *"#,
            shell = self.name(),
        )
    }

    fn write_complete(
        &self,
        cmd: &mut clap::Command,
        args: Vec<OsString>,
        current_dir: Option<&Path>,
        buf: &mut dyn io::Write,
    ) -> io::Result<()> {
        let Some(index) = args.len().checked_sub(1) else {
            return writeln!(buf, "null");
        };
        let Ok(candidates) = clap_complete::engine::complete(cmd, args, index, current_dir) else {
            return writeln!(buf, "null");
        };
        let records: Vec<NushellCandidate> = candidates
            .iter()
            .map(NushellCandidate::from_candidate)
            .collect();
        serde_json::to_writer(&mut *buf, &records).map_err(io::Error::other)?;
        writeln!(buf)
    }
}

#[derive(Debug, serde::Serialize)]
struct NushellCandidate {
    value: String,
    description: String,
}

impl NushellCandidate {
    fn from_candidate(candidate: &CompletionCandidate) -> Self {
        let description = candidate
            .get_help()
            .map(|help| {
                help.to_string()
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .to_owned()
            })
            .unwrap_or_default();
        Self {
            value: candidate.get_value().to_string_lossy().into_owned(),
            description,
        }
    }
}
