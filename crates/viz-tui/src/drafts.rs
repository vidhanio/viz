//! Per-thread composer drafts autosaved under `$STATE/client/drafts/`.
//! Same-thread saves are last-writer-wins, including a save that races a
//! submitted prompt's compare/delete clear.

use std::{
    fs,
    io::{self, Write as _},
    path::{Path, PathBuf},
    sync::Arc,
};

use tempfile::NamedTempFile;
use tokio::task::spawn_blocking;
use viz_client::protocol::ThreadId;
use viz_config::StateRoot;

const DRAFTS_DIR: &str = "drafts";

/// Failure reading, saving, or deleting a draft file.
#[derive(Debug, thiserror::Error)]
pub enum DraftsError {
    #[error("reading draft {path}")]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("saving draft {path}")]
    Save {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("removing draft {path}")]
    Remove {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("draft task failed")]
    Task(#[source] tokio::task::JoinError),
}

impl DraftsError {
    fn read(path: &Path, source: io::Error) -> Self {
        Self::Read {
            path: path.to_owned(),
            source,
        }
    }

    fn save(path: &Path, source: io::Error) -> Self {
        Self::Save {
            path: path.to_owned(),
            source,
        }
    }

    fn remove(path: &Path, source: io::Error) -> Self {
        Self::Remove {
            path: path.to_owned(),
            source,
        }
    }
}

/// Handle for one drafts directory; one file per thread, never cloned.
#[derive(Debug)]
pub struct Drafts {
    directory: PathBuf,
}

impl Drafts {
    /// Directory of per-thread draft files for `state`.
    #[must_use]
    pub fn path_for(state: &StateRoot) -> PathBuf {
        state.client().join(DRAFTS_DIR)
    }

    /// Opens the shared drafts directory for `state`.
    #[must_use]
    pub fn load(state: &StateRoot) -> Self {
        Self::open(Self::path_for(state))
    }

    /// Opens drafts stored under `directory`.
    #[must_use]
    pub fn open(directory: impl Into<PathBuf>) -> Self {
        Self {
            directory: directory.into(),
        }
    }

    /// Directory holding the per-thread draft files.
    #[must_use]
    #[expect(
        dead_code,
        reason = "legacy TUI draft store retained verbatim until the Wave 5 rewrite"
    )]
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// File path for `thread`.
    #[must_use]
    pub fn path(&self, thread: &ThreadId) -> PathBuf {
        self.directory.join(format!("{thread}.md"))
    }

    /// Draft text for `thread`, if its file exists.
    /// # Errors
    /// Returns [`DraftsError`] if the file cannot be read.
    pub async fn get(&self, thread: &ThreadId) -> Result<Option<String>, DraftsError> {
        let path = self.path(thread);
        run(move || match fs::read_to_string(&path) {
            Ok(text) => Ok(Some(text)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(source) => Err(DraftsError::read(&path, source)),
        })
        .await
    }

    /// Saves `thread`'s draft atomically; empty text removes it.
    /// # Errors
    /// Returns [`DraftsError`] if the file cannot be written or removed.
    pub async fn set(&self, thread: &ThreadId, text: impl Into<String>) -> Result<(), DraftsError> {
        let text = text.into();
        if text.is_empty() {
            return self.remove(thread).await;
        }
        let directory = self.directory.clone();
        let path = self.path(thread);
        run(move || {
            fs::create_dir_all(&directory).map_err(|source| DraftsError::save(&path, source))?;
            let mut file = NamedTempFile::new_in(&directory)
                .map_err(|source| DraftsError::save(&path, source))?;
            file.as_file_mut()
                .write_all(text.as_bytes())
                .map_err(|source| DraftsError::save(&path, source))?;
            file.persist(&path)
                .map_err(|error| DraftsError::save(&path, error.error))?;
            Ok(())
        })
        .await
    }

    /// Deletes `thread`'s draft file, if present.
    /// # Errors
    /// Returns [`DraftsError`] if the file exists and cannot be removed.
    pub async fn remove(&self, thread: &ThreadId) -> Result<(), DraftsError> {
        let path = self.path(thread);
        run(move || remove_file(&path)).await
    }

    /// Deletes `thread`'s draft only if it still equals `expected`
    /// (last-writer-wins on races).
    pub(crate) async fn clear_if_matches(
        &self,
        thread: &ThreadId,
        expected: &str,
    ) -> Result<(), DraftsError> {
        let path = self.path(thread);
        let expected = expected.to_owned();
        run(move || match fs::read_to_string(&path) {
            Ok(text) if text == expected => remove_file(&path),
            Ok(_) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(source) => Err(DraftsError::read(&path, source)),
        })
        .await
    }
}

async fn run<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, DraftsError> + Send + 'static,
) -> Result<T, DraftsError> {
    spawn_blocking(work).await.map_err(DraftsError::Task)?
}

fn remove_file(path: &Path) -> Result<(), DraftsError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(DraftsError::remove(path, source)),
    }
}

fn starts_with_prompt(draft: &str, prompt: &str) -> bool {
    draft == prompt
        || draft
            .strip_prefix(prompt)
            .is_some_and(|rest| rest.starts_with('\n'))
}

#[derive(Debug)]
struct ActiveDraft {
    thread_id: ThreadId,
    saved: String,
}

