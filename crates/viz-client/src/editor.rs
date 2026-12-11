//! The user's editor: `$VISUAL`, else `$EDITOR`, else `vi`, as a command
//! line that may carry its own arguments.

use std::path::Path;

/// An editor command line, split into its program and arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Editor {
    program: String,
    args: Vec<String>,
}

/// The configured editor is not a command line.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("can't parse the editor command {0:?}")]
pub struct InvalidEditor(String);

impl Editor {
    /// The editor the environment names.
    ///
    /// # Errors
    /// [`InvalidEditor`] when it is not a shell-quoted command line.
    pub fn from_env() -> Result<Self, InvalidEditor> {
        let line = ["VISUAL", "EDITOR"]
            .into_iter()
            .filter_map(std::env::var_os)
            .map(|value| value.to_string_lossy().into_owned())
            .find(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "vi".to_owned());
        let mut words = shlex::split(&line)
            .filter(|words| !words.is_empty())
            .ok_or_else(|| InvalidEditor(line.clone()))?;
        let program = words.remove(0);
        Ok(Self {
            program,
            args: words,
        })
    }

    /// The program it runs.
    #[must_use]
    pub fn program(&self) -> &str {
        &self.program
    }

    /// The command that opens `file` in it.
    #[must_use]
    pub fn open(&self, file: &Path) -> tokio::process::Command {
        let mut command = tokio::process::Command::new(&self.program);
        command.args(&self.args).arg(file);
        command
    }
}
