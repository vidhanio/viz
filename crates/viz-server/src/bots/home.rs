use std::{
    io,
    path::{Path, PathBuf},
};

use tokio_util::sync::CancellationToken;
use viz_config::{ConfigRoot, StateRoot};
use viz_git::{Commit, Repository};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct BotHome {
    path: PathBuf,
}

impl BotHome {
    pub(super) fn new(state: &StateRoot, handle: &str) -> Self {
        Self {
            path: state.environment("bots").join(handle),
        }
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// Creates the home directory when absent.
    pub(super) async fn prepare(&self) -> io::Result<()> {
        tokio::fs::create_dir_all(&self.path).await
    }

    /// Builds the fresh-session seed from instructions, `USER.md` beside the
    /// config, and this home's `SOUL.md` and `MEMORY.md`; missing parts are
    /// omitted.
    pub(super) async fn seed(
        &self,
        handle: &str,
        root: &ConfigRoot,
        instructions: Option<&str>,
    ) -> io::Result<String> {
        let user = root.profile()?;
        let soul = read_optional(&self.path.join("SOUL.md")).await?;
        let memory = read_optional(&self.path.join("MEMORY.md")).await?;
        let mut sections = vec![format!(
            "You are the bot @{handle}. Your home directory is {}. Edit SOUL.md and \
             MEMORY.md to evolve; reply NO_REPLY when no outbound message is needed.",
            self.path.display()
        )];
        for (heading, text) in [
            ("Instructions", instructions.map(str::to_owned)),
            ("USER.md", user),
            ("SOUL.md", soul),
            ("MEMORY.md", memory),
        ] {
            if let Some(text) = text.filter(|text| !text.trim().is_empty()) {
                sections.push(format!("## {heading}\n\n{}", text.trim()));
            }
        }
        Ok(sections.join("\n\n"))
    }

    /// Commits every home change when `.git` exists.
    pub(super) async fn commit(
        &self,
        message: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<Commit>, viz_git::Error> {
        if cancel.is_cancelled() {
            return Err(viz_git::Error::Cancelled);
        }
        if !tokio::fs::try_exists(self.path.join(".git")).await? {
            return Ok(None);
        }
        Repository::open(&self.path)
            .await?
            .commit_all_cancellable(message, cancel)
            .await
    }
}

async fn read_optional(path: &Path) -> io::Result<Option<String>> {
    match tokio::fs::read_to_string(path).await {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}
