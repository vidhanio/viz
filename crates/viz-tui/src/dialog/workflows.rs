//! Modal state for workspace workflows: full-text search, subscription usage,
//! inline text prompts, delete confirmation, and workflow select choices.

use viz_app::{
    EnvId, ThreadKey,
    protocol::{EntryId, SearchHit, ThreadId},
};

/// One search hit tagged with the environment that returned it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHitRow {
    pub env: EnvId,
    pub thread_id: ThreadId,
    pub entry_id: EntryId,
    pub entry_seq: i64,
    pub thread_title: String,
    pub snippet: String,
}

impl SearchHitRow {
    #[must_use]
    pub fn from_hit(env: EnvId, hit: SearchHit) -> Self {
        Self {
            env,
            thread_id: hit.thread_id,
            entry_id: hit.entry_id,
            entry_seq: hit.entry_seq,
            thread_title: hit.thread_title,
            snippet: hit.snippet,
        }
    }

    /// Key of the matching thread.
    #[must_use]
    pub fn key(&self) -> ThreadKey {
        ThreadKey::new(self.env.clone(), self.thread_id.clone())
    }
}

/// Live full-text transcript search dialog state.
#[derive(Debug, Default)]
pub struct SearchDialog {
    query: String,
    request_id: u64,
    hits: Vec<SearchHitRow>,
    selected: usize,
    loading: bool,
    searched: bool,
    error: Option<String>,
}

impl SearchDialog {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn query(&self) -> &str {
        &self.query
    }

    #[must_use]
    pub const fn request_id(&self) -> u64 {
        self.request_id
    }

    #[must_use]
    pub fn hits(&self) -> &[SearchHitRow] {
        &self.hits
    }

    #[must_use]
    pub const fn selected(&self) -> usize {
        self.selected
    }

    #[must_use]
    pub const fn loading(&self) -> bool {
        self.loading
    }

    #[must_use]
    pub const fn searched(&self) -> bool {
        self.searched
    }

    #[must_use]
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    #[must_use]
    pub fn selected_hit(&self) -> Option<&SearchHitRow> {
        self.hits.get(self.selected)
    }

    pub fn append(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.query.push_str(text);
        self.reset_query_state();
    }

    pub fn backspace(&mut self) {
        if self.query.pop().is_some() {
            self.reset_query_state();
        }
    }

    pub fn clear_query(&mut self) {
        if !self.query.is_empty() {
            self.query.clear();
            self.reset_query_state();
        }
    }

    fn reset_query_state(&mut self) {
        self.request_id = self.request_id.saturating_add(1);
        self.hits.clear();
        self.selected = 0;
        self.searched = false;
        self.error = None;
        self.loading = false;
    }

    pub const fn mark_loading(&mut self) {
        self.loading = true;
    }

    pub fn fail_without_search(&mut self, error: impl Into<String>) {
        self.loading = false;
        self.searched = false;
        self.error = Some(error.into());
    }

    pub const fn move_selection(&mut self, forward: bool) {
        self.selected = step_selection(self.selected, self.hits.len(), forward);
    }

    pub const fn select_index(&mut self, index: usize) -> bool {
        if index >= self.hits.len() {
            return false;
        }
        self.selected = index;
        true
    }

    /// Installs results for `request_id`, dropping stale responses.
    pub fn install(&mut self, request_id: u64, result: Result<Vec<SearchHitRow>, String>) -> bool {
        if request_id != self.request_id {
            return false;
        }
        self.loading = false;
        self.searched = true;
        match result {
            Ok(rows) => {
                self.hits = rows;
                self.selected = 0;
                self.error = None;
            }
            Err(error) => {
                self.hits.clear();
                self.selected = 0;
                self.error = Some(error);
            }
        }
        true
    }
}

/// Subscription usage overlay state; provider data itself comes live from
/// [`viz_app::FleetState`].
#[derive(Debug, Default)]
pub struct UsageDialog {
    pub loading: bool,
    pub error: Option<String>,
    pub scroll: usize,
}

