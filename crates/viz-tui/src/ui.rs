use std::{mem, ops::Range};

use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::{
    Frame,
    buffer::Buffer,
    layout::{Constraint, Layout, Position, Rect},
    style::{Color, Modifier, Style},
    text::{Line as RatatuiLine, Span as RatatuiSpan},
    widgets::{Block, Paragraph, Widget as _},
};
use tui_textarea::CursorRenderMode;
use unicode_segmentation::UnicodeSegmentation as _;
use viz_client::{
    ConnectionStatus, MentionItem, RepoGroup, ThreadView,
    brand::Brand,
    commands::{self, CommandId, Surface},
    mention_token,
    protocol::{
        EntryId, Question, QuestionAnswer, RequestId, SlashCommand, ThreadId, ThreadStatus,
    },
};

use crate::{
    composer::{Composer, ComposerEvent},
    images::{ImageNeed, ImagePlacement, Images},
    question::QuestionPanel,
    text::{self, Highlight, LinkHit, Span},
    theme::Theme,
    transcript::TranscriptLayout,
};
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Sidebar,
    Transcript,
    Composer,
}
#[derive(Debug, Clone, Copy)]
pub struct ViewData<'a> {
    pub groups: &'a [RepoGroup<'a>],
    pub open: Option<&'a ThreadView>,
    pub connection: Option<&'a ConnectionStatus>,
    pub loading_older: bool,
    pub question_submitting: bool,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Quit,
    OpenThread(ThreadId),
    Submit,
    Interrupt,
    RequestMention {
        thread_id: Option<ThreadId>,
        query: String,
        range: Range<usize>,
    },
    Answer {
        thread_id: ThreadId,
        request_id: RequestId,
        answer: QuestionAnswer,
    },
    Command {
        id: CommandId,
        args: String,
    },
    LoadOlder(ThreadId),
    OpenLink(String),
    Copy(String),
    EditInEditor,
    Notice(String),
}
#[derive(Debug, Clone, PartialEq, Eq)]
struct PopupItem {
    label: String,
    detail: Option<String>,
    insert: String,
}
#[derive(Debug, Clone)]
struct Popup {
    title: &'static str,
    range: Range<usize>,
    items: Vec<PopupItem>,
    selected: usize,
}
impl Popup {
    fn move_selection(&mut self, forward: bool) {
        if self.items.is_empty() {
            return;
        }
        self.selected = if forward {
            (self.selected + 1) % self.items.len()
        } else {
            self.selected.saturating_sub(1).max(if self.selected == 0 {
                self.items.len() - 1
            } else {
                self.selected - 1
            })
        };
    }
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Scroll {
    #[default]
    Follow,
    Top(usize),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Drag {
    Idle,
    Pressed {
        anchor: Range<usize>,
        link: Option<String>,
    },
    Dragging {
        anchor: Range<usize>,
    },
}
#[derive(Debug, Clone)]
struct TranscriptGeometry {
    area: Rect,
    content_x: u16,
    scroll_top: usize,
    layout: TranscriptLayout,
    links: Vec<LinkHit>,
}
#[derive(Debug, Clone)]
struct OlderAnchor {
    thread_id: ThreadId,
    entry: EntryId,
    offset: isize,
}
#[derive(Debug, Default)]
struct Geometry {
    sidebar_area: Rect,
    sidebar_hits: Vec<(Rect, ThreadId)>,
    thread_order: Vec<ThreadId>,
    sidebar_top: usize,
    sidebar_viewport: usize,
    sidebar_total: usize,
    transcript_area: Rect,
    transcript: Option<TranscriptGeometry>,
    composer_area: Rect,
    can_load_older: bool,
}
enum SidebarEntry<'a> {
    Repo {
        index: usize,
        label: &'a str,
        pinned: bool,
    },
    Thread(&'a viz_client::protocol::ThreadSummary),
}
pub struct Ui {
    theme: Theme,
    focus: Focus,
    selected_thread: Option<ThreadId>,
    composer: Composer,
    question: Option<QuestionPanel>,
    question_rect: Option<Rect>,
    popup: Option<Popup>,
    notice: Option<String>,
    scroll: Scroll,
    sidebar_scroll: Scroll,
    selection: Option<Range<usize>>,
    drag: Drag,
    selected_entry: Option<EntryId>,
    older_anchor: Option<OlderAnchor>,
    images: Images,
    harness_commands: Vec<SlashCommand>,
    geometry: Geometry,
    visible_image_needs: Vec<ImageNeed>,
    icon_slots: Vec<(Rect, Brand)>,
}
impl Ui {
    #[must_use]
    pub(crate) fn with_images(theme: Theme, images: Images) -> Self {
        Self {
            theme,
            focus: Focus::Composer,
            selected_thread: None,
            composer: Composer::new(),
            question: None,
            question_rect: None,
            popup: None,
            notice: None,
            scroll: Scroll::Follow,
            sidebar_scroll: Scroll::Follow,
            selection: None,
            drag: Drag::Idle,
            selected_entry: None,
            older_anchor: None,
            images,
            harness_commands: Vec::new(),
            geometry: Geometry::default(),
            visible_image_needs: Vec::new(),
            icon_slots: Vec::new(),
        }
    }

    #[must_use]
    pub fn composer_text(&self) -> String {
        self.composer.text()
    }

    #[must_use]
    pub const fn selected_thread(&self) -> Option<&ThreadId> {
        self.selected_thread.as_ref()
    }

    pub fn set_composer_text(&mut self, text: &str) {
        self.composer.set_text(text);
        self.popup = None;
    }

    pub fn replace_composer_keeping_caret(&mut self, text: &str) {
        self.composer.replace_text_keeping_caret(text);
        self.popup = None;
    }

    pub fn clear_composer(&mut self) {
        self.composer.clear();
        self.popup = None;
    }

    pub fn select_thread(&mut self, id: ThreadId) {
        self.selected_thread = Some(id);
        self.selection = None;
        self.drag = Drag::Idle;
        self.scroll = Scroll::Follow;
        self.sidebar_scroll = Scroll::Follow;
        self.selected_entry = None;
        self.older_anchor = None;
        self.question_rect = None;
    }

    pub fn clear_thread_selection(&mut self) {
        self.selected_thread = None;
        self.scroll = Scroll::Follow;
        self.selected_entry = None;
        self.older_anchor = None;
        self.question_rect = None;
    }

    pub fn restore_selection(&mut self, previous: Option<ThreadId>) {
        match previous {
            Some(id) => self.select_thread(id),
            None => self.clear_thread_selection(),
        }
    }

    #[must_use]
    pub fn take_evicted_image_ids(&mut self) -> Vec<u32> {
        self.images.take_evicted_ids()
    }

    pub(crate) const fn images_mut(&mut self) -> &mut Images {
        &mut self.images
    }

    #[must_use]
    pub(crate) fn visible_image_needs(&self) -> &[ImageNeed] {
        &self.visible_image_needs
    }

    pub const fn invalidate_question_visibility(&mut self) {
        self.question_rect = None;
    }

    pub fn open_question(&mut self, question: Question) {
        self.question = Some(QuestionPanel::new(question));
        self.question_rect = None;
        self.popup = None;
    }

    pub fn close_question(&mut self) {
        self.question = None;
        self.question_rect = None;
    }

    #[must_use]
    pub fn question_id(&self) -> Option<&RequestId> {
        self.question.as_ref().map(QuestionPanel::id)
    }

    pub fn show_notice(&mut self, notice: impl Into<String>) {
        self.notice = Some(notice.into());
    }

    pub fn clear_notice(&mut self) {
        self.notice = None;
    }

    pub fn set_mention_completions(
        &mut self,
        query: &str,
        range: Range<usize>,
        items: Vec<MentionItem>,
    ) {
        let text = self.composer.text();
        let caret = self.composer.caret_byte();
        let Some(token) = mention_token(&text, caret) else {
            return;
        };
        if token.query != query || token.range != range || items.is_empty() {
            if token.query == query && token.range == range {
                self.popup = None;
            }
            return;
        }
        self.popup = Some(Popup {
            title: "mentions",
            range,
            items: items
                .into_iter()
                .map(|item| {
                    let insert = item.completion_insert();
                    PopupItem {
                        label: item.label,
                        detail: item.detail,
                        insert,
                    }
                })
                .collect(),
            selected: 0,
        });
    }

    #[must_use]
    pub fn selection_text(&self) -> Option<String> {
        let range = self.selection.clone()?;
        let source = &self.geometry.transcript.as_ref()?.layout.source;
        let start = clamp_boundary(source, range.start);
        let end = clamp_boundary(source, range.end).max(start);
        Some(source[start..end].to_owned())
    }

    pub fn set_harness_commands(&mut self, commands: &[SlashCommand]) {
        if self.harness_commands.as_slice() != commands {
            self.harness_commands = commands.to_vec();
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Vec<Action> {
        if key.kind == KeyEventKind::Release {
            return Vec::new();
        }
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        if control && key.code == KeyCode::Char('q') {
            return vec![Action::Quit];
        }
        if self.question.is_some() {
            return if self.question_rect.is_some() {
                self.question_key(&key)
            } else {
                Vec::new()
            };
        }
        if control && key.code == KeyCode::Char('g') {
            self.popup = None;
            return vec![Action::EditInEditor];
        }
        if control && key.code == KeyCode::Char('c') {
            return if self.popup.take().is_some() {
                Vec::new()
            } else {
                vec![Action::Interrupt]
            };
        }
        if let Some(actions) = self.popup_key(&key) {
            return actions;
        }
        if matches!(key.code, KeyCode::Tab | KeyCode::BackTab) {
            let order = [Focus::Sidebar, Focus::Transcript, Focus::Composer];
            let index = order
                .iter()
                .position(|focus| *focus == self.focus)
                .unwrap_or(2);
            self.focus = order[(index + if key.code == KeyCode::BackTab { 2 } else { 1 }) % 3];
            return Vec::new();
        }
        match self.focus {
            Focus::Sidebar => self.sidebar_key(key),
            Focus::Transcript => self.transcript_key(key),
            Focus::Composer => self.composer_key(key),
        }
    }

    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "unrelated mouse events are ignored"
    )]
    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> Vec<Action> {
        if mouse.modifiers.contains(KeyModifiers::SHIFT) {
            return Vec::new();
        }
        if self.question.is_some() {
            if self.question_rect.is_some()
                && let Some(panel) = self.question.as_mut()
            {
                match mouse.kind {
                    MouseEventKind::ScrollUp => panel.scroll_by(-3),
                    MouseEventKind::ScrollDown => panel.scroll_by(3),
                    _ => {}
                }
            }
            return Vec::new();
        }
        if self.popup.is_some() {
            return Vec::new();
        }
        let in_sidebar = rect_contains(self.geometry.sidebar_area, mouse.column, mouse.row);
        let in_transcript = rect_contains(self.geometry.transcript_area, mouse.column, mouse.row);
        match mouse.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let delta = if mouse.kind == MouseEventKind::ScrollUp {
                    -3
                } else {
                    3
                };
                if in_sidebar {
                    self.scroll_sidebar(delta);
                } else if in_transcript {
                    return self.scroll_transcript(delta);
                }
                Vec::new()
            }
            MouseEventKind::Down(MouseButton::Left) => self.mouse_down(mouse.column, mouse.row),
            MouseEventKind::Drag(MouseButton::Left) => self.mouse_drag(mouse.column, mouse.row),
            MouseEventKind::Up(MouseButton::Left) => self.mouse_up(mouse.column, mouse.row),
            _ => Vec::new(),
        }
    }

