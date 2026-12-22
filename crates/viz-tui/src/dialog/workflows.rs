//! Modal state for workspace workflows: full-text search, subscription usage,
//! inline text prompts, delete confirmation, and workflow select choices.

use std::ops::{Deref, DerefMut};

use viz_app::{
    EnvId, FleetState, ThreadKey,
    protocol::{EntryId, SearchHit, ThreadId, UsageStatus},
};

use super::{Item, SelectDialog, Status};

/// Normalizes bracketed-paste text for single-line inputs, replacing line
/// breaks with single spaces and stripping leading/trailing breaks.
#[must_use]
pub fn single_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_break = false;
    for ch in text.chars() {
        if ch == '\r' || ch == '\n' {
            pending_break = true;
            continue;
        }
        if pending_break && !out.is_empty() {
            out.push(' ');
        }
        pending_break = false;
        out.push(ch);
    }
    out
}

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
    hits: Vec<SearchHitRow>,
    selected: usize,
    loading: Option<u64>,
    searched: bool,
    error: Option<String>,
    warning: Option<String>,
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
    pub fn hits(&self) -> &[SearchHitRow] {
        &self.hits
    }

    #[must_use]
    pub const fn selected(&self) -> usize {
        self.selected
    }

    #[must_use]
    pub const fn loading(&self) -> bool {
        self.loading.is_some()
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
    pub fn warning(&self) -> Option<&str> {
        self.warning.as_deref()
    }

    #[must_use]
    pub fn selected_hit(&self) -> Option<&SearchHitRow> {
        self.hits.get(self.selected)
    }

    pub fn append(&mut self, text: &str) {
        let text = single_line(text);
        if text.is_empty() {
            return;
        }
        self.query.push_str(&text);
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
        self.loading = None;
        self.hits.clear();
        self.selected = 0;
        self.searched = false;
        self.error = None;
        self.warning = None;
    }

    pub fn mark_loading(&mut self, request_id: u64) {
        self.loading = Some(request_id);
        self.error = None;
        self.warning = None;
    }

    pub fn fail_without_search(&mut self, error: impl Into<String>) {
        self.loading = None;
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
    pub fn install(
        &mut self,
        request_id: u64,
        result: Result<Vec<SearchHitRow>, String>,
        warning: Option<String>,
    ) -> bool {
        if self.loading != Some(request_id) {
            return false;
        }
        self.loading = None;
        self.searched = true;
        self.warning = warning;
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
    pub loading: Option<u64>,
    pub error: Option<String>,
    pub scroll: usize,
}

impl UsageDialog {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn begin_refresh(&mut self, request_id: u64) {
        self.loading = Some(request_id);
        self.error = None;
    }

    pub fn fail_without_envs(&mut self, message: &str) {
        self.loading = None;
        self.error = Some(message.to_owned());
    }

    pub const fn loading(&self) -> bool {
        self.loading.is_some()
    }

    pub fn finish(&mut self, request_id: u64, result: Result<(), String>) -> bool {
        if self.loading != Some(request_id) {
            return false;
        }
        self.loading = None;
        self.error = result.err();
        true
    }

    pub const fn scroll_up(&mut self, amount: usize) {
        self.scroll = self.scroll.saturating_sub(amount);
    }

    pub const fn scroll_down(&mut self, amount: usize) {
        self.scroll = self.scroll.saturating_add(amount);
    }

    pub fn clamp_scroll(&mut self, max_scroll: usize) {
        self.scroll = self.scroll.min(max_scroll);
    }

    /// Number of body rows `usage_lines` renders for the live fleet snapshot.
    #[must_use]
    pub fn content_rows(&self, fleet: &FleetState) -> usize {
        let mut rows = usize::from(self.loading.is_some()) + usize::from(self.error.is_some());
        let mut reported = 0_usize;
        for env in fleet.envs() {
            for subscription in env.workspace.subscriptions() {
                reported = reported.saturating_add(1);
                rows = rows.saturating_add(subscription_rows(subscription).saturating_add(1));
            }
        }
        if reported == 0 {
            rows = rows.saturating_add(1);
        }
        rows
    }
}

fn subscription_rows(subscription: &viz_app::protocol::SubscriptionUsage) -> usize {
    let mut rows = 1_usize;
    match &subscription.status {
        UsageStatus::Available => {}
        UsageStatus::Stale { .. } | UsageStatus::Unavailable { .. } => {
            rows = rows.saturating_add(1);
        }
        UsageStatus::Unsupported { message } => {
            if message
                .as_deref()
                .map(str::trim)
                .is_some_and(|message| !message.is_empty())
            {
                rows = rows.saturating_add(1);
            }
        }
    }
    if subscription.windows.is_empty() {
        rows.saturating_add(1)
    } else {
        rows.saturating_add(subscription.windows.len())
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
            selected: ConfirmChoice::Cancel,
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

/// Which Git listing a workflow requested.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitKind {
    Worktrees,
    Branches,
}

/// What the workflow will do with a Git listing result.
#[derive(Debug, Clone)]
pub enum GitOrigin {
    NewThread,
    WorktreePicker,
}

/// Request identity stored on the workflow dialog instance that initiated it.
#[derive(Debug, Clone)]
pub struct GitLoading {
    pub request_id: u64,
    pub kind: GitKind,
    pub origin: GitOrigin,
    pub env: EnvId,
    pub path: String,
}

/// Selection dialog that owns any in-flight Git listing request.
#[derive(Debug)]
pub struct WorkflowDialog {
    pub select: SelectDialog<WorkflowChoice>,
    pub loading: Option<GitLoading>,
}

impl WorkflowDialog {
    pub fn new(title: &'static str, items: Vec<Item<WorkflowChoice>>) -> Self {
        let status = items.is_empty().then_some(Status::Empty("None"));
        Self {
            select: SelectDialog::new(title, items).with_status(status),
            loading: None,
        }
    }

    pub fn loading(title: &'static str, loading: GitLoading) -> Self {
        Self {
            select: SelectDialog::new(title, Vec::new()).with_status(Some(Status::Loading)),
            loading: Some(loading),
        }
    }
}

impl Deref for WorkflowDialog {
    type Target = SelectDialog<WorkflowChoice>;

    fn deref(&self) -> &Self::Target {
        &self.select
    }
}

impl DerefMut for WorkflowDialog {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.select
    }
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
        search.mark_loading(1);
        search.append(" beta");
        assert!(!search.loading());
        assert!(!search.install(1, Ok(Vec::new()), None));
        assert!(!search.searched());
        search.mark_loading(2);
        assert!(search.install(2, Err("offline".into()), None));
        assert!(search.searched());
        assert_eq!(search.error(), Some("offline"));
        assert!(search.hits().is_empty());
        search.append(" line");
        assert_eq!(search.query(), "alpha beta line");
        assert_eq!(super::single_line("a\r\nb\n"), "a b");
    }

    #[test]
    fn confirm_toggles_and_usage_clears_loading_on_finish() {
        let key = ThreadKey::new(EnvId::local(), ThreadId::new());
        let mut confirm = ConfirmDialog::new(key, "Thread".into(), Some("/tmp/wt".into()));
        assert_eq!(confirm.selected, ConfirmChoice::Cancel);
        assert!(!confirm.confirmed());
        confirm.toggle();
        assert!(confirm.confirmed());
        confirm.toggle();
        assert_eq!(confirm.selected, ConfirmChoice::Cancel);

        let mut usage = UsageDialog::new();
        usage.begin_refresh(1);
        assert!(usage.loading());
        assert!(!usage.finish(2, Ok(())));
        assert!(usage.loading());
        assert!(usage.finish(1, Err("boom".into())));
        assert!(!usage.loading());
        assert_eq!(usage.error.as_deref(), Some("boom"));
        usage.begin_refresh(2);
        assert!(usage.finish(2, Ok(())));
        assert!(!usage.loading());
        assert!(usage.error.is_none());
    }
}