impl UsageDialog {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn begin_refresh(&mut self) {
        self.loading = true;
        self.error = None;
    }

    pub fn fail_without_envs(&mut self, message: &str) {
        self.loading = false;
        self.error = Some(message.to_owned());
    }

    pub fn finish(&mut self, result: Result<(), String>) {
        self.loading = false;
        self.error = result.err();
    }

    pub const fn scroll_up(&mut self, amount: usize) {
        self.scroll = self.scroll.saturating_sub(amount);
    }

    pub const fn scroll_down(&mut self, amount: usize) {
        self.scroll = self.scroll.saturating_add(amount);
    }
}

/// Focused button of the delete confirmation modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmChoice {
    Delete,
    Cancel,
}

/// Explicit delete confirmation modal state.
#[derive(Debug, Clone)]
pub struct ConfirmDialog {
    pub key: ThreadKey,
    pub title: String,
    pub worktree: Option<String>,
    pub selected: ConfirmChoice,
}

impl ConfirmDialog {
    #[must_use]
    pub const fn new(key: ThreadKey, title: String, worktree: Option<String>) -> Self {
        Self {
            key,
            title,
            worktree,
            selected: ConfirmChoice::Delete,
        }
    }

    pub const fn toggle(&mut self) {
        self.selected = match self.selected {
            ConfirmChoice::Delete => ConfirmChoice::Cancel,
            ConfirmChoice::Cancel => ConfirmChoice::Delete,
        };
    }

    #[must_use]
    pub const fn confirmed(&self) -> bool {
        matches!(self.selected, ConfirmChoice::Delete)
    }
}

/// Editable single-line text buffer with a UTF-8-safe byte cursor.
#[derive(Debug, Clone, Default)]
pub struct TextInput {
    text: String,
    cursor: usize,
}

impl TextInput {
    #[must_use]
    pub fn new(text: impl Into<String>) -> Self {
        let text = text.into();
        let cursor = text.len();
        Self { text, cursor }
    }

    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    #[must_use]
    pub const fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn insert_char(&mut self, character: char) {
        self.text.insert(self.cursor, character);
        self.cursor = self.cursor.saturating_add(character.len_utf8());
    }

    pub fn insert_str(&mut self, text: &str) {
        self.text.insert_str(self.cursor, text);
        self.cursor = self.cursor.saturating_add(text.len());
    }

    pub fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        if let Some(character) = self.text[..self.cursor].chars().next_back() {
            let start = self.cursor.saturating_sub(character.len_utf8());
            self.text.remove(start);
            self.cursor = start;
        }
    }

    pub fn delete(&mut self) {
        if self.cursor < self.text.len() && self.text.is_char_boundary(self.cursor) {
            self.text.remove(self.cursor);
        }
    }

    pub fn left(&mut self) {
        if let Some(character) = self.text[..self.cursor].chars().next_back() {
            self.cursor = self.cursor.saturating_sub(character.len_utf8());
        }
    }

    pub fn right(&mut self) {
        if let Some(character) = self.text[self.cursor..].chars().next() {
            self.cursor = self.cursor.saturating_add(character.len_utf8());
        }
    }

    pub const fn home(&mut self) {
        self.cursor = 0;
    }

    pub const fn end(&mut self) {
        self.cursor = self.text.len();
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
    }
}

/// What accepting an inline text prompt does next.
#[derive(Debug, Clone)]
pub enum PromptPurpose {
    RenameThread {
        key: ThreadKey,
        original: String,
    },
    ForkTitle {
        source: ThreadKey,
        original: String,
    },
    NewThreadDirectory {
        env: EnvId,
    },
    NewThreadBranch {
        env: EnvId,
        cwd: String,
    },
    ForkBranch {
        source: ThreadKey,
        title: Option<String>,
    },
}

/// Single-line inline text prompt modal state.
#[derive(Debug)]
pub struct TextPrompt {
    pub title: &'static str,
    pub hint: &'static str,
    pub input: TextInput,
    pub purpose: PromptPurpose,
    pub error: Option<String>,
}

