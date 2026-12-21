//! Per-thread composer drafts keyed by [`ThreadKey`].
//!
//! Drafts are clean per-tab values (no multi-draft concatenation), carry a
//! monotonic revision bumped on every edit, and persist atomically as one JSON
//! file under the client state directory. Clearing after a send is
//! revision-checked so text typed while a send is in flight is never clobbered.

use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write as _},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use viz_client::{PromptSubmission, ThreadKey};
use viz_config::{EnvId, StateRoot};
use viz_protocol::{AttachmentInput, ThreadId, TurnId};

const DRAFTS_FILE: &str = "drafts.json";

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

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredDraft {
    key: ThreadKey,
    text: String,
    #[serde(default)]
    attachments: Vec<AttachmentInput>,
    revision: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredNewDraft {
    env: EnvId,
    text: String,
    #[serde(default)]
    attachments: Vec<AttachmentInput>,
    revision: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct DraftFile {
    #[serde(default)]
    drafts: Vec<StoredDraft>,
    #[serde(default)]
    new_drafts: Vec<StoredNewDraft>,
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
}

impl Drafts {
    /// Empty drafts store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Path of the JSON drafts file for `state`.
    #[must_use]
    pub fn path_for(state: &StateRoot) -> PathBuf {
        state.client().join(DRAFTS_FILE)
    }

    /// Loads drafts for `state`, returning an empty set when no file exists.
    ///
    /// # Errors
    /// Returns read or JSON parse errors.
    pub fn load(state: &StateRoot) -> Result<Self, DraftsError> {
        Self::load_from(Self::path_for(state))
    }

    /// Loads drafts from `path`, returning an empty set when it does not exist.
    ///
    /// # Errors
    /// Returns read or JSON parse errors.
    pub fn load_from(path: impl AsRef<Path>) -> Result<Self, DraftsError> {
        let path = path.as_ref();
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(source) => {
                return Err(DraftsError::Read {
                    path: path.to_owned(),
                    source,
                });
            }
        };
        let file: DraftFile =
            serde_json::from_slice(&bytes).map_err(|source| DraftsError::Parse {
                path: path.to_owned(),
                source,
            })?;
        let mut drafts = Self::default();
        for stored in file.drafts {
            let draft = Draft {
                text: stored.text,
                attachments: stored.attachments,
                revision: stored.revision,
            };
            if !draft.is_empty() {
                drafts.revisions.insert(stored.key.clone(), stored.revision);
                drafts.drafts.insert(stored.key, draft);
            }
        }
        for stored in file.new_drafts {
            let draft = Draft {
                text: stored.text,
                attachments: stored.attachments,
                revision: stored.revision,
            };
            if !draft.is_empty() {
                drafts
                    .new_revisions
                    .insert(stored.env.clone(), stored.revision);
                drafts.new_drafts.insert(stored.env, draft);
            }
        }
        Ok(drafts)
    }

    /// Atomically saves drafts for `state`.
    ///
    /// # Errors
    /// Returns encoding or write errors.
    pub fn save(&self, state: &StateRoot) -> Result<(), DraftsError> {
        self.save_to(Self::path_for(state))
    }

    /// Atomically saves drafts to `path`.
    ///
    /// # Errors
    /// Returns encoding or write errors.
    pub fn save_to(&self, path: impl AsRef<Path>) -> Result<(), DraftsError> {
        let path = path.as_ref();
        let file = DraftFile {
            drafts: self
                .drafts
                .iter()
                .map(|(key, draft)| StoredDraft {
                    key: key.clone(),
                    text: draft.text.clone(),
                    attachments: draft.attachments.clone(),
                    revision: draft.revision,
                })
                .collect(),
            new_drafts: self
                .new_drafts
                .iter()
                .map(|(env, draft)| StoredNewDraft {
                    env: env.clone(),
                    text: draft.text.clone(),
                    attachments: draft.attachments.clone(),
                    revision: draft.revision,
                })
                .collect(),
        };
        let bytes = serde_json::to_vec_pretty(&file).map_err(DraftsError::Encode)?;
        let directory = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(directory).map_err(|source| DraftsError::Save {
            path: path.to_owned(),
            source,
        })?;
        let mut temp = NamedTempFile::new_in(directory).map_err(|source| DraftsError::Save {
            path: path.to_owned(),
            source,
        })?;
        temp.write_all(&bytes).map_err(|source| DraftsError::Save {
            path: path.to_owned(),
            source,
        })?;
        temp.persist(path).map_err(|error| DraftsError::Save {
            path: path.to_owned(),
            source: error.error,
        })?;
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

    /// Replaces `key`'s draft text, bumping its revision and returning it.
    ///
    /// Attachments are preserved; an empty text with no attachments removes the
    /// stored draft while keeping the revision monotonic.
    pub fn set_text(&mut self, key: &ThreadKey, text: impl Into<String>) -> u64 {
        let text = text.into();
        let revision = self.next_revision(key);
        let attachments = self
            .drafts
            .get(key)
            .map(|draft| draft.attachments.clone())
            .unwrap_or_default();
        if text.is_empty() && attachments.is_empty() {
            self.drafts.remove(key);
        } else {
            self.drafts.insert(
                key.clone(),
                Draft {
                    text,
                    attachments,
                    revision,
                },
            );
        }
        revision
    }

    /// Appends an attachment to `key`'s draft, bumping its revision and
    /// returning it.
    pub fn add_attachment(&mut self, key: &ThreadKey, attachment: AttachmentInput) -> u64 {
        let revision = self.next_revision(key);
        let draft = self.drafts.entry(key.clone()).or_insert_with(|| Draft {
            text: String::new(),
            attachments: Vec::new(),
            revision,
        });
        draft.attachments.push(attachment);
        draft.revision = revision;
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
            draft.revision = revision;
            if draft.is_empty() {
                self.drafts.remove(key);
            }
        }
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
        }
        matches
    }

    fn next_new_revision(&mut self, env: &EnvId) -> u64 {
        let slot = self.new_revisions.entry(env.clone()).or_insert(0);
        *slot = slot.saturating_add(1);
        *slot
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
    /// returning it. Attachments are preserved.
    pub fn set_new_text(&mut self, env: &EnvId, text: impl Into<String>) -> u64 {
        let text = text.into();
        let revision = self.next_new_revision(env);
        let attachments = self
            .new_drafts
            .get(env)
            .map(|draft| draft.attachments.clone())
            .unwrap_or_default();
        if text.is_empty() && attachments.is_empty() {
            self.new_drafts.remove(env);
        } else {
            self.new_drafts.insert(
                env.clone(),
                Draft {
                    text,
                    attachments,
                    revision,
                },
            );
        }
        revision
    }

    /// Appends an attachment to `env`'s new-thread draft, bumping its revision
    /// and returning it.
    pub fn add_new_attachment(&mut self, env: &EnvId, attachment: AttachmentInput) -> u64 {
        let revision = self.next_new_revision(env);
        let draft = self.new_drafts.entry(env.clone()).or_insert_with(|| Draft {
            text: String::new(),
            attachments: Vec::new(),
            revision,
        });
        draft.attachments.push(attachment);
        draft.revision = revision;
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
            draft.revision = revision;
            if draft.is_empty() {
                self.new_drafts.remove(env);
            }
        }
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
    fn attachments_survive_text_edits_and_json_roundtrip() {
        let mut drafts = Drafts::new();
        let thread = key(2);
        let env = EnvId::local();
        let attachment = AttachmentInput {
            name: "shot.png".into(),
            mime: "image/png".into(),
            data_base64: "aGVsbG8=".into(),
        };
        let _new_revision = drafts.add_new_attachment(&env, attachment.clone());
        let revision = drafts.add_attachment(&thread, attachment.clone());
        assert_eq!(
            drafts.attachments(&thread),
            std::slice::from_ref(&attachment)
        );
        assert_eq!(
            drafts.new_attachments(&env),
            std::slice::from_ref(&attachment)
        );
        let _edit = drafts.set_text(&thread, "look at this");
        let _new_edit = drafts.set_new_text(&env, "new draft");
        assert_eq!(drafts.text(&thread), "look at this");
        assert_eq!(
            drafts.attachments(&thread),
            std::slice::from_ref(&attachment)
        );
        assert_eq!(
            drafts.new_attachments(&env),
            std::slice::from_ref(&attachment)
        );
        assert!(drafts.revision(&thread).is_some_and(|next| next > revision));

        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("drafts.json");
        drafts.save_to(&path).expect("save drafts");
        let loaded = Drafts::load_from(&path).expect("load drafts");
        assert_eq!(loaded.text(&thread), "look at this");
        assert_eq!(
            loaded.attachments(&thread),
            std::slice::from_ref(&attachment)
        );
        assert_eq!(loaded.new_text(&env), "new draft");
        assert_eq!(loaded.new_attachments(&env), &[attachment]);

        let mut loaded = loaded;
        let _removed = loaded.remove_attachment(&thread, 0);
        assert_eq!(loaded.attachments(&thread).len(), 0);
        assert_eq!(loaded.text(&thread), "look at this");
        let _removed = loaded.remove_new_attachment(&env, 0);
        assert_eq!(loaded.new_attachments(&env).len(), 0);
        let _cleared = loaded.remove_attachment(&thread, 99);
        assert_eq!(loaded.text(&thread), "look at this");
    }
}
