//! Per-target composer drafts keyed by [`DraftTarget`].
//!
//! Drafts are clean per-tab values (no multi-draft concatenation), carry a
//! monotonic revision bumped on every real edit, and persist their text
//! atomically as one JSON file per thread or new-thread target under the
//! client state directory. Attachments stay in memory on the draft until sent
//! or cleared.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
};

use viz_client::{PromptSubmission, ThreadKey};
use viz_config::{EnvId, StateRoot};
use viz_protocol::{AttachmentInput, ThreadId, TurnId};

mod storage;

use storage::{StoredDraft, draft_path, remove_draft, write_draft};

const DRAFTS_DIR: &str = "drafts";

/// Which composer draft a picker, command, or edit writes to.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DraftTarget {
    /// An active thread's saved draft and thread settings.
    Thread(ThreadKey),
    /// The new-thread draft for one environment.
    New(EnvId),
}

impl DraftTarget {
    /// Environment owning the target draft.
    #[must_use]
    pub const fn env(&self) -> &EnvId {
        match self {
            Self::Thread(key) => &key.env,
            Self::New(env) => env,
        }
    }
}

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

/// One target's draft, isolated from every other target.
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

/// Serialized per-target drafts, revisions, and pending submissions.
#[derive(Debug, Clone, Default)]
#[expect(
    clippy::struct_field_names,
    reason = "the draft map is the primary collection owned by Drafts"
)]
pub struct Drafts {
    drafts: BTreeMap<DraftTarget, Draft>,
    revisions: BTreeMap<DraftTarget, u64>,
    submissions: BTreeMap<DraftTarget, PendingSubmission>,
    dirty: BTreeSet<DraftTarget>,
    removed: BTreeSet<DraftTarget>,
}

impl Drafts {
    /// Empty drafts store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Directory holding per-draft JSON files.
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
            let (target, text, revision) = stored.into_parts();
            if text.is_empty() {
                continue;
            }
            let draft = Draft {
                text,
                attachments: Vec::new(),
                revision,
            };
            drafts.revisions.insert(target.clone(), revision);
            drafts.drafts.insert(target, draft);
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

    /// Atomically saves changed drafts to the drafts directory `path`,
    /// clearing persisted change records as each write or removal succeeds.
    ///
    /// # Errors
    /// Returns encoding or write errors.
    pub fn save_to(&mut self, path: impl AsRef<Path>) -> Result<(), DraftsError> {
        let root = path.as_ref();
        if self.dirty.is_empty() && self.removed.is_empty() {
            return Ok(());
        }
        fs::create_dir_all(root).map_err(|source| DraftsError::Save {
            path: root.to_owned(),
            source,
        })?;
        for target in self.dirty.clone() {
            let file = draft_path(root, &target);
            if let Some(draft) = self
                .drafts
                .get(&target)
                .filter(|draft| !draft.text.is_empty())
            {
                let stored = match &target {
                    DraftTarget::Thread(key) => {
                        StoredDraft::thread(key.clone(), draft.text.clone(), draft.revision)
                    }
                    DraftTarget::New(env) => {
                        StoredDraft::new(env.clone(), draft.text.clone(), draft.revision)
                    }
                };
                write_draft(&file, &stored)?;
            } else {
                remove_draft(&file)?;
            }
            self.dirty.remove(&target);
        }
        for target in self.removed.clone() {
            remove_draft(&draft_path(root, &target))?;
            self.removed.remove(&target);
        }
        Ok(())
    }

    /// Draft for `target`, if it has text or attachments.
    #[must_use]
    pub fn draft(&self, target: &DraftTarget) -> Option<&Draft> {
        self.drafts.get(target)
    }

    /// Draft text for `target`, or `""`.
    #[must_use]
    pub fn text(&self, target: &DraftTarget) -> &str {
        self.drafts.get(target).map_or("", Draft::text)
    }

    /// Pending attachments for `target`.
    #[must_use]
    pub fn attachments(&self, target: &DraftTarget) -> &[AttachmentInput] {
        self.drafts
            .get(target)
            .map_or(&[], |draft| draft.attachments.as_slice())
    }