    pub fn handle_paste(&mut self, text: &str) -> Vec<Action> {
        if self.question.is_some() {
            if self.question_rect.is_some()
                && let Some(panel) = self.question.as_mut()
            {
                let _ = panel.handle_paste(text);
            }
            return Vec::new();
        }
        match self.composer.handle_paste(text) {
            ComposerEvent::Edited => self.refresh_popup_after_edit(),
            ComposerEvent::Handled | ComposerEvent::Submit => Vec::new(),
        }
    }

    fn question_key(&mut self, key: &KeyEvent) -> Vec<Action> {
        let thread_id = self.selected_thread.clone();
        let Some(panel) = self.question.as_mut() else {
            return Vec::new();
        };
        let answer = panel.handle_key(key);
        let request_id = panel.id().clone();
        match (answer, thread_id) {
            (Some(answer), Some(thread_id)) => vec![Action::Answer {
                thread_id,
                request_id,
                answer,
            }],
            _ => Vec::new(),
        }
    }

    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "popup navigation leaves unrelated keys to the composer"
    )]
    fn popup_key(&mut self, key: &KeyEvent) -> Option<Vec<Action>> {
        self.popup.as_ref()?;
        match key.code {
            KeyCode::Up | KeyCode::BackTab => self.popup.as_mut()?.move_selection(false),
            KeyCode::Down | KeyCode::Tab => self.popup.as_mut()?.move_selection(true),
            KeyCode::Esc => self.popup = None,
            KeyCode::Enter => {
                let popup = self.popup.take()?;
                let item = popup.items.get(popup.selected)?.clone();
                let _ = self.composer.replace_byte_range(popup.range, &item.insert);
                return Some(self.refresh_popup_after_edit());
            }
            _ => return None,
        }
        Some(Vec::new())
    }

    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "sidebar navigation only handles movement, open, and escape"
    )]
    fn sidebar_key(&mut self, key: KeyEvent) -> Vec<Action> {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('d') => self.scroll_sidebar_by_page(1),
                KeyCode::Char('u') => self.scroll_sidebar_by_page(-1),
                _ => {}
            }
            return Vec::new();
        }
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => self.select_sidebar_step(1),
            KeyCode::Char('k') | KeyCode::Up => self.select_sidebar_step(-1),
            KeyCode::Char('g') => self.select_sidebar_edge(false),
            KeyCode::Char('G') => self.select_sidebar_edge(true),
            KeyCode::Char('l') | KeyCode::Right => {
                self.focus = Focus::Transcript;
                Vec::new()
            }
            KeyCode::Enter => {
                self.focus = Focus::Transcript;
                self.selected_thread
                    .clone()
                    .map_or_else(Vec::new, |id| vec![Action::OpenThread(id)])
            }
            KeyCode::Esc => {
                self.focus = Focus::Composer;
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn select_sidebar_edge(&mut self, last: bool) -> Vec<Action> {
        let order = &self.geometry.thread_order;
        let Some(id) = order
            .get(if last {
                order.len().saturating_sub(1)
            } else {
                0
            })
            .cloned()
        else {
            return Vec::new();
        };
        if self.selected_thread.as_ref() == Some(&id) {
            return Vec::new();
        }
        self.select_thread(id.clone());
        vec![Action::OpenThread(id)]
    }

    fn scroll_sidebar_by_page(&mut self, direction: isize) {
        let step = isize::try_from(self.geometry.sidebar_viewport / 2)
            .unwrap_or(1)
            .max(1);
        self.scroll_sidebar(direction * step);
    }

    fn select_sidebar_step(&mut self, delta: isize) -> Vec<Action> {
        let order = &self.geometry.thread_order;
        if order.is_empty() {
            return Vec::new();
        }
        let current = self
            .selected_thread
            .as_ref()
            .and_then(|selected| order.iter().position(|id| id == selected));
        let next = current.map_or(if delta > 0 { 0 } else { order.len() - 1 }, |index| {
            let signed = isize::try_from(index)
                .unwrap_or(isize::MAX)
                .saturating_add(delta);
            usize::try_from(signed).unwrap_or(0).min(order.len() - 1)
        });
        let Some(id) = order.get(next).cloned() else {
            return Vec::new();
        };
        if self.selected_thread.as_ref() == Some(&id) {
            return Vec::new();
        }
        self.select_thread(id.clone());
        vec![Action::OpenThread(id)]
    }

    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "transcript scrolling handles only its navigation keys"
    )]
    fn transcript_key(&mut self, key: KeyEvent) -> Vec<Action> {
        let page = self.page();
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            let half = (page / 2).max(1);
            return match key.code {
                KeyCode::Char('d') => self.scroll_transcript(half),
                KeyCode::Char('u') => self.scroll_transcript(-half),
                _ => Vec::new(),
            };
        }
        match key.code {
            KeyCode::Char('h') | KeyCode::Left => {
                self.focus = Focus::Sidebar;
                Vec::new()
            }
            KeyCode::Char('l') | KeyCode::Right | KeyCode::Esc => {
                self.focus = Focus::Composer;
                Vec::new()
            }
            KeyCode::Char('j') | KeyCode::Down => {
                self.select_entry_step(1);
                Vec::new()
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.select_entry_step(-1);
                Vec::new()
            }
            KeyCode::PageDown => self.scroll_transcript(page),
            KeyCode::PageUp => self.scroll_transcript(-page),
            KeyCode::Char('r') => {
                self.images.clear_failed();
                Vec::new()
            }
            KeyCode::Char('g') => {
                if self
                    .geometry
                    .transcript
                    .as_ref()
                    .is_some_and(|geometry| geometry.scroll_top == 0)
                    && self.geometry.can_load_older
                    && let Some(thread_id) = self.selected_thread.clone()
                {
                    self.capture_older_anchor_at(0);
                    return vec![Action::LoadOlder(thread_id)];
                }
                self.older_anchor = None;
                self.scroll = Scroll::Top(0);
                Vec::new()
            }
            KeyCode::Char('G') => {
                self.older_anchor = None;
                self.scroll = Scroll::Follow;
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn page(&self) -> isize {
        self.geometry.transcript.as_ref().map_or(1, |geometry| {
            isize::try_from(usize::from(geometry.area.height.saturating_sub(1).max(1)))
                .unwrap_or(isize::MAX)
        })
    }

    fn scroll_transcript(&mut self, delta: isize) -> Vec<Action> {
        let Some(geometry) = self.geometry.transcript.as_ref() else {
            return Vec::new();
        };
        let max_top = geometry
            .layout
            .rows
            .len()
            .saturating_sub(usize::from(geometry.area.height.max(1)));
        let current = match self.scroll {
            Scroll::Follow => max_top,
            Scroll::Top(position) => position.min(max_top),
        };
        let next = advance(current, max_top, delta);
        let moved = next != current;
        self.scroll = if next >= max_top {
            Scroll::Follow
        } else {
            Scroll::Top(next)
        };
        if delta < 0
            && next == 0
            && self.geometry.can_load_older
            && let Some(thread_id) = self.selected_thread.clone()
        {
            self.capture_older_anchor_at(next);
            return vec![Action::LoadOlder(thread_id)];
        }
        if moved {
            self.older_anchor = None;
        }
        Vec::new()
    }

    fn select_entry_step(&mut self, delta: isize) {
        let entries = match &self.geometry.transcript {
            Some(geometry) => geometry.layout.entries(),
            None => return,
        };
        if entries.is_empty() {
            return;
        }
        let current = self
            .selected_entry
            .as_ref()
            .and_then(|selected| entries.iter().position(|entry| entry == selected));
        let next = match (current, delta.signum()) {
            (Some(index), 1) => (index + 1).min(entries.len() - 1),
            (Some(index), -1) => index.saturating_sub(1),
            (None, 1) => 0,
            (None, -1) => entries.len() - 1,
            _ => 0,
        };
        if let Some(entry) = entries.get(next).cloned() {
            self.ensure_entry_visible(&entry);
            self.selected_entry = Some(entry);
        }
    }

    fn ensure_entry_visible(&mut self, entry: &EntryId) {
        let Some(geometry) = self.geometry.transcript.as_ref() else {
            return;
        };
        let Some(row) = geometry.layout.first_row_of(entry) else {
            return;
        };
        let height = usize::from(geometry.area.height.max(1));
        let top = geometry.scroll_top;
        if row < top {
            self.older_anchor = None;
            self.scroll = Scroll::Top(row);
        } else if row >= top + height {
            self.older_anchor = None;
            self.scroll = Scroll::Top(row.saturating_sub(height.saturating_sub(1)));
        }
    }

    fn capture_older_anchor_at(&mut self, top: usize) {
        let Some(thread_id) = self.selected_thread.clone() else {
            return;
        };
        let Some(geometry) = self.geometry.transcript.as_ref() else {
            return;
        };
        let Some(entry) = geometry
            .layout
            .rows
            .iter()
            .skip(top)
            .find_map(|row| row.entry.clone())
        else {
            return;
        };
        let Some(first) = geometry.layout.first_row_of(&entry) else {
            return;
        };
        self.older_anchor = Some(OlderAnchor {
            thread_id,
            entry,
            offset: isize::try_from(top).unwrap_or(isize::MAX)
                - isize::try_from(first).unwrap_or(isize::MAX),
        });
    }

    fn scroll_sidebar(&mut self, delta: isize) {
        let geometry = &self.geometry;
        if geometry.sidebar_viewport == 0 || geometry.sidebar_total == 0 {
            return;
        }
        let max_top = geometry
            .sidebar_total
            .saturating_sub(geometry.sidebar_viewport);
        let current = match self.sidebar_scroll {
            Scroll::Top(position) => position.min(max_top),
            Scroll::Follow => geometry.sidebar_top.min(max_top),
        };
        self.sidebar_scroll = Scroll::Top(advance(current, max_top, delta));
    }

    fn composer_key(&mut self, key: KeyEvent) -> Vec<Action> {
        match self.composer.handle_key(key) {
            ComposerEvent::Handled => Vec::new(),
            ComposerEvent::Edited => self.refresh_popup_after_edit(),
            ComposerEvent::Submit => self.submit(),
        }
    }

    fn submit(&mut self) -> Vec<Action> {
        let text = self.composer.text();
        if text.trim().is_empty() {
            return Vec::new();
        }
        if let Some(parsed) = commands::parse(&text, Surface::TuiSlash) {
            self.popup = None;
            return vec![Action::Command {
                id: parsed.command,
                args: parsed.args.to_owned(),
            }];
        }
        if let Some(name) = text
            .strip_prefix('/')
            .and_then(|rest| rest.split_whitespace().next())
            && let Some(spec) = commands::known(name)
        {
            return vec![Action::Notice(format!(
                "/{} is not available in the TUI yet",
                spec.slash.unwrap_or(name)
            ))];
        }
        self.popup = None;
        vec![Action::Submit]
    }

    fn refresh_popup_after_edit(&mut self) -> Vec<Action> {
        let text = self.composer.text();
        let caret = self.composer.caret_byte();
        if let Some((range, prefix)) = slash_token(&text, caret) {
            let items: Vec<PopupItem> =
                commands::slash_suggestions(Surface::TuiSlash, &prefix, &self.harness_commands)
                    .into_iter()
                    .map(|suggestion| PopupItem {
                        label: suggestion.label,
                        detail: suggestion.detail,
                        insert: suggestion.insert,
                    })
                    .collect();
            self.popup = (!items.is_empty()).then_some(Popup {
                title: "commands",
                range,
                items,
                selected: 0,
            });
            return Vec::new();
        }
        if let Some(token) = mention_token(&text, caret) {
            let (query, range) = (token.query.to_owned(), token.range);
            let same = self
                .popup
                .as_ref()
                .is_some_and(|popup| popup.title == "mentions" && popup.range == range);
            if !same {
                self.popup = None;
            }
            return vec![Action::RequestMention {
                thread_id: self.selected_thread.clone(),
                query,
                range,
            }];
        }
        self.popup = None;
        Vec::new()
    }

    fn mouse_down(&mut self, column: u16, row: u16) -> Vec<Action> {
        self.drag = Drag::Idle;
        if let Some((_, id)) = self
            .geometry
            .sidebar_hits
            .iter()
            .find(|(rect, _)| rect_contains(*rect, column, row))
            .cloned()
        {
            self.focus = Focus::Sidebar;
            self.selection = None;
            if self.selected_thread.as_ref() != Some(&id) {
                self.select_thread(id.clone());
            }
            return vec![Action::OpenThread(id)];
        }
        if rect_contains(self.geometry.transcript_area, column, row) {
            self.focus = Focus::Transcript;
            self.selection = None;
            if let Some(anchor) = self.point_at(column, row, true) {
                self.drag = Drag::Pressed {
                    anchor,
                    link: self.link_at(column, row),
                };
            }
            if let Some(geometry) = self.geometry.transcript.as_ref() {
                let offset = usize::from(row.saturating_sub(geometry.area.y));
                self.selected_entry = geometry
                    .layout
                    .entry_at(geometry.scroll_top + offset)
                    .cloned();
            }
            return Vec::new();
        }
        if rect_contains(self.geometry.composer_area, column, row) {
            self.focus = Focus::Composer;
            if let Some(position) = self
                .composer
                .area()
                .cursor_at_position(Position::new(column, row))
            {
                jump_textarea(&mut self.composer, position);
            }
            self.selection = None;
        }
        Vec::new()
    }

    fn mouse_drag(&mut self, column: u16, row: u16) -> Vec<Action> {
        let anchor = match &self.drag {
            Drag::Pressed { anchor, .. } | Drag::Dragging { anchor } => anchor.clone(),
            Drag::Idle => return Vec::new(),
        };
        let Some(point) = self.point_at(column, row, false) else {
            return Vec::new();
        };
        if matches!(&self.drag, Drag::Pressed { .. }) && point == anchor {
            return Vec::new();
        }
        self.selection = (point != anchor).then(|| span_range(anchor.clone(), point));
        self.drag = Drag::Dragging { anchor };
        Vec::new()
    }

    fn mouse_up(&mut self, column: u16, row: u16) -> Vec<Action> {
        match mem::replace(&mut self.drag, Drag::Idle) {
            Drag::Idle => Vec::new(),
            Drag::Pressed { link, .. } => {
                self.selection = None;
                match (link, self.link_at(column, row)) {
                    (Some(pressed), Some(released)) if pressed == released => {
                        vec![Action::OpenLink(pressed)]
                    }
                    _ => Vec::new(),
                }
            }
            Drag::Dragging { anchor } => {
                if let Some(point) = self.point_at(column, row, false) {
                    self.selection = Some(span_range(anchor, point));
                }
                self.selection_text()
                    .filter(|text| !text.is_empty())
                    .map_or_else(Vec::new, |text| vec![Action::Copy(text)])
            }
        }
    }

    fn point_at(&self, column: u16, row: u16, strict: bool) -> Option<Range<usize>> {
        let geometry = self.geometry.transcript.as_ref()?;
        let area = geometry.area;
        if area.height == 0 || area.width == 0 || (strict && (row < area.y || row >= area.bottom()))
        {
            return None;
        }
        let offset = usize::from(
            row.clamp(area.y, area.bottom().saturating_sub(1))
                .saturating_sub(area.y),
        );
        let row = geometry.layout.rows.get(geometry.scroll_top + offset)?;
        Some(point_in_row(column.saturating_sub(geometry.content_x), row))
    }

    fn link_at(&self, column: u16, row: u16) -> Option<String> {
        self.geometry
            .transcript
            .as_ref()?
            .links
            .iter()
            .find(|hit| rect_contains(hit.area, column, row))
            .map(|hit| hit.uri.clone())
    }

    #[expect(
        clippy::too_many_lines,
        reason = "sidebar table painting stays in one deterministic pass"
    )]
    fn render_sidebar(&mut self, buf: &mut Buffer, area: Rect, data: &ViewData<'_>) {
        let theme = self.theme.clone();
        let (th, roles) = (&theme, &theme.roles);
        self.geometry.sidebar_area = area;
        self.geometry.sidebar_hits.clear();
        self.geometry.thread_order.clear();
        text::fill_bg(buf, area, roles.sidebar);
        if area.height == 0 || area.width == 0 {
            self.geometry.sidebar_top = 0;
            self.geometry.sidebar_viewport = 0;
            self.geometry.sidebar_total = 0;
            return;
        }
        let width = area.width.saturating_sub(1).max(1);
        let mut y = area.y;
        let status = match data.connection {
            Some(ConnectionStatus::Connected { hello }) => format!(" · {}", hello.environment),
            Some(ConnectionStatus::Connecting) => " · connecting".to_owned(),
            Some(ConnectionStatus::Reconnecting { .. }) => " · reconnecting".to_owned(),
            None => String::new(),
        };
        put(
            buf,
            line(area.x + 1, y, width - 1),
            format!("viz{status}"),
            th.bold(roles.accent_text),
        );
        y += 1;
        let waiting = data
            .groups
            .iter()
            .flat_map(|group| &group.threads)
            .filter(|thread| !thread.archived && thread.status == ThreadStatus::WaitingQuestion)
            .count();
        if waiting > 0 && y < area.bottom() {
            let label = if waiting == 1 {
                "! waiting for permission".to_owned()
            } else {
                format!("! {waiting} waiting for permission")
            };
            text::fill_bg(buf, line(area.x, y, width), roles.danger);
            put(buf, line(area.x, y, width), label, th.bold(roles.on_danger));
            y += 1;
        }
        let mut entries = Vec::new();
        for (index, group) in data.groups.iter().enumerate() {
            entries.push(SidebarEntry::Repo {
                index,
                label: group.label,
                pinned: group.pinned,
            });
            for thread in &group.threads {
                if !thread.archived {
                    self.geometry.thread_order.push(thread.id.clone());
                    entries.push(SidebarEntry::Thread(thread));
                }
            }
        }
        let viewport = usize::from(area.bottom().saturating_sub(y));
        let max_top = entries.len().saturating_sub(viewport);
        let selected = self.selected_thread.as_ref().and_then(|selected| {
            entries.iter().position(
                |entry| matches!(entry, SidebarEntry::Thread(thread) if &thread.id == selected),
            )
        });
        let previous = self.geometry.sidebar_top.min(max_top);
        let top = match self.sidebar_scroll {
            Scroll::Follow => match selected {
                Some(index) if index < previous => index,
                Some(index) if index >= previous + viewport => index + 1 - viewport,
                _ => previous,
            },
            Scroll::Top(offset) => offset.min(max_top),
        };
        self.geometry.sidebar_top = top;
        self.geometry.sidebar_viewport = viewport;
        self.geometry.sidebar_total = entries.len();
        for (offset, entry) in entries.iter().skip(top).take(viewport).enumerate() {
            let row_y = y + u16::try_from(offset).unwrap_or(u16::MAX);
            let row = line(area.x, row_y, width);
            match entry {
                SidebarEntry::Repo {
                    index,
                    label,
                    pinned,
                } => {
                    let label = if *pinned {
                        format!(" ★ {label}")
                    } else {
                        format!(" ▾ {label}")
                    };
                    let color = roles.project[index % roles.project.len()];
                    put(
                        buf,
                        line(area.x + 1, row_y, width - 1),
                        label,
                        th.bold(color),
                    );
                }
                SidebarEntry::Thread(thread) => {
                    let selected = self.selected_thread.as_ref() == Some(&thread.id);
                    let waiting = thread.status == ThreadStatus::WaitingQuestion;
                    let bg = if waiting {
                        Some(roles.danger)
                    } else {
                        selected.then_some(roles.selected)
                    };
                    let fg = if waiting {
                        roles.on_danger
                    } else if selected || thread.unread {
                        roles.text_strong
                    } else {
                        roles.text_secondary
                    };
                    if let Some(bg) = bg {
                        text::fill_bg(buf, row, bg);
                    }
                    let marker = if waiting {
                        '!'
                    } else if selected {
                        '▸'
                    } else if thread.status == ThreadStatus::Working {
                        '~'
                    } else if thread.status == ThreadStatus::Error {
                        '✗'
                    } else if thread.unread {
                        '•'
                    } else {
                        ' '
                    };
                    let mut style = Style::default().fg(fg);
                    if selected || thread.unread || waiting {
                        style = style.add_modifier(Modifier::BOLD);
                    }
                    draw_char(buf, area.x + 1, row_y, marker, style);
                    if width > 3 {
                        self.render_icon(buf, area.x + 2, row_y, thread.harness.as_deref(), fg);
                    }
                    let title = if thread.title.trim().is_empty() {
                        viz_client::short_thread_id(&thread.id)
                    } else {
                        thread.title.clone()
                    };
                    let title_width = width.saturating_sub(4);
                    put(
                        buf,
                        line(area.x + 4, row_y, title_width),
                        text::truncate(&title, title_width),
                        style,
                    );
                    self.geometry.sidebar_hits.push((row, thread.id.clone()));
                }
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "icon painting takes buffer origin, harness identity, and foreground color"
    )]
    fn render_icon(&mut self, buf: &mut Buffer, x: u16, y: u16, harness: Option<&str>, fg: Color) {
        let Some(harness) = harness else { return };
        match Brand::for_harness(harness) {
            Some(brand) => {
                if !self.images.is_halfblocks() {
                    self.icon_slots.push((Rect::new(x, y, 2, 1), brand));
                }
                draw_char(buf, x, y, '◆', Style::default().fg(fg));
            }
            None => draw_char(buf, x, y, '◇', Style::default().fg(fg)),
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "header composes title, harness, model, status, and paging hints"
    )]
    fn render_header(&mut self, buf: &mut Buffer, area: Rect, data: &ViewData<'_>) {
        let theme = self.theme.clone();
        let (th, roles) = (&theme, &theme.roles);
        text::fill_bg(buf, area, roles.canvas);
        if area.height == 0 || area.width == 0 {
            return;
        }
        let Some(view) = data.open else {
            put(
                buf,
                line(area.x + 1, area.y, area.width - 1),
                "no thread selected",
                th.fg(roles.faint),
            );
            return;
        };
        let summary = &view.detail().summary;
        let title = if summary.title.trim().is_empty() {
            viz_client::short_thread_id(&summary.id)
        } else {
            summary.title.clone()
        };
        let (faint, muted) = (th.fg(roles.faint), th.fg(roles.muted));
        let mut spans = vec![Span::new(title, th.bold(roles.text_strong))];
        for part in [summary.harness.as_deref(), summary.model.as_deref()]
            .into_iter()
            .flatten()
        {
            spans.push(Span::new(format!(" · {part}"), muted));
        }
        let status = match summary.status {
            ThreadStatus::Idle => ("idle", faint),
            ThreadStatus::Working => ("working", th.fg(roles.accent_text)),
            ThreadStatus::WaitingQuestion => {
                let label = if matches!(
                    view.detail().pending_question,
                    Some(Question::Permission { .. })
                ) {
                    "waiting for permission"
                } else {
                    "waiting for input"
                };
                (label, th.bold(roles.danger))
            }
            ThreadStatus::Error => ("error", th.fg(roles.danger)),
        };
        spans.push(Span::new(" · ", faint));
        spans.push(Span::new(status.0, status.1));
        if data.loading_older {
            spans.push(Span::new(" · loading older…", faint));
        } else if view.has_more_older() {
            spans.push(Span::new(" · ↑ older history", faint));
        }
        let offset = if summary.harness.is_some() { 2 } else { 0 };
        let clip = line(
            area.x + 1 + offset,
            area.y,
            area.width.saturating_sub(1 + offset),
        );
        if clip.width > 0 {
            paragraph(buf, clip, spans);
        }
        if let Some(harness) = &summary.harness {
            self.render_icon(buf, area.x + 1, area.y, Some(harness.as_str()), roles.text);
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "body layout, anchoring, selection, and image pinning stay together"
    )]
    fn render_body(&mut self, buf: &mut Buffer, body: Rect, data: &ViewData<'_>) {
        let theme = self.theme.clone();
        let (th, roles) = (&theme, &theme.roles);
        self.geometry.transcript_area = body;
        let previous = self.geometry.transcript.take();
        self.geometry.can_load_older = false;
        text::fill_bg(buf, body, roles.canvas);
        if body.height == 0 || body.width == 0 {
            return;
        }
        let content_x = body.x.saturating_add(2);
        let content_width = body.width.saturating_sub(3).max(1);
        let layout = data.open.map_or_else(TranscriptLayout::default, |view| {
            TranscriptLayout::build(view, content_width, th, &self.images)
        });
        if let Some(selection) = self.selection.clone() {
            self.selection = previous
                .as_ref()
                .and_then(|old| rebase_selection(&old.layout.source, &layout.source, selection));
        }
        let height = usize::from(body.height);
        let max_top = layout.rows.len().saturating_sub(height);
        if !data.loading_older
            && let Some(anchor) = self.older_anchor.take()
            && Some(&anchor.thread_id) == self.selected_thread.as_ref()
            && let Some(first) = layout.first_row_of(&anchor.entry)
        {
            let target = (isize::try_from(first)
                .unwrap_or(isize::MAX)
                .saturating_add(anchor.offset))
            .clamp(0, isize::try_from(max_top).unwrap_or(isize::MAX));
            let target = usize::try_from(target).unwrap_or(0);
            self.scroll = if target >= max_top {
                Scroll::Follow
            } else {
                Scroll::Top(target)
            };
        }
        let top = match self.scroll {
            Scroll::Follow => max_top,
            Scroll::Top(position) => position.min(max_top),
        };
        if layout.rows.is_empty() {
            let message = if data.groups.is_empty() {
                "No threads yet — type a prompt or /new to start one."
            } else if data.open.is_none() {
                "Select a thread from the sidebar."
            } else {
                "No messages yet."
            };
            put(
                buf,
                line(content_x, body.y, content_width),
                message,
                th.fg(roles.faint),
            );
        }
        let mut links = Vec::new();
        let highlight =
            self.selection
                .clone()
                .map_or(Highlight::None, |range| Highlight::Selection {
                    range,
                    color: roles.selected,
                });
        for (offset, row) in layout.rows.iter().skip(top).take(height).enumerate() {
            let y = body.y + u16::try_from(offset).unwrap_or(u16::MAX);
            if row
                .entry
                .as_ref()
                .is_some_and(|entry| self.selected_entry.as_ref() == Some(entry))
            {
                text::fill_bg(buf, line(body.x, y, body.width), roles.selected_subtle);
            }
            if let Some(marker) = row.marker {
                draw_char(buf, body.x, y, marker.ch, marker.style);
            }
            let clip = line(content_x, y, body.right().saturating_sub(content_x));
            if clip.width > 0 {
                text::render_line(
                    &row.line,
                    (content_x, y),
                    clip,
                    buf,
                    highlight.clone(),
                    &mut links,
                );
            }
        }
        let visible = |block: &crate::transcript::ImageBlock| {
            block.row < top + height
                && block
                    .row
                    .saturating_add(usize::from(block.size.height.max(1)))
                    > top
        };
        self.images.set_pinned(
            layout
                .images
                .iter()
                .filter(|block| visible(block))
                .map(|block| (block.source.clone(), block.size)),
        );
        self.visible_image_needs = layout
            .needs
            .iter()
            .filter(|need| need.intersects(top, height))
            .cloned()
            .collect();
        self.geometry.can_load_older =
            data.open.is_some_and(ThreadView::has_more_older) && !data.loading_older;
        self.geometry.transcript = Some(TranscriptGeometry {
            area: body,
            content_x,
            scroll_top: top,
            layout,
            links,
        });
    }

    fn render_composer(&mut self, buf: &mut Buffer, area: Rect) {
        let theme = self.theme.clone();
        let (th, roles) = (&theme, &theme.roles);
        self.geometry.composer_area = area;
        text::fill_bg(buf, area, roles.surface);
        if area.height == 0 || area.width == 0 {
            return;
        }
        let border = if self.focus == Focus::Composer {
            roles.accent
        } else {
            roles.border_control
        };
        let mut title = vec![RatatuiSpan::styled(" compose ", th.bold(roles.text_strong))];
        if let Some(notice) = &self.notice {
            title.push(RatatuiSpan::styled(
                format!(
                    " · {} ",
                    text::truncate(notice, area.width.saturating_sub(12))
                ),
                th.fg(roles.warning),
            ));
        } else {
            title.push(RatatuiSpan::styled(
                " · Ctrl+G $EDITOR ",
                th.fg(roles.muted),
            ));
        }
        let block = Block::bordered()
            .border_style(th.fg(border))
            .style(Style::default().bg(roles.surface))
            .title(RatatuiLine::from(title));
        let inner = block.inner(area);
        block.render(area, buf);
        let textarea = self.composer.area_mut();
        textarea.set_style(th.fg(roles.text).bg(roles.surface));
        textarea.set_cursor_style(if self.focus == Focus::Composer {
            th.fg(roles.canvas).bg(roles.accent)
        } else {
            th.fg(roles.faint)
        });
        textarea.set_selection_style(th.fg(roles.text).bg(roles.selected));
        textarea.set_cursor_line_style(Style::default());
        textarea.set_placeholder_style(th.fg(roles.faint));
        textarea.set_cursor_render_mode(CursorRenderMode::Cell);
        if inner.height > 0 && inner.width > 0 {
            self.composer.area().render(inner, buf);
        }
    }

    fn render_popup(&self, buf: &mut Buffer, area: Rect) -> Option<Rect> {
        let (th, roles) = (&self.theme, &self.theme.roles);
        let popup = self.popup.as_ref()?;
        if popup.items.is_empty() || area.width < 16 || area.height < 8 {
            return None;
        }
        let composer = self.geometry.composer_area;
        let visible = 8usize;
        let width = composer
            .width
            .saturating_sub(2)
            .clamp(20, 64)
            .min(area.width);
        let height = u16::try_from(popup.items.len().min(visible))
            .unwrap_or(u16::MAX)
            .saturating_add(2)
            .min(area.height);
        let rect = Rect::new(
            composer
                .x
                .saturating_add(1)
                .min(area.right().saturating_sub(width)),
            composer.y.saturating_sub(height).max(area.y),
            width,
            height,
        );
        let inner = text::draw_box(buf, rect, popup.title, th);
        let start = popup
            .selected
            .saturating_sub(visible - 1)
            .min(popup.items.len().saturating_sub(1));
        for (row, index) in (start..popup.items.len().min(start + visible)).enumerate() {
            let Some(item) = popup.items.get(index) else {
                break;
            };
            let Ok(offset) = u16::try_from(row) else {
                break;
            };
            if offset >= inner.height {
                break;
            }
            let y = inner.y + offset;
            if index == popup.selected {
                text::fill_bg(buf, line(inner.x, y, inner.width), roles.selected);
            }
            let mut spans = vec![Span::new(item.label.clone(), th.bold(roles.text_strong))];
            if let Some(detail) = &item.detail {
                spans.push(Span::new(format!("  {detail}"), th.fg(roles.muted)));
            }
            paragraph(
                buf,
                line(inner.x + 1, y, inner.width.saturating_sub(1)),
                spans,
            );
        }
        Some(rect)
    }

    fn render_question(
        &mut self,
        buf: &mut Buffer,
        area: Rect,
        data: &ViewData<'_>,
    ) -> Option<Rect> {
        let tool = data.open.and_then(|view| {
            let question = view.detail().pending_question.as_ref()?;
            view.permission_tool(question)
        });
        let rendered =
            self.question
                .as_mut()?
                .render(buf, area, &self.theme, tool, data.question_submitting);
        self.question_rect = rendered;
        rendered
    }

    #[expect(
        clippy::too_many_lines,
        reason = "frame composition lays out sidebar, transcript, composer, and overlays"
    )]
    pub fn render(&mut self, frame: &mut Frame<'_>, data: &ViewData<'_>) {
        let area = frame.area();
        let buf = frame.buffer_mut();
        self.icon_slots.clear();
        self.visible_image_needs.clear();
        self.question_rect = None;
        text::fill_bg(buf, area, self.theme.roles.canvas);
        let narrow = area.width < 64;
        let sidebar_width = if narrow {
            area.width
        } else {
            (area.width / 4)
                .clamp(22, 30)
                .min(area.width.saturating_sub(24))
        };
        let column_width = if narrow {
            area.width
        } else {
            area.width.saturating_sub(sidebar_width)
        };
        let measured = self
            .composer
            .area_mut()
            .measure(column_width.saturating_sub(2).max(1));
        let composer_height = measured
            .preferred_rows
            .saturating_add(2)
            .clamp(3, area.height.saturating_sub(4).clamp(3, 10))
            .min(area.height);
        let sidebar_height = if narrow {
            (area.height / 4).clamp(3, 6).min(
                area.height
                    .saturating_sub(composer_height.saturating_add(3)),
            )
        } else {
            area.height
        };
        let [sidebar_area, transcript_full, composer_area] = if narrow {
            let [sidebar, transcript, composer] = Layout::vertical([
                Constraint::Length(sidebar_height),
                Constraint::Min(0),
                Constraint::Length(composer_height),
            ])
            .areas(area);
            [sidebar, transcript, composer]
        } else {
            let [sidebar, right] =
                Layout::horizontal([Constraint::Length(sidebar_width), Constraint::Min(0)])
                    .areas(area);
            let [transcript, composer] =
                Layout::vertical([Constraint::Min(0), Constraint::Length(composer_height)])
                    .areas(right);
            [sidebar, transcript, composer]
        };
        self.render_sidebar(buf, sidebar_area, data);
        if !narrow && sidebar_area.width > 1 {
            let x = sidebar_area.right() - 1;
            for y in sidebar_area.y..sidebar_area.bottom() {
                draw_char(buf, x, y, '│', self.theme.fg(self.theme.roles.hairline));
            }
        }
        let header_height = u16::from(transcript_full.height > 0);
        let [header_area, body_area] =
            Layout::vertical([Constraint::Length(header_height), Constraint::Min(0)])
                .areas(transcript_full);
        self.render_header(buf, header_area, data);
        self.render_body(buf, body_area, data);
        self.render_composer(buf, composer_area);
        let popup = self.render_popup(buf, area);
        let question = self.render_question(buf, area, data);
        let blockers: Vec<Rect> = popup.into_iter().chain(question).collect();
        for (rect, brand) in mem::take(&mut self.icon_slots) {
            if !blockers.iter().any(|blocker| blocker.intersects(rect)) {
                let _ = self.images.render_icon(buf, rect, Some(brand));
            }
        }
        self.render_images(buf, &blockers);
    }

    fn render_images(&mut self, buf: &mut Buffer, blockers: &[Rect]) {
        let Self {
            images, geometry, ..
        } = self;
        let Some(transcript) = geometry.transcript.as_ref() else {
            return;
        };
        let (body, top) = (transcript.area, transcript.scroll_top);
        let bottom = top + usize::from(body.height);
        for block in &transcript.layout.images {
            let end = block
                .row
                .saturating_add(usize::from(block.size.height.max(1)));
            let (start, end) = (block.row.max(top), end.min(bottom));
            if start >= end {
                continue;
            }
            let (Ok(offset), Ok(height)) = (u16::try_from(start - top), u16::try_from(end - start))
            else {
                continue;
            };
            let width = block
                .size
                .width
                .min(body.right().saturating_sub(transcript.content_x))
                .max(1);
            let target = Rect::new(transcript.content_x, body.y + offset, width, height);
            if blockers.iter().any(|blocker| blocker.intersects(target)) {
                continue;
            }
            images.render_transcript(
                &ImagePlacement {
                    clip: body,
                    content_x: transcript.content_x,
                    source: &block.source,
                    size: block.size,
                    row: block.row,
                    scroll_top: top,
                },
                buf,
            );
        }
    }
}
fn advance(current: usize, max: usize, delta: isize) -> usize {
    if delta >= 0 {
        current.saturating_add(delta.unsigned_abs()).min(max)
    } else {
        current.saturating_sub(delta.unsigned_abs())
    }
}
const fn line(x: u16, y: u16, width: u16) -> Rect {
    Rect::new(x, y, width, 1)
}
fn paragraph(buf: &mut Buffer, area: Rect, spans: Vec<Span>) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let line = RatatuiLine::from(
        spans
            .into_iter()
            .map(|span| RatatuiSpan::styled(text::sanitize_line(&span.text), span.style))
            .collect::<Vec<_>>(),
    );
    Paragraph::new(line).render(area, buf);
}
fn put(buf: &mut Buffer, area: Rect, text: impl Into<String>, style: Style) {
    paragraph(buf, area, vec![Span::new(text, style)]);
}
fn draw_char(buf: &mut Buffer, x: u16, y: u16, ch: char, style: Style) {
    if let Some(cell) = buf.cell_mut((x, y)) {
        cell.set_char(ch);
        cell.set_style(style);
    }
}
const fn rect_contains(rect: Rect, column: u16, row: u16) -> bool {
    column >= rect.x && column < rect.right() && row >= rect.y && row < rect.bottom()
}
fn rebase_selection(old: &str, new: &str, range: Range<usize>) -> Option<Range<usize>> {
    let end = clamp_boundary(old, range.end);
    let start = clamp_boundary(old, range.start).min(end);
    if old == new || new.starts_with(old) {
        Some(start..end)
    } else {
        let shift = new.strip_suffix(old)?.len();
        Some(start + shift..end + shift)
    }
}
fn span_range(first: Range<usize>, second: Range<usize>) -> Range<usize> {
    first.start.min(second.start)..first.end.max(second.end)
}
fn clamp_boundary(source: &str, index: usize) -> usize {
    let mut index = index.min(source.len());
    while index > 0 && !source.is_char_boundary(index) {
        index -= 1;
    }
    index
}
fn point_in_row(target: u16, row: &crate::transcript::Row) -> Range<usize> {
    let mut cell = 0u16;
    let mut offset = 0usize;
    for span in &row.line.spans {
        for (local, grapheme) in span.text.grapheme_indices(true) {
            let Ok(width) = u16::try_from(unicode_width::UnicodeWidthStr::width(grapheme)) else {
                continue;
            };
            if width == 0 {
                continue;
            }
            if target < cell.saturating_add(width) {
                let start = row.line.source.start + offset + local;
                return start..start + grapheme.len();
            }
            cell = cell.saturating_add(width);
        }
        offset += span.text.len();
    }
    row.line.source.end..row.line.source.end
}
fn jump_textarea(composer: &mut Composer, position: (usize, usize)) {
    composer
        .area_mut()
        .move_cursor(tui_textarea::CursorMove::Jump(
            u16::try_from(position.0).unwrap_or(u16::MAX),
            u16::try_from(position.1).unwrap_or(u16::MAX),
        ));
}
pub fn put_line(buf: &mut Buffer, area: Rect, text: impl Into<String>, style: Style) {
    put(buf, area, text, style);
}
fn slash_token(text: &str, caret: usize) -> Option<(Range<usize>, String)> {
    if !text.starts_with('/') || caret == 0 || caret > text.len() {
        return None;
    }
    let end = text.find(char::is_whitespace).unwrap_or(text.len());
    (caret <= end).then(|| (0..end, text[1..caret].to_ascii_lowercase()))
}
