//! Per-thread composer drafts keyed by [`ThreadKey`].
//!
//! Drafts are clean per-tab values (no multi-draft concatenation), carry a
//! monotonic revision bumped on every real edit, and persist atomically as one
//! JSON file per `(EnvId, ThreadId)` or `(EnvId, New)` draft under the client
//! state directory. Attachment payloads live in content-addressed blobs so
//! editing text never rewrites or re-encodes attachment bytes, and concurrent
//! processes editing different drafts never overwrite each other.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
};

use viz_client::{PromptSubmission, ThreadKey};
use viz_config::{EnvId, StateRoot};
use viz_protocol::{AttachmentInput, ThreadId, TurnId};

mod storage;

use storage::{
    StoredDraft, attachment_digest, new_path, prune_attachments, remove_draft, resolve_attachments,
    thread_path, write_attachments, write_draft,
};

const DRAFTS_DIR: &str = "drafts";

/// Failure reading, encoding, or atomically saving draft state.
#[derive(Debug, thiserror::Error)]
pub enum DraftsError {
    #[error("reading drafts from {path}")]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("parsing drafts from {path}")]
    Parse {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("encoding drafts")]
    Encode(#[source] serde_json::Error),
    #[error("saving drafts to {path}")]
    Save {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

/// One thread's draft, isolated from every other thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Draft {
    text: String,
    attachments: Vec<AttachmentInput>,
    digests: Vec<String>,
    revision: u64,
}

impl Draft {
    /// Current draft text.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Pending attachments in insertion order.
    #[must_use]
    pub fn attachments(&self) -> &[AttachmentInput] {
        &self.attachments
    }

    /// Monotonic edit revision.
    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    /// Whether this draft has no text and no attachments.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.text.is_empty() && self.attachments.is_empty()
    }
}

/// A captured prompt ready to send, carrying the draft revision it came from
/// and a retry-stable [`TurnId`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftSubmission {
    /// Idempotency key reused when an unchanged draft is retried.
    pub turn_id: TurnId,
    /// Draft revision captured at submission time.
    pub revision: u64,
    /// Captured prompt text.
    pub text: String,
    /// Captured pending attachments.
    pub attachments: Vec<AttachmentInput>,
}

impl DraftSubmission {
    /// Converts this draft capture into a client [`PromptSubmission`].
    #[must_use]
    pub fn into_prompt_submission(self, thread_id: ThreadId) -> PromptSubmission {
        PromptSubmission {
            thread_id,
            turn_id: self.turn_id,
            text: self.text,
            attachments: self.attachments,
        }
    }
}

#[derive(Debug, Clone)]
struct PendingSubmission {
    revision: u64,
    turn_id: TurnId,
}

/// Serialized per-thread and per-environment new-thread drafts.
#[expect(
    clippy::struct_field_names,
    reason = "the maps hold thread drafts, new-thread drafts, and revision/submission state"
)]
#[derive(Debug, Clone, Default)]
pub struct Drafts {
    drafts: BTreeMap<ThreadKey, Draft>,
    revisions: BTreeMap<ThreadKey, u64>,
    submissions: BTreeMap<ThreadKey, PendingSubmission>,
    new_drafts: BTreeMap<EnvId, Draft>,
    new_revisions: BTreeMap<EnvId, u64>,
    new_submissions: BTreeMap<EnvId, PendingSubmission>,
    dirty_threads: BTreeSet<ThreadKey>,
    removed_threads: BTreeSet<ThreadKey>,
    dirty_new: BTreeSet<EnvId>,
    removed_new: BTreeSet<EnvId>,
}

impl Drafts {
    /// Empty drafts store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Directory holding per-draft JSON files and attachment blobs.
    #[must_use]
    pub fn path_for(state: &StateRoot) -> PathBuf {
        state.client().join(DRAFTS_DIR)
    }

    /// Loads drafts for `state`, returning an empty set when no directory
    /// exists.
    ///
    /// # Errors
    /// Returns read or JSON parse errors.
    pub fn load(state: &StateRoot) -> Result<Self, DraftsError> {
        Self::load_from(Self::path_for(state))
    }