    /// Current revision of `target`'s draft, if present.
    #[must_use]
    pub fn revision(&self, target: &DraftTarget) -> Option<u64> {
        self.drafts.get(target).map(Draft::revision)
    }

    /// Whether `target` has a non-empty draft.
    #[must_use]
    pub fn has_draft(&self, target: &DraftTarget) -> bool {
        self.drafts.contains_key(target)
    }

    /// Whether any draft change is pending persistence.
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        !self.dirty.is_empty() || !self.removed.is_empty()
    }

    /// Iterates over all stored drafts in target order.
    pub fn iter(&self) -> impl Iterator<Item = (&DraftTarget, &Draft)> {
        self.drafts.iter()
    }

    /// Number of stored drafts.
    #[must_use]
    pub fn len(&self) -> usize {
        self.drafts.len()
    }

    /// Whether no draft is stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.drafts.is_empty()
    }

    fn next_revision(&mut self, target: &DraftTarget) -> u64 {
        let slot = self.revisions.entry(target.clone()).or_insert(0);
        *slot = slot.saturating_add(1);
        *slot
    }

    fn mark(&mut self, target: &DraftTarget) {
        let has_text = self
            .drafts
            .get(target)
            .is_some_and(|draft| !draft.text.is_empty());
        if has_text {
            self.removed.remove(target);
            self.dirty.insert(target.clone());
        } else {
            self.dirty.remove(target);
            self.removed.insert(target.clone());
        }
    }

    /// Replaces `target`'s draft text, bumping its revision and returning it.
    ///
    /// Attachments are preserved; an empty text with no attachments removes
    /// the stored draft while keeping the revision monotonic. Setting the
    /// existing text is a no-op that returns the unchanged revision.
    pub fn set_text(&mut self, target: &DraftTarget, text: impl Into<String>) -> u64 {
        let text = text.into();
        let Some(draft) = self.drafts.get(target) else {
            if text.is_empty() {
                return self.revisions.get(target).copied().unwrap_or(0);
            }
            let revision = self.next_revision(target);
            self.drafts.insert(
                target.clone(),
                Draft {
                    text,
                    attachments: Vec::new(),
                    revision,
                },
            );
            self.mark(target);
            return revision;
        };
        if draft.text == text {
            return draft.revision;
        }
        let attachments_empty = draft.attachments.is_empty();
        let revision = self.next_revision(target);
        if text.is_empty() && attachments_empty {
            self.drafts.remove(target);
        } else if let Some(draft) = self.drafts.get_mut(target) {
            draft.text = text;
            draft.revision = revision;
        }
        self.mark(target);
        revision
    }

    /// Appends an attachment to `target`'s draft, bumping its revision and
    /// returning it.
    pub fn add_attachment(&mut self, target: &DraftTarget, attachment: AttachmentInput) -> u64 {
        let revision = self.next_revision(target);
        let draft = self.drafts.entry(target.clone()).or_insert_with(|| Draft {
            text: String::new(),
            attachments: Vec::new(),
            revision,
        });
        draft.attachments.push(attachment);
        draft.revision = revision;
        self.mark(target);
        revision
    }

    /// Removes attachment `index` from `target`'s draft, returning the new
    /// revision when an attachment was removed.
    pub fn remove_attachment(&mut self, target: &DraftTarget, index: usize) -> Option<u64> {
        if index
            >= self
                .drafts
                .get(target)
                .map_or(0, |draft| draft.attachments.len())
        {
            return None;
        }
        let revision = self.next_revision(target);
        if let Some(draft) = self.drafts.get_mut(target) {
            let _removed = draft.attachments.remove(index);
            draft.revision = revision;
            if draft.is_empty() {
                self.drafts.remove(target);
            }
        }
        self.mark(target);
        Some(revision)
    }

    /// Discards `target`'s draft (text and attachments), bumps its revision,
    /// and invalidates any pending submission; returns whether a draft existed.
    pub fn clear(&mut self, target: &DraftTarget) -> bool {
        let existed = self.drafts.remove(target).is_some();
        let pending = self.submissions.remove(target).is_some();
        if existed || pending {
            let _revision = self.next_revision(target);
        }
        if existed {
            self.mark(target);
        }
        existed
    }

    /// Captures `target`'s draft for sending, allocating or reusing a
    /// retry-stable [`TurnId`] for the unchanged revision.
    #[must_use]
    pub fn begin_submission(&mut self, target: &DraftTarget) -> Option<DraftSubmission> {
        let (revision, text, attachments) = {
            let draft = self.drafts.get(target)?;
            if draft.text.trim().is_empty() && draft.attachments.is_empty() {
                return None;
            }
            (
                draft.revision,
                draft.text.clone(),
                draft.attachments.clone(),
            )
        };
        let turn_id = match self.submissions.get(target) {
            Some(pending) if pending.revision == revision => pending.turn_id.clone(),
            _ => {
                let turn_id = TurnId::new();
                self.submissions.insert(
                    target.clone(),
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

    /// Clears `target`'s draft after a successful send of `revision`, unless
    /// the draft was edited in the meantime. Returns whether it was cleared.
    pub fn ack_submission(&mut self, target: &DraftTarget, revision: u64) -> bool {
        let pending_matches = self
            .submissions
            .get(target)
            .is_some_and(|pending| pending.revision == revision);
        if pending_matches {
            self.submissions.remove(target);
        }
        let matches = self
            .drafts
            .get(target)
            .is_some_and(|draft| draft.revision == revision);
        if matches {
            self.drafts.remove(target);
            self.mark(target);
        }
        matches
    }

    /// Text of `env`'s new-thread draft, or `""`.
    #[must_use]
    pub fn new_text(&self, env: &EnvId) -> &str {
        self.text(&DraftTarget::New(env.clone()))
    }

    /// Replaces `env`'s new-thread draft text, bumping its revision.
    pub fn set_new_text(&mut self, env: &EnvId, text: impl Into<String>) -> u64 {
        self.set_text(&DraftTarget::New(env.clone()), text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(number: u64) -> DraftTarget {
        DraftTarget::Thread(ThreadKey::new(
            EnvId::local(),
            ThreadId::parse(&format!("thr_01900000-0000-7000-8000-{number:012}"))
                .expect("valid thread id"),
        ))
    }

    #[test]
    fn stale_ack_cleans_matching_pending_even_when_draft_revision_differs() {
        let mut drafts = Drafts::new();
        let thread = target(1);
        let _revision = drafts.set_text(&thread, "one");
        let submission = drafts.begin_submission(&thread).expect("submission");
        let _edited = drafts.set_text(&thread, "two");
        assert!(!drafts.ack_submission(&thread, submission.revision));
        assert!(!drafts.submissions.contains_key(&thread));
        assert_eq!(drafts.text(&thread), "two");

        let env = DraftTarget::New(EnvId::local());
        let _new_revision = drafts.set_text(&env, "new one");
        let new_submission = drafts.begin_submission(&env).expect("new submission");
        let _new_edit = drafts.set_text(&env, "new two");
        assert!(!drafts.ack_submission(&env, new_submission.revision));
        assert!(!drafts.submissions.contains_key(&env));
        assert_eq!(drafts.text(&env), "new two");
    }

    #[test]
    fn identical_text_is_a_noop_without_bumping_revision() {
        let mut drafts = Drafts::new();
        let thread = target(1);
        let revision = drafts.set_text(&thread, "same");
        assert_eq!(drafts.set_text(&thread, "same"), revision);
        assert_eq!(drafts.revision(&thread), Some(revision));
        let submission = drafts.begin_submission(&thread).expect("submission");
        assert_eq!(submission.revision, revision);
        assert_eq!(
            drafts.begin_submission(&thread).expect("retry").turn_id,
            submission.turn_id
        );

        let env = DraftTarget::New(EnvId::local());
        let new_revision = drafts.set_text(&env, "same new");
        assert_eq!(drafts.set_text(&env, "same new"), new_revision);
        assert_eq!(drafts.revision(&env), Some(new_revision));
        assert_eq!(drafts.set_text(&target(2), ""), 0);
        assert!(!drafts.has_draft(&target(2)));
    }
}