impl TextPrompt {
    #[must_use]
    pub const fn new(
        title: &'static str,
        hint: &'static str,
        input: TextInput,
        purpose: PromptPurpose,
    ) -> Self {
        Self {
            title,
            hint,
            input,
            purpose,
            error: None,
        }
    }

    pub fn fail(&mut self, message: impl Into<String>) {
        self.error = Some(message.into());
    }

    pub fn clear_error(&mut self) {
        self.error = None;
    }
}

/// Selection values for workflow [`crate::dialog::SelectDialog`]s.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkflowChoice {
    Noop,
    NewThreadTarget {
        env: EnvId,
        cwd: String,
    },
    EnterNewThreadDirectory {
        env: EnvId,
    },
    WorktreeCurrent {
        env: EnvId,
        cwd: String,
    },
    WorktreeExisting {
        env: EnvId,
        cwd: String,
    },
    WorktreeNewBranch {
        env: EnvId,
        cwd: String,
    },
    LaunchIn {
        env: EnvId,
        cwd: String,
        worktree_branch: Option<String>,
    },
    EnterNewThreadBranch {
        env: EnvId,
        cwd: String,
    },
    ForkSameCheckout {
        source: ThreadKey,
        title: Option<String>,
    },
    ForkNewWorktree {
        source: ThreadKey,
        title: Option<String>,
    },
    OpenThread(ThreadKey),
}

const fn step_selection(current: usize, len: usize, forward: bool) -> usize {
    if len == 0 {
        return 0;
    }
    if forward {
        (current + 1) % len
    } else {
        (current + len - 1) % len
    }
}

#[cfg(test)]
mod tests {
    #![expect(
        clippy::assert_is_empty,
        reason = "empty search results are asserted explicitly"
    )]
    use viz_app::{EnvId, ThreadKey, protocol::ThreadId};

    use super::{ConfirmChoice, ConfirmDialog, SearchDialog, TextInput, UsageDialog};

    #[test]
    fn text_input_edits_at_utf8_boundaries() {
        let mut input = TextInput::new("héllo");
        input.insert_char('!');
        assert_eq!(input.text(), "héllo!");
        input.left();
        input.left();
        input.backspace();
        assert_eq!(input.text(), "hélo!");
        input.home();
        input.insert_char('>');
        assert_eq!(input.text(), ">hélo!");
        input.end();
        input.delete();
        assert_eq!(input.text(), ">hélo!");
        input.clear();
        assert_eq!(input.text(), "");
    }

    #[test]
    fn search_install_drops_stale_request_ids() {
        let mut search = SearchDialog::new();
        search.append("alpha");
        let first = search.request_id();
        search.append(" beta");
        let second = search.request_id();
        assert!(second > first);
        assert!(!search.install(first, Ok(Vec::new())));
        assert!(!search.searched());
        assert!(search.install(second, Err("offline".into())));
        assert!(search.searched());
        assert_eq!(search.error(), Some("offline"));
        assert!(search.hits().is_empty());
    }

    #[test]
    fn confirm_toggles_and_usage_clears_loading_on_finish() {
        let key = ThreadKey::new(EnvId::local(), ThreadId::new());
        let mut confirm = ConfirmDialog::new(key, "Thread".into(), Some("/tmp/wt".into()));
        assert!(confirm.confirmed());
        confirm.toggle();
        assert_eq!(confirm.selected, ConfirmChoice::Cancel);
        confirm.toggle();
        assert!(confirm.confirmed());

        let mut usage = UsageDialog::new();
        usage.begin_refresh();
        usage.finish(Err("boom".into()));
        assert!(!usage.loading);
        assert_eq!(usage.error.as_deref(), Some("boom"));
        usage.begin_refresh();
        usage.finish(Ok(()));
        assert!(!usage.loading);
        assert!(usage.error.is_none());
    }
}
