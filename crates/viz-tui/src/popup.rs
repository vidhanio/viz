//! Pure inline completion popup state for slash commands and `@` mentions.

use std::ops::Range;

use viz_app::{
    EnvId, FleetState, ThreadKey,
    commands::{SlashSuggestion, suggest_commands},
    completion::{
        MentionItem, MentionSources, MentionToken, accept_mention, mention_token, rank_mentions,
    },
    protocol::{FileEntry, SlashCommand},
};

use crate::{effect::Effect, pickers::effective_harness};

/// Maximum number of ranked `@` mention rows shown in the inline popup.
pub const MENTION_LIMIT: usize = 12;

/// Identity of the completion prefix a popup was rendered for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PopupKey {
    Slash(String),
    Mention { range: Range<usize>, query: String },
}

/// Slash-command completion rows and selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashPopup {
    items: Vec<SlashSuggestion>,
    selected: usize,
}

impl SlashPopup {
    pub const fn new(items: Vec<SlashSuggestion>) -> Self {
        Self { items, selected: 0 }
    }

    pub(crate) fn items(&self) -> &[SlashSuggestion] {
        &self.items
    }

    pub(crate) const fn selected(&self) -> usize {
        self.selected
    }

    pub(crate) fn selected_item(&self) -> Option<&SlashSuggestion> {
        self.items.get(self.selected)
    }

    pub(crate) const fn move_selection(&mut self, forward: bool) {
        self.selected = step_selection(self.selected, self.items.len(), forward);
    }

    pub(crate) fn replace(&mut self, items: Vec<SlashSuggestion>) {
        self.items = items;
        self.selected = self.selected.min(self.items.len().saturating_sub(1));
    }

    pub(crate) fn key(text: &str) -> PopupKey {
        PopupKey::Slash(text.to_owned())
    }
}

/// `@` mention completion rows, current token, and file-browse request state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MentionPopup {
    range: Range<usize>,
    query: String,
    root: String,
    env: EnvId,
    request_id: u64,
    files: Vec<FileEntry>,
    items: Vec<MentionItem>,
    selected: usize,
}

impl MentionPopup {
    pub(crate) fn new(
        env: EnvId,
        root: String,
        request_id: u64,
        token: &MentionToken<'_>,
        fleet: &FleetState,
    ) -> Self {
        let mut popup = Self {
            range: token.range.clone(),
            query: token.query.to_owned(),
            root,
            env,
            request_id,
            files: Vec::new(),
            items: Vec::new(),
            selected: 0,
        };
        popup.rebuild(fleet);
        popup
    }

    pub(crate) fn query(&self) -> &str {
        &self.query
    }

    pub(crate) fn root(&self) -> &str {
        &self.root
    }

    pub(crate) const fn env(&self) -> &EnvId {
        &self.env
    }

    pub(crate) const fn request_id(&self) -> u64 {
        self.request_id
    }

    pub(crate) fn items(&self) -> &[MentionItem] {
        &self.items
    }

    pub(crate) const fn selected(&self) -> usize {
        self.selected
    }

    pub(crate) fn selected_item(&self) -> Option<&MentionItem> {
        self.items.get(self.selected)
    }

    pub(crate) const fn move_selection(&mut self, forward: bool) {
        self.selected = step_selection(self.selected, self.items.len(), forward);
    }

    /// Re-ranks cached files and workspace sources against the current query.
    pub(crate) fn rebuild(&mut self, fleet: &FleetState) {
        let Some(workspace) = fleet.env(&self.env).map(|env| &env.workspace) else {
            self.items.clear();
            self.selected = 0;
            return;
        };
        let sources = MentionSources {
            files: &self.files,
            threads: workspace.threads(),
            bots: workspace.bots(),
            harnesses: workspace.harnesses(),
        };
        self.items = rank_mentions(&self.query, &sources, MENTION_LIMIT);
        self.selected = self.selected.min(self.items.len().saturating_sub(1));
    }

    /// Installs a matching file browse result and re-ranks every source.
    pub(crate) fn set_files(&mut self, files: Vec<FileEntry>, fleet: &FleetState) {
        self.files = files;
        self.rebuild(fleet);
    }

    /// Replaces only this mention token in `text`.
    pub(crate) fn accept(&self, text: &str) -> Option<(String, usize)> {
        let item = self.selected_item()?;
        let token = MentionToken {
            range: self.range.clone(),
            query: &self.query,
        };
        accept_mention(text, &token, item)
    }

