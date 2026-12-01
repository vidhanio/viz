//! Pure timeline derivations and client-side timeline UI state: tool action
//! classification, activity burst folding, per-thread fold memory,
//! scroll state, and path formatting.

use std::collections::{HashMap, HashSet};

use viz_client::protocol::{EntryId, FileRoot, ThreadId};

use super::{Model, state::SessionId};

/// Correlates an inline media slot or the open overlay.
#[derive(Debug, Clone, Copy)]
pub enum AttachmentRead {
    Inline(super::Ticket),
    Preview(crate::model::Ticket),
}

/// Active file or attachment preview overlay state.
#[derive(Debug, Clone)]
pub struct FilePreview {
    /// Monotonic request serial used to ignore stale responses.
    pub request: crate::model::Ticket,
    /// Display path or attachment filename.
    pub path: String,
    /// Optional 1-based inclusive line range (`start..=end`) highlighted and
    /// scrolled into view.
    pub lines: Option<(usize, usize)>,
    /// Workspace source for paging and file actions.
    pub source: Option<PreviewFile>,
    /// Loaded content or pending/error status.
    pub body: FilePreviewBody,
}

/// File location and connection that supplied the preview.
#[derive(Debug, Clone)]
pub struct PreviewFile {
    pub root: Option<FileRoot>,
    pub session: SessionId,
    pub local: bool,
}

/// A bounded set of highlighted lines and the virtual document extent.
#[derive(Debug, Clone)]
pub struct PreviewLines {
    pub start: usize,
    pub rows: Vec<PreviewLine>,
    pub count: usize,
    pub pending: bool,
    pub visible_while_pending: Option<std::ops::Range<usize>>,
}

/// Text and syntax spans for one line of the loaded window.
#[derive(Debug, Clone)]
pub struct PreviewLine {
    pub text: String,
    pub highlights: Vec<rune_kit::syntax::Highlight>,
}

impl PreviewLines {
    /// Tokenizes a received window and assigns theme-independent spans to
    /// lines.
    pub fn new(path: &str, text: &str, start: usize, count: usize) -> Self {
        let language = rune_kit::syntax::lang_for_path(path);
        let highlights = rune_kit::syntax::builtin(language, text);
        let mut highlights = highlights.iter().peekable();
        let mut offset = 0;
        let rows = text
            .split_terminator('\n')
            .map(|line| {
                let start = offset;
                offset += line.len() + 1;
                let text = line.strip_suffix('\r').unwrap_or(line);
                let end = start + text.len();
                let mut spans = Vec::new();
                while let Some((range, paint)) = highlights.peek() {
                    if range.start >= end {
                        break;
                    }
                    let low = range.start.max(start);
                    let high = range.end.min(end);
                    if low < high {
                        spans.push((low - start..high - start, *paint));
                    }
                    if range.end > end {
                        break;
                    }
                    highlights.next();
                }
                PreviewLine {
                    text: text.to_owned(),
                    highlights: spans,
                }
            })
            .collect();
        Self {
            start,
            rows,
            count,
            pending: false,
            visible_while_pending: None,
        }
    }

    /// Start of the next window needed to cover the visible rows.
    pub const fn next_start(&self, visible: &std::ops::Range<usize>) -> Option<usize> {
        let end = self.start + self.rows.len();
        if visible.start < self.start {
            Some(visible.start.saturating_sub(96))
        } else if visible.end > end && end < self.count {
            Some(if visible.start > self.start {
                visible.start
            } else {
                end
            })
        } else {
            None
        }
    }
}

/// Content state of [`FilePreview`].
#[derive(Debug, Clone)]
pub enum FilePreviewBody {
    /// Waiting for `files.read` or a content-channel download.
    Loading,
    /// UTF-8 text or source code.
    Text { lines: PreviewLines, size: u64 },
    /// Raster or vector image decoded into `ShellWidgets::preview_image`.
    Image { size: u64 },
    /// Full tool output or prompt parsed into ANSI-stripped display chunks.
    EntryText {
        text: String,
        chunks: Vec<crate::timeline::ansi::AnsiChunk>,
    },
    /// Non-text binary file preview summary.
    Binary { mime: String, size: u64 },
    /// Error reading or decoding the file.
    Error(String),
}

impl FilePreviewBody {
    /// Parses ANSI escapes continuously and splits into UTF-8-safe display
    /// chunks so escape sequences are never cut across virtual row boundaries.
    pub fn entry_text(text: String) -> Self {
        let chunks = crate::timeline::ansi::parse_ansi_chunks(&text, 2_048);
        Self::EntryText { text, chunks }
    }
}

/// User action waiting for a full entry download.
#[derive(Debug, Clone, Copy)]
pub enum EntryAction {
    CopyPrompt,
    EditPrompt,
    Preview(crate::model::Ticket),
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
    /// Open file or attachment preview overlay, if any.
    pub file_preview: Option<FilePreview>,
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

pub use viz_client::present::{ToolAction, plural, split_path};

/// Strips the open thread's working directory prefix from `path` when inside
/// it.
#[must_use]
pub fn relative_path<'a>(model: &Model, path: &'a str) -> &'a str {
    let cwd = model.thread_state().map(|state| state.cwd.as_str());
    viz_client::present::relative_path(path, cwd)
}

/// First non-empty trimmed line of `text`.
#[must_use]
pub fn first_non_empty_line(text: &str) -> Option<&str> {
    text.lines().map(str::trim).find(|line| !line.is_empty())
}