/// Result of switching the active draft slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchedDraft {
    /// Composer text to display for the target thread.
    pub text: String,
    /// A CLI initial prompt was combined with an existing draft.
    pub prompt_merged: bool,
    /// Unbound composer edits were carried into the target draft.
    pub unbound_merged: bool,
}

/// Active draft identity for one selected thread: flushes the outgoing draft
/// before switching, persists the initial prompt, and remembers what is on
/// disk so accepted sends only clear the matching draft.
#[derive(Debug)]
pub struct DraftSlot {
    drafts: Arc<Drafts>,
    active: Option<ActiveDraft>,
}

impl DraftSlot {
    /// Creates an empty slot over `drafts`.
    #[must_use]
    pub const fn new(drafts: Arc<Drafts>) -> Self {
        Self {
            drafts,
            active: None,
        }
    }

    /// Shared backing draft store for background send clearing.
    #[must_use]
    pub fn shared(&self) -> Arc<Drafts> {
        Arc::clone(&self.drafts)
    }

    /// Thread whose draft is currently active.
    #[must_use]
    pub fn active(&self) -> Option<&ThreadId> {
        self.active.as_ref().map(|draft| &draft.thread_id)
    }

    /// Writes `text` for the active thread when it differs from disk.
    ///
    /// # Errors
    /// Returns the write error while keeping the previous active draft.
    pub async fn flush(&mut self, text: &str) -> Result<(), DraftsError> {
        let Some(active) = self.active.as_ref() else {
            return Ok(());
        };
        if active.saved == text {
            return Ok(());
        }
        let thread_id = active.thread_id.clone();
        self.drafts.set(&thread_id, text).await?;
        if let Some(active) = self.active.as_mut()
            && active.thread_id == thread_id
        {
            text.clone_into(&mut active.saved);
        }
        Ok(())
    }

    /// Clears a previously captured submission at `thread_id` only when the
    /// draft file still equals `text`.
    ///
    /// # Errors
    /// Returns the draft read/remove error when the file cannot be checked.
    pub async fn clear_captured(
        &mut self,
        thread_id: &ThreadId,
        text: &str,
    ) -> Result<(), DraftsError> {
        self.drafts.clear_if_matches(thread_id, text).await?;
        if let Some(active) = self.active.as_mut()
            && &active.thread_id == thread_id
            && active.saved == text
        {
            active.saved.clear();
        }
        Ok(())
    }

    /// Flushes the outgoing draft, loads `target`'s draft, preserves unbound
    /// edits and any CLI initial prompt, and makes `target` active. Any failure
    /// leaves the previous active draft untouched.
    ///
    /// Merge is deterministic and never compares substrings:
    /// 1. An existing draft is preserved verbatim unless the CLI prompt is not
    ///    already its leading block; then the prompt is prepended.
    /// 2. Unbound live composer text is compared as a whole source against both
    ///    the saved draft and the CLI prompt before concatenation; an identical
    ///    source is already represented and is not duplicated, while distinct
    ///    overlapping edits are prepended.
    ///
    /// # Errors
    /// Returns the draft save or read error.
    pub async fn switch(
        &mut self,
        target: ThreadId,
        current_text: &str,
        initial_prompt: Option<&str>,
    ) -> Result<SwitchedDraft, DraftsError> {
        let unbound = self.active.is_none();
        self.flush(current_text).await?;
        let existing = self.drafts.get(&target).await?.unwrap_or_default();
        let mut text = existing.clone();
        let mut prompt_merged = false;
        if let Some(prompt) = initial_prompt {
            if text.is_empty() {
                text = prompt.to_owned();
            } else if !starts_with_prompt(&text, prompt) {
                text = format!("{prompt}\n{text}");
                prompt_merged = true;
            }
        }
        let mut unbound_merged = false;
        if unbound && !current_text.is_empty() {
            let represented = current_text == existing
                || initial_prompt.is_some_and(|prompt| prompt == current_text);
            if !represented {
                if text.is_empty() {
                    text = current_text.to_owned();
                } else if text != current_text {
                    text = format!("{current_text}\n{text}");
                    unbound_merged = true;
                }
            }
        }
        if (unbound || initial_prompt.is_some()) && text != existing {
            self.drafts.set(&target, &text).await?;
        }
        self.active = Some(ActiveDraft {
            thread_id: target,
            saved: text.clone(),
        });
        Ok(SwitchedDraft {
            text,
            prompt_merged,
            unbound_merged,
        })
    }

    /// Persists captured submission `text` before sending and records it as
    /// saved.
    ///
    /// # Errors
    /// Returns the write error; the caller must not send when saving fails.
    pub async fn persist_capture(
        &mut self,
        thread_id: &ThreadId,
        text: &str,
    ) -> Result<(), DraftsError> {
        self.drafts.set(thread_id, text).await?;
        if let Some(active) = self.active.as_mut()
            && &active.thread_id == thread_id
        {
            text.clone_into(&mut active.saved);
        }
        Ok(())
    }

    /// Records acceptance for `thread_id`: when the draft file still matched
    /// captured `text`, `clear_failed` means it could not be removed and the
    /// next flush retries.
    pub fn accepted(&mut self, thread_id: &ThreadId, text: &str, clear_failed: bool) {
        if let Some(active) = self.active.as_mut()
            && &active.thread_id == thread_id
        {
            active.saved = if clear_failed {
                text.to_owned()
            } else {
                String::new()
            };
        }
    }

    /// Drops the active draft identity without touching draft files.
    pub fn clear(&mut self) {
        self.active = None;
    }
}