    pub(crate) fn key(&self) -> PopupKey {
        PopupKey::Mention {
            range: self.range.clone(),
            query: self.query.clone(),
        }
    }
}

/// Active inline completion popup above the composer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InlinePopup {
    Slash(SlashPopup),
    Mention(MentionPopup),
}

impl InlinePopup {
    pub(crate) const fn move_selection(&mut self, forward: bool) {
        match self {
            Self::Slash(popup) => popup.move_selection(forward),
            Self::Mention(popup) => popup.move_selection(forward),
        }
    }

    pub(crate) fn key(&self, text: &str) -> PopupKey {
        match self {
            Self::Slash(_) => SlashPopup::key(text),
            Self::Mention(popup) => popup.key(),
        }
    }
}

/// One popup update performed by the reducer.
#[derive(Debug, Default)]
pub struct PopupSync {
    pub(crate) effects: Vec<Effect>,
}

/// Recomputes the active popup from composer text, caret, and fleet state.
#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "popup synchronization takes current UI, fleet, identity, and dismissal state explicitly"
)]
pub fn sync_popup(
    current: Option<InlinePopup>,
    dismissed: Option<&PopupKey>,
    text: &str,
    caret: usize,
    fleet: &FleetState,
    active: Option<&ThreadKey>,
    env: &EnvId,
    default_cwd: &str,
    commands: &[SlashCommand],
    next_request_id: &mut u64,
) -> (Option<InlinePopup>, PopupSync) {
    let mut sync = PopupSync::default();
    if let Some(items) = suggest_commands(text, commands)
        && !items.is_empty()
    {
        let key = PopupKey::Slash(text.to_owned());
        if dismissed == Some(&key) {
            return (None, sync);
        }
        let mut slash = match current {
            Some(InlinePopup::Slash(slash)) => slash,
            _ => SlashPopup::new(Vec::new()),
        };
        slash.replace(items);
        return (Some(InlinePopup::Slash(slash)), sync);
    }
    let Some(token) = mention_token(text, caret) else {
        return (None, sync);
    };
    let key = PopupKey::Mention {
        range: token.range.clone(),
        query: token.query.to_owned(),
    };
    if dismissed == Some(&key) {
        return (None, sync);
    }
    let env = active.map_or_else(|| env.clone(), |key| key.env.clone());
    let root = active
        .and_then(|key| {
            fleet
                .thread(key)
                .map(|view| view.detail().summary.cwd.clone())
                .or_else(|| fleet.summary(key).map(|summary| summary.cwd.clone()))
        })
        .unwrap_or_else(|| {
            if fleet.env(&env).is_some_and(|state| state.local) {
                default_cwd.to_owned()
            } else {
                String::new()
            }
        });
    let mut popup = match current {
        Some(InlinePopup::Mention(popup))
            if popup.key() == key && popup.root == root && popup.env == env =>
        {
            popup
        }
        _ => {
            *next_request_id = next_request_id.saturating_add(1);
            let request_id = *next_request_id;
            let popup = MentionPopup::new(env, root, request_id, &token, fleet);
            if !popup.root.is_empty() {
                sync.effects.push(Effect::BrowseFiles {
                    env: popup.env.clone(),
                    root: popup.root.clone(),
                    query: popup.query.clone(),
                    request_id,
                });
            }
            return (Some(InlinePopup::Mention(popup)), sync);
        }
    };
    popup.rebuild(fleet);
    (Some(InlinePopup::Mention(popup)), sync)
}

/// Slash commands advertised by the active thread's harness (or the pending
/// new-thread harness), using the same effective harness fallback as pickers.
#[must_use]
pub fn harness_commands(
    fleet: &FleetState,
    active: Option<&ThreadKey>,
    env: &EnvId,
    new_harness: Option<&str>,
) -> Vec<SlashCommand> {
    let Some(workspace) = fleet.env(env).map(|state| &state.workspace) else {
        return Vec::new();
    };
    if let Some(key) = active
        && let Some(view) = fleet.thread(key)
        && !view.detail().commands.is_empty()
    {
        return view.detail().commands.clone();
    }
    let selected = active.map_or_else(
        || new_harness.map(str::to_owned),
        |key| {
            fleet
                .thread(key)
                .and_then(|view| view.detail().summary.harness.clone())
                .or_else(|| {
                    fleet
                        .summary(key)
                        .and_then(|summary| summary.harness.clone())
                })
        },
    );
    let info = effective_harness(workspace.harnesses(), selected.as_deref());
    info.map_or_else(Vec::new, |harness| harness.commands.clone())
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
mod tests;