    /// Loads drafts from the drafts directory `path`, returning an empty set
    /// when it does not exist.
    ///
    /// # Errors
    /// Returns read or JSON parse errors.
    #[expect(
        clippy::too_many_lines,
        reason = "one directory pass loads every stored draft and its attachment blobs"
    )]
    pub fn load_from(path: impl AsRef<Path>) -> Result<Self, DraftsError> {
        let root = path.as_ref();
        let entries = match fs::read_dir(root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(source) => {
                return Err(DraftsError::Read {
                    path: root.to_owned(),
                    source,
                });
            }
        };
        let mut files = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|source| DraftsError::Read {
                path: root.to_owned(),
                source,
            })?;
            let path = entry.path();
            if path.is_file() && path.extension().and_then(|ext| ext.to_str()) == Some("json") {
                files.push(path);
            }
        }
        files.sort();
        let mut drafts = Self::default();
        for file in files {
            let bytes = match fs::read(&file) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(source) => {
                    return Err(DraftsError::Read { path: file, source });
                }
            };
            let stored: StoredDraft =
                serde_json::from_slice(&bytes).map_err(|source| DraftsError::Parse {
                    path: file.clone(),
                    source,
                })?;
            match stored {
                StoredDraft::Thread {
                    key,
                    text,
                    attachments,
                    revision,
                } => {
                    let (attachments, digests) = resolve_attachments(&file, attachments);
                    let draft = Draft {
                        text,
                        attachments,
                        digests,
                        revision,
                    };
                    if !draft.is_empty() {
                        drafts.revisions.insert(key.clone(), revision);
                        drafts.drafts.insert(key, draft);
                    }
                }
                StoredDraft::New {
                    env,
                    text,
                    attachments,
                    revision,
                } => {
                    let (attachments, digests) = resolve_attachments(&file, attachments);
                    let draft = Draft {
                        text,
                        attachments,
                        digests,
                        revision,
                    };
                    if !draft.is_empty() {
                        drafts.new_revisions.insert(env.clone(), revision);
                        drafts.new_drafts.insert(env, draft);
                    }
                }
            }
        }
        Ok(drafts)
    }

    /// Atomically saves changed drafts for `state`, clearing persisted change
    /// records as each write or removal succeeds.
    ///
    /// # Errors
    /// Returns encoding or write errors.
    pub fn save(&mut self, state: &StateRoot) -> Result<(), DraftsError> {
        self.save_to(Self::path_for(state))
    }

    /// Atomically saves changed drafts to the drafts directory `path`, clearing
    /// persisted change records as each write or removal succeeds.
    ///
    /// # Errors
    /// Returns encoding or write errors.
    pub fn save_to(&mut self, path: impl AsRef<Path>) -> Result<(), DraftsError> {
        let root = path.as_ref();
        fs::create_dir_all(root).map_err(|source| DraftsError::Save {
            path: root.to_owned(),
            source,
        })?;
        for key in self.dirty_threads.clone() {
            let file = thread_path(root, &key);
            let stored = {
                let Some(draft) = self.drafts.get(&key) else {
                    self.dirty_threads.remove(&key);
                    continue;
                };
                StoredDraft::Thread {
                    key: key.clone(),
                    text: draft.text.clone(),
                    attachments: write_attachments(&file, draft)?,
                    revision: draft.revision,
                }
            };
            write_draft(&file, &stored)?;
            prune_attachments(&file, stored.attachments())?;
            self.dirty_threads.remove(&key);
        }
        for key in self.removed_threads.clone() {
            remove_draft(&thread_path(root, &key))?;
            self.removed_threads.remove(&key);
        }
        for env in self.dirty_new.clone() {
            let file = new_path(root, &env);
            let stored = {
                let Some(draft) = self.new_drafts.get(&env) else {
                    self.dirty_new.remove(&env);
                    continue;
                };
                StoredDraft::New {
                    env: env.clone(),
                    text: draft.text.clone(),
                    attachments: write_attachments(&file, draft)?,
                    revision: draft.revision,
                }
            };
            write_draft(&file, &stored)?;
            prune_attachments(&file, stored.attachments())?;
            self.dirty_new.remove(&env);
        }
        for env in self.removed_new.clone() {
            remove_draft(&new_path(root, &env))?;
            self.removed_new.remove(&env);
        }
        Ok(())
    }

    /// Draft for `key`, if it has text or attachments.
    #[must_use]
    pub fn draft(&self, key: &ThreadKey) -> Option<&Draft> {
        self.drafts.get(key)
    }

    /// Draft text for `key`, or `""`.
    #[must_use]
    pub fn text(&self, key: &ThreadKey) -> &str {
        self.drafts.get(key).map_or("", Draft::text)
    }

    /// Pending attachments for `key`.
    #[must_use]
    pub fn attachments(&self, key: &ThreadKey) -> &[AttachmentInput] {
        self.drafts
            .get(key)
            .map_or(&[], |draft| draft.attachments.as_slice())
    }

    /// Current revision of `key`'s draft, if present.
    #[must_use]
    pub fn revision(&self, key: &ThreadKey) -> Option<u64> {
        self.drafts.get(key).map(Draft::revision)
    }

    /// Whether `key` has a non-empty draft.
    #[must_use]
    pub fn is_dirty(&self, key: &ThreadKey) -> bool {
        self.drafts.contains_key(key)
    }

    /// Iterates over all stored drafts in key order.
    pub fn iter(&self) -> impl Iterator<Item = (&ThreadKey, &Draft)> {
        self.drafts.iter()
    }

    /// Number of stored thread drafts.
    #[must_use]
    pub fn len(&self) -> usize {
        self.drafts.len()
    }

    /// Whether no thread draft is stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.drafts.is_empty()
    }

    fn next_revision(&mut self, key: &ThreadKey) -> u64 {
        let slot = self.revisions.entry(key.clone()).or_insert(0);
        *slot = slot.saturating_add(1);
        *slot
    }

    fn mark_thread(&mut self, key: &ThreadKey) {
        if self.drafts.contains_key(key) {
            self.removed_threads.remove(key);
            self.dirty_threads.insert(key.clone());
        } else {
            self.dirty_threads.remove(key);
            self.removed_threads.insert(key.clone());
        }
    }

    /// Replaces `key`'s draft text, bumping its revision and returning it.
    ///
    /// Attachments are preserved; an empty text with no attachments removes the
    /// stored draft while keeping the revision monotonic. Setting the existing
    /// text is a no-op that returns the unchanged revision.
    pub fn set_text(&mut self, key: &ThreadKey, text: impl Into<String>) -> u64 {
        let text = text.into();
        let Some(draft) = self.drafts.get(key) else {
            if text.is_empty() {
                return self.revisions.get(key).copied().unwrap_or(0);
            }
            let revision = self.next_revision(key);
            self.drafts.insert(
                key.clone(),
                Draft {
                    text,
                    attachments: Vec::new(),
                    digests: Vec::new(),
                    revision,
                },
            );
            self.mark_thread(key);
            return revision;
        };
        if draft.text == text {
            return draft.revision;
        }
        let attachments_empty = draft.attachments.is_empty();
        let revision = self.next_revision(key);
        if text.is_empty() && attachments_empty {
            self.drafts.remove(key);
        } else if let Some(draft) = self.drafts.get_mut(key) {
            draft.text = text;
            draft.revision = revision;
        }
        self.mark_thread(key);
        revision
    }

    /// Appends an attachment to `key`'s draft, bumping its revision and
    /// returning it.
    pub fn add_attachment(&mut self, key: &ThreadKey, attachment: AttachmentInput) -> u64 {
        let revision = self.next_revision(key);
        let digest = attachment_digest(&attachment.data_base64);
        let draft = self.drafts.entry(key.clone()).or_insert_with(|| Draft {
            text: String::new(),
            attachments: Vec::new(),
            digests: Vec::new(),
            revision,
        });
        draft.attachments.push(attachment);
        draft.digests.push(digest);
        draft.revision = revision;
        self.mark_thread(key);
        revision
    }

    /// Removes attachment `index` from `key`'s draft, returning the new
    /// revision when an attachment was removed.
    pub fn remove_attachment(&mut self, key: &ThreadKey, index: usize) -> Option<u64> {
        if index
            >= self
                .drafts
                .get(key)
                .map_or(0, |draft| draft.attachments.len())
        {
            return None;
        }
        let revision = self.next_revision(key);
        if let Some(draft) = self.drafts.get_mut(key) {
            let _removed = draft.attachments.remove(index);
            let _digest = draft.digests.remove(index);
            draft.revision = revision;
            if draft.is_empty() {
                self.drafts.remove(key);
            }
        }
        self.mark_thread(key);
        Some(revision)
    }

    /// Discards `key`'s draft (text and attachments), bumps its revision, and
    /// invalidates any pending submission; returns whether a draft existed.
    pub fn clear(&mut self, key: &ThreadKey) -> bool {
        let existed = self.drafts.remove(key).is_some();
        let pending = self.submissions.remove(key).is_some();
        if existed || pending {
            let _revision = self.next_revision(key);
        }
        if existed {
            self.mark_thread(key);
        }
        existed
    }

    /// Captures `key`'s draft for sending, allocating or reusing a retry-stable
    /// [`TurnId`] for the unchanged revision.
    #[must_use]
    pub fn begin_submission(&mut self, key: &ThreadKey) -> Option<DraftSubmission> {
        let (revision, text, attachments) = {
            let draft = self.drafts.get(key)?;
            if draft.text.trim().is_empty() && draft.attachments.is_empty() {
                return None;
            }
            (
                draft.revision,
                draft.text.clone(),
                draft.attachments.clone(),
            )
        };
        let turn_id = match self.submissions.get(key) {
            Some(pending) if pending.revision == revision => pending.turn_id.clone(),
            _ => {
                let turn_id = TurnId::new();
                self.submissions.insert(
                    key.clone(),
                    PendingSubmission {
                        revision,
                        turn_id: turn_id.clone(),
                    },
                );
                turn_id
            }
        };
        Some(DraftSubmission {
            turn_id,
            revision,
            text,
            attachments,
        })
    }

    /// Clears `key`'s draft after a successful send of `revision`, unless the
    /// draft was edited in the meantime. Returns whether it was cleared.
    pub fn ack_submission(&mut self, key: &ThreadKey, revision: u64) -> bool {
        let pending_matches = self
            .submissions
            .get(key)
            .is_some_and(|pending| pending.revision == revision);
        if pending_matches {
            self.submissions.remove(key);
        }
        let matches = self
            .drafts
            .get(key)
            .is_some_and(|draft| draft.revision == revision);
        if matches {
            self.drafts.remove(key);
            self.mark_thread(key);
        }
        matches
    }

    fn next_new_revision(&mut self, env: &EnvId) -> u64 {
        let slot = self.new_revisions.entry(env.clone()).or_insert(0);
        *slot = slot.saturating_add(1);
        *slot
    }

    fn mark_new(&mut self, env: &EnvId) {
        if self.new_drafts.contains_key(env) {
            self.removed_new.remove(env);
            self.dirty_new.insert(env.clone());
        } else {
            self.dirty_new.remove(env);
            self.removed_new.insert(env.clone());
        }
    }

    /// Text of `env`'s new-thread draft, or `""`.
    #[must_use]
    pub fn new_text(&self, env: &EnvId) -> &str {
        self.new_drafts.get(env).map_or("", Draft::text)
    }

    /// Whether `env` has a non-empty new-thread draft.
    #[must_use]
    pub fn is_new_dirty(&self, env: &EnvId) -> bool {
        self.new_drafts.contains_key(env)
    }

    /// Pending attachments for `env`'s new-thread draft.
    #[must_use]
    pub fn new_attachments(&self, env: &EnvId) -> &[AttachmentInput] {
        self.new_drafts
            .get(env)
            .map_or(&[], |draft| draft.attachments.as_slice())
    }

    /// Current revision of `env`'s new-thread draft, if present.
    #[must_use]
    pub fn new_revision(&self, env: &EnvId) -> Option<u64> {
        self.new_drafts.get(env).map(Draft::revision)
    }

    /// Replaces `env`'s new-thread draft text, bumping its revision and
    /// returning it. Attachments are preserved; setting the existing text is
    /// a no-op that returns the unchanged revision.
    pub fn set_new_text(&mut self, env: &EnvId, text: impl Into<String>) -> u64 {
        let text = text.into();
        let Some(draft) = self.new_drafts.get(env) else {
            if text.is_empty() {
                return self.new_revisions.get(env).copied().unwrap_or(0);
            }
            let revision = self.next_new_revision(env);
            self.new_drafts.insert(
                env.clone(),
                Draft {
                    text,
                    attachments: Vec::new(),
                    digests: Vec::new(),
                    revision,
                },
            );
            self.mark_new(env);
            return revision;
        };
        if draft.text == text {
            return draft.revision;
        }
        let attachments_empty = draft.attachments.is_empty();
        let revision = self.next_new_revision(env);
        if text.is_empty() && attachments_empty {
            self.new_drafts.remove(env);
        } else if let Some(draft) = self.new_drafts.get_mut(env) {
            draft.text = text;
            draft.revision = revision;
        }
        self.mark_new(env);
        revision
    }

    /// Appends an attachment to `env`'s new-thread draft, bumping its revision
    /// and returning it.
    pub fn add_new_attachment(&mut self, env: &EnvId, attachment: AttachmentInput) -> u64 {
        let revision = self.next_new_revision(env);
        let digest = attachment_digest(&attachment.data_base64);
        let draft = self.new_drafts.entry(env.clone()).or_insert_with(|| Draft {
            text: String::new(),
            attachments: Vec::new(),
            digests: Vec::new(),
            revision,
        });
        draft.attachments.push(attachment);
        draft.digests.push(digest);
        draft.revision = revision;
        self.mark_new(env);
        revision
    }

    /// Removes attachment `index` from `env`'s new-thread draft, returning the
    /// new revision when an attachment was removed.
    pub fn remove_new_attachment(&mut self, env: &EnvId, index: usize) -> Option<u64> {
        if index
            >= self
                .new_drafts
                .get(env)
                .map_or(0, |draft| draft.attachments.len())
        {
            return None;
        }
        let revision = self.next_new_revision(env);
        if let Some(draft) = self.new_drafts.get_mut(env) {
            let _removed = draft.attachments.remove(index);
            let _digest = draft.digests.remove(index);
            draft.revision = revision;
            if draft.is_empty() {
                self.new_drafts.remove(env);
            }
        }
        self.mark_new(env);
        Some(revision)
    }

    /// Discards `env`'s new-thread draft (text and attachments), bumps its
    /// revision, and invalidates any pending submission; returns whether a
    /// draft existed.
    pub fn clear_new(&mut self, env: &EnvId) -> bool {
        let existed = self.new_drafts.remove(env).is_some();
        let pending = self.new_submissions.remove(env).is_some();
        if existed || pending {
            let _revision = self.next_new_revision(env);
        }
        if existed {
            self.mark_new(env);
        }
        existed
    }

    /// Captures `env`'s new-thread draft for sending with a retry-stable turn
    /// id.
    #[must_use]
    pub fn begin_new_submission(&mut self, env: &EnvId) -> Option<DraftSubmission> {
        let (revision, text, attachments) = {
            let draft = self.new_drafts.get(env)?;
            if draft.text.trim().is_empty() && draft.attachments.is_empty() {
                return None;
            }
            (
                draft.revision,
                draft.text.clone(),
                draft.attachments.clone(),
            )
        };
        let turn_id = match self.new_submissions.get(env) {
            Some(pending) if pending.revision == revision => pending.turn_id.clone(),
            _ => {
                let turn_id = TurnId::new();
                self.new_submissions.insert(
                    env.clone(),
                    PendingSubmission {
                        revision,
                        turn_id: turn_id.clone(),
                    },
                );
                turn_id
            }
        };
        Some(DraftSubmission {
            turn_id,
            revision,
            text,
            attachments,
        })
    }

    /// Clears `env`'s new-thread draft after a successful send of `revision`.
    pub fn ack_new_submission(&mut self, env: &EnvId, revision: u64) -> bool {
        let pending_matches = self
            .new_submissions
            .get(env)
            .is_some_and(|pending| pending.revision == revision);
        if pending_matches {
            self.new_submissions.remove(env);
        }
        let matches = self
            .new_drafts
            .get(env)
            .is_some_and(|draft| draft.revision == revision);
        if matches {
            self.new_drafts.remove(env);
            self.mark_new(env);
        }
        matches
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(number: u64) -> ThreadKey {
        ThreadKey::new(
            EnvId::local(),
            ThreadId::parse(&format!("thr_01900000-0000-7000-8000-{number:012}"))
                .expect("valid thread id"),
        )
    }

    #[test]
    fn stale_ack_cleans_matching_pending_even_when_draft_revision_differs() {
        let mut drafts = Drafts::new();
        let thread = key(1);
        let _revision = drafts.set_text(&thread, "one");
        let submission = drafts.begin_submission(&thread).expect("submission");
        let _edited = drafts.set_text(&thread, "two");
        assert!(!drafts.ack_submission(&thread, submission.revision));
        assert!(!drafts.submissions.contains_key(&thread));
        assert_eq!(drafts.text(&thread), "two");

        let env = EnvId::local();
        let _new_revision = drafts.set_new_text(&env, "new one");
        let new_submission = drafts.begin_new_submission(&env).expect("new submission");
        let _new_edit = drafts.set_new_text(&env, "new two");
        assert!(!drafts.ack_new_submission(&env, new_submission.revision));
        assert!(!drafts.new_submissions.contains_key(&env));
        assert_eq!(drafts.new_text(&env), "new two");
    }

    #[test]
    fn identical_text_is_a_noop_without_bumping_revision() {
        let mut drafts = Drafts::new();
        let thread = key(1);
        let revision = drafts.set_text(&thread, "same");
        assert_eq!(drafts.set_text(&thread, "same"), revision);
        assert_eq!(drafts.revision(&thread), Some(revision));
        let submission = drafts.begin_submission(&thread).expect("submission");
        assert_eq!(submission.revision, revision);
        assert_eq!(
            drafts.begin_submission(&thread).expect("retry").turn_id,
            submission.turn_id
        );

        let env = EnvId::local();
        let new_revision = drafts.set_new_text(&env, "same new");
        assert_eq!(drafts.set_new_text(&env, "same new"), new_revision);
        assert_eq!(drafts.new_revision(&env), Some(new_revision));
        assert_eq!(drafts.set_text(&key(2), ""), 0);
        assert!(!drafts.is_dirty(&key(2)));
    }
}
