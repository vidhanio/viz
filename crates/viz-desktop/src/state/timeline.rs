//! Pure timeline derivations and client-side timeline UI state: tool action
//! classification, activity burst folding, per-thread fold memory,
//! scroll state, and path formatting.

use std::collections::{HashMap, HashSet};

use viz_client::protocol::{EntryId, ThreadId};

use super::Model;

/// Correlates an inline media slot or the open overlay.
#[derive(Debug, Clone)]
pub enum AttachmentRead {
    /// An inline image, holding one of the session's media admissions.
    Inline(super::MediaFetch),
    Preview(super::Ticket),
}

/// User action waiting for a full entry download.
#[derive(Debug, Clone, Copy)]
pub enum EntryAction {
    CopyPrompt,
    Preview(super::Ticket),
}

/// Client-side timeline UI state persisted in session memory across thread
/// switches.
///
/// Per-thread disclosure overrides live in [`super::EnvState::folds`];
/// connection-ephemeral in-flight fetches live in [`super::LiveSession`].
#[derive(Debug, Clone, Default)]
pub struct TimelineState {
    /// Fallback disclosure map when no thread id is selected (e.g. draft).
    pub draft_folds: HashMap<String, bool>,
    /// Monotonic revision bumped whenever any disclosure toggle or dismissed
    /// banner changes, used to invalidate virtualized timeline projections.
    pub fold_rev: u64,
    /// Markdown code-block keys (`"{msg_key}-code-{idx}"`) with word wrap
    /// enabled.
    pub wrapped_code: HashSet<String>,
    /// Whether the timeline viewport is scrolled > `120pt` above the bottom.
    pub far_from_bottom: bool,
    /// True when new streaming content arrived while scrolled away from bottom.
    pub unseen_activity: bool,
    /// Key of the most recently copied item (for transient Copy -> Check
    /// morph).
    pub copied_key: Option<String>,
    /// Open plan card overflow menu key, if any.
    pub open_plan_menu: Option<String>,
    /// Dismissed inline error banner keys.
    pub dismissed_errors: HashSet<String>,
    /// Explicit actions waiting for an entry download in the active thread.
    pub entry_actions: HashMap<(ThreadId, EntryId), EntryAction>,
}

/// Maximum code-block wrap keys retained per viewport.
const MAX_WRAPPED_CODE: usize = 256;
/// Maximum dismissed inline error keys retained per viewport.
const MAX_DISMISSED_ERRORS: usize = 128;

impl TimelineState {
    /// Increments [`Self::fold_rev`] after a disclosure or visibility change.
    pub const fn bump_fold_rev(&mut self) {
        self.fold_rev = self.fold_rev.wrapping_add(1);
    }

    /// Toggles word-wrap on `key` while keeping [`Self::wrapped_code`] bounded.
    pub fn toggle_wrapped_code(&mut self, key: String) {
        if !self.wrapped_code.remove(&key) {
            if self.wrapped_code.len() >= MAX_WRAPPED_CODE {
                self.wrapped_code.clear();
            }
            self.wrapped_code.insert(key);
        }
    }

    /// Records a dismissed inline error banner while keeping
    /// [`Self::dismissed_errors`] bounded.
    pub fn dismiss_error(&mut self, key: String) {
        if self.dismissed_errors.len() >= MAX_DISMISSED_ERRORS {
            self.dismissed_errors.clear();
        }
        self.dismissed_errors.insert(key);
    }

    /// Clears transient per-viewport state when switching threads while keeping
    /// per-thread fold memory intact.
    pub fn reset_viewport(&mut self) {
        self.far_from_bottom = false;
        self.unseen_activity = false;
        self.open_plan_menu = None;
        self.copied_key = None;
        self.wrapped_code.clear();
        self.dismissed_errors.clear();
        self.entry_actions.clear();
    }
}

pub use viz_transcript::present::{ToolAction, plural, split_path};

/// Strips the open thread's working directory prefix from `path` when inside
/// it.
#[must_use]
pub fn relative_path<'a>(model: &Model, path: &'a str) -> &'a str {
    let cwd = model.thread_state().map(|state| state.cwd.as_str());
    viz_transcript::present::relative_path(path, cwd)
}

/// First non-empty trimmed line of `text`.
#[must_use]
pub fn first_non_empty_line(text: &str) -> Option<&str> {
    text.lines().map(str::trim).find(|line| !line.is_empty())
}
