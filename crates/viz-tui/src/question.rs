//! Pending ACP question UI: permission prompts and a compact field form.
use std::ops::Range;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{buffer::Buffer, layout::Rect};
use viz_client::{
    protocol::{
        PermissionChoice, PermissionKind, Question, QuestionAnswer, QuestionField,
        QuestionFieldKind, RequestId, ToolCall,
    },
    question::FormValues,
};

use crate::{
    text::{self, Block, Highlight, Line, Span, WrapMode},
    theme::Theme,
};
const DIFF_PREVIEW_LINES: usize = 24;
#[derive(Debug, Clone)]
pub struct QuestionPanel {
    question: Question,
    fields: FormValues,
    focused: usize,
    selected_option: Option<usize>,
    scroll: usize,
    page: usize,
    error: Option<String>,
    safe: bool,
    follow_focus: bool,
}
impl QuestionPanel {
    #[must_use]
    pub fn new(question: Question) -> Self {
        let fields = match &question {
            Question::Form { fields, .. } => FormValues::new(fields),
            Question::Permission { .. } => FormValues::new(&[]),
        };
        Self {
            question,
            fields,
            focused: 0,
            selected_option: None,
            scroll: 0,
            page: 10,
            error: None,
            safe: false,
            follow_focus: true,
        }
    }

    #[must_use]
    pub const fn id(&self) -> &RequestId {
        self.question.id()
    }

    pub fn handle_key(&mut self, key: &KeyEvent) -> Option<QuestionAnswer> {
        if !self.safe {
            return (is_ctrl_c(key) || (key.code == KeyCode::Esc && key.modifiers.is_empty()))
                .then_some(QuestionAnswer::Cancel);
        }
        match &self.question {
            Question::Permission { options, .. } => {
                let options = options.clone();
                self.permission_key(key, &options)
            }
            Question::Form { fields, .. } => {
                let fields = fields.clone();
                self.form_key(key, &fields)
            }
        }
    }

    pub fn handle_paste(&mut self, text: &str) -> bool {
        if !self.safe || !matches!(self.question, Question::Form { .. }) {
            return false;
        }
        let text = text::sanitize_line(text);
        if text.is_empty() || !self.fields.append_text(self.focused, &text) {
            return false;
        }
        self.error = None;
        true
    }

    pub const fn scroll_by(&mut self, delta: isize) {
        self.scroll = self.scroll.saturating_add_signed(delta);
        self.follow_focus = false;
    }

    fn scroll_page(&mut self, up: bool) {
        let page = self.page.max(1);
        self.scroll = if up {
            self.scroll.saturating_sub(page)
        } else {
            self.scroll.saturating_add(page)
        };
        self.follow_focus = false;
    }

    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "permission shortcuts ignore unbound keys"
    )]
    fn permission_key(
        &mut self,
        key: &KeyEvent,
        options: &[PermissionChoice],
    ) -> Option<QuestionAnswer> {
        if is_ctrl_c(key) {
            return Some(QuestionAnswer::Cancel);
        }
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
        {
            return None;
        }
        if key.code == KeyCode::Esc {
            return key.modifiers.is_empty().then_some(QuestionAnswer::Cancel);
        }
        if key.modifiers.is_empty() {
            match key.code {
                KeyCode::PageUp => self.scroll_page(true),
                KeyCode::PageDown => self.scroll_page(false),
                KeyCode::Up => self.move_option(options.len(), false),
                KeyCode::Down => self.move_option(options.len(), true),
                KeyCode::Enter => {
                    return self.selected_option.and_then(|index| {
                        options.get(index).map(|option| QuestionAnswer::Permission {
                            option_id: option.id.clone(),
                        })
                    });
                }
                _ => {}
            }
        }
        let ch = plain_char(key)?;
        match ch {
            'k' => self.move_option(options.len(), false),
            'j' => self.move_option(options.len(), true),
            '1'..='9' => {
                let index = usize::try_from(ch.to_digit(10)? - 1).unwrap_or(0);
                return options.get(index).map(|option| QuestionAnswer::Permission {
                    option_id: option.id.clone(),
                });
            }
            _ => {
                let kind = match ch {
                    'y' => PermissionKind::AllowOnce,
                    'a' => PermissionKind::AllowAlways,
                    'n' => PermissionKind::RejectOnce,
                    'N' => PermissionKind::RejectAlways,
                    _ => return None,
                };
                let mut matching = options.iter().filter(|option| option.kind == kind);
                let option = matching.next()?;
                if matching.next().is_some() {
                    return None;
                }
                return Some(QuestionAnswer::Permission {
                    option_id: option.id.clone(),
                });
            }
        }
        None
    }

    fn move_option(&mut self, len: usize, forward: bool) {
        if len == 0 {
            return;
        }
        self.selected_option = Some(match (self.selected_option, forward) {
            (Some(index), true) => (index + 1).min(len - 1),
            (Some(index), false) => index.saturating_sub(1),
            (None, true) => 0,
            (None, false) => len - 1,
        });
    }

    #[expect(
        clippy::wildcard_enum_match_arm,
        clippy::too_many_lines,
        reason = "form editing covers field navigation, validation, and per-kind edits"
    )]
    fn form_key(&mut self, key: &KeyEvent, fields: &[QuestionField]) -> Option<QuestionAnswer> {
        if is_ctrl_c(key) {
            return Some(QuestionAnswer::Cancel);
        }
        if key.modifiers == KeyModifiers::CONTROL && key.code == KeyCode::Char('d') {
            return Some(QuestionAnswer::Decline);
        }
        if key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
        {
            return None;
        }
        if key.code == KeyCode::Esc {
            return key.modifiers.is_empty().then_some(QuestionAnswer::Cancel);
        }
        if key.code == KeyCode::BackTab
            && key.modifiers == KeyModifiers::SHIFT
            && !fields.is_empty()
        {
            self.focused = (self.focused + fields.len() - 1) % fields.len();
            self.follow_focus = true;
            return None;
        }
        if key.modifiers.is_empty() && !fields.is_empty() {
            match key.code {
                KeyCode::PageUp => {
                    self.scroll_page(true);
                    return None;
                }
                KeyCode::PageDown => {
                    self.scroll_page(false);
                    return None;
                }
                KeyCode::Tab | KeyCode::Down => {
                    self.focused = (self.focused + 1) % fields.len();
                    self.follow_focus = true;
                    return None;
                }
                KeyCode::BackTab | KeyCode::Up => {
                    self.focused = (self.focused + fields.len() - 1) % fields.len();
                    self.follow_focus = true;
                    return None;
                }
                _ => {}
            }
        }
        if key.modifiers.is_empty() && key.code == KeyCode::Enter {
            return match self.fields.accept() {
                Ok(values) => Some(QuestionAnswer::Accept { fields: values }),
                Err(error) => {
                    self.error = Some(error);
                    None
                }
            };
        }
        let field = fields.get(self.focused)?;
        let plain = key.modifiers.is_empty();
        let changed = match (&field.kind, key.code) {
            (QuestionFieldKind::Text { .. }, KeyCode::Char(ch)) if !ch.is_control() => {
                self.fields.append_text(self.focused, &ch.to_string())
            }
            (QuestionFieldKind::Text { .. }, KeyCode::Backspace) if plain => {
                self.fields.backspace(self.focused)
            }
            (QuestionFieldKind::Select { .. }, KeyCode::Left | KeyCode::Char('h')) if plain => {
                self.fields.choose(self.focused, false)
            }
            (QuestionFieldKind::Select { .. }, KeyCode::Right | KeyCode::Char('l' | ' '))
                if plain =>
            {
                self.fields.choose(self.focused, true)
            }
            (
                QuestionFieldKind::Boolean { .. },
                KeyCode::Left | KeyCode::Right | KeyCode::Char(' ' | 'h' | 'l'),
            ) if plain => self.fields.toggle(self.focused),
            _ => false,
        };
        if changed {
            self.error = None;
        }
        None
    }

    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        clippy::excessive_nesting,
        reason = "modal layout computes visibility and paints review and choices together"
    )]
    pub fn render(
        &mut self,
        buf: &mut Buffer,
        area: Rect,
        theme: &Theme,
        tool: Option<&ToolCall>,
        pending: bool,
    ) -> Option<Rect> {
        if area.width == 0 || area.height == 0 {
            self.safe = false;
            return None;
        }
        let width = area.width.saturating_sub(4).clamp(8, 88).min(area.width);
        let content_width = width.saturating_sub(4).max(1);
        let mut review = Block::default();
        let mut footer = Block::default();
        let mut footer_highlight = None;
        let mut field_rows: Vec<Range<usize>> = Vec::new();
        let (title, mut hints) = match &self.question {
            Question::Permission { title, options, .. } => {
                add(
                    &mut review,
                    vec![Span::new(
                        title.clone(),
                        theme.bold(theme.roles.text_strong),
                    )],
                    content_width,
                );
                if let Some(tool) = tool {
                    review.append(Block::blank(), "\n");
                    review.append(
                        crate::transcript::tool_block(
                            tool,
                            theme,
                            content_width,
                            DIFF_PREVIEW_LINES,
                        ),
                        "\n",
                    );
                }
                for (index, option) in options.iter().enumerate() {
                    let selected = self.selected_option == Some(index);
                    let key = option_shortcut(options, index);
                    let spans = vec![
                        Span::new(
                            if selected { "› " } else { "  " },
                            theme.bold(theme.roles.accent_text),
                        ),
                        Span::new(format!("{key}  "), theme.bold(theme.roles.accent_text)),
                        Span::new(
                            option.label.clone(),
                            if selected {
                                theme.bold(theme.roles.text_strong)
                            } else {
                                theme.fg(theme.roles.text)
                            },
                        ),
                    ];
                    let start = footer.lines.len();
                    add(&mut footer, spans, content_width);
                    if selected {
                        footer_highlight = Some(start..footer.lines.len());
                    }
                }
                ("permission", permission_hints(options))
            }
            Question::Form {
                message, fields, ..
            } => {
                add(
                    &mut review,
                    vec![Span::new(
                        message.clone(),
                        theme.bold(theme.roles.text_strong),
                    )],
                    content_width,
                );
                review.append(Block::blank(), "\n");
                for (index, field) in fields.iter().enumerate() {
                    let focused = index == self.focused;
                    let label_style = if focused {
                        theme.bold(theme.roles.accent_text)
                    } else {
                        theme.fg(theme.roles.text_secondary)
                    };
                    let spans = vec![
                        Span::new(if focused { "> " } else { "  " }, label_style),
                        Span::new(
                            format!(
                                "{}{}: ",
                                if field.required { "* " } else { "" },
                                field.label
                            ),
                            label_style,
                        ),
                        Span::new(self.fields.display(index), theme.fg(theme.roles.text)),
                    ];
                    let start = review.lines.len();
                    add(&mut review, spans, content_width);
                    field_rows.push(start..review.lines.len());
                }
                if let Some(error) = &self.error {
                    add(
                        &mut footer,
                        vec![Span::new(error.clone(), theme.fg(theme.roles.danger))],
                        content_width,
                    );
                }
                (
                    "question",
                    "Tab next field · Enter submit · Ctrl+D decline · Esc cancel".to_owned(),
                )
            }
        };
        if pending {
            hints.push_str(" · submitting…");
        }
        add(
            &mut footer,
            vec![Span::new(
                format!("{hints} · PgUp/PgDn scroll"),
                theme.fg(theme.roles.faint),
            )],
            content_width,
        );
        let available_inner = usize::from(area.height.saturating_sub(2));
        let gap = 1usize;
        let capacity = available_inner
            .saturating_sub(footer.lines.len())
            .saturating_sub(gap);
        let safe = width >= 12 && capacity >= 1;
        if safe {
            let max_scroll = review.lines.len().saturating_sub(capacity);
            if self.follow_focus {
                if let Some(range) = field_rows.get(self.focused) {
                    if range.start < self.scroll {
                        self.scroll = range.start.min(max_scroll);
                    } else if range.end > self.scroll + capacity {
                        self.scroll = range.end.saturating_sub(capacity).min(max_scroll);
                    }
                }
                self.follow_focus = false;
            }
            self.scroll = self.scroll.min(max_scroll);
            self.page = capacity;
        }
        self.safe = safe;
        if !safe {
            return Some(Self::render_resize(buf, area, title, theme));
        }
        let visible_review = review.lines.len().min(capacity);
        let height = u16::try_from(visible_review + footer.lines.len() + gap)
            .unwrap_or(u16::MAX)
            .saturating_add(2)
            .min(area.height);
        let rect = Rect::new(
            area.x + (area.width - width) / 2,
            area.y + (area.height - height) / 2,
            width,
            height,
        );
        let inner = text::draw_box(buf, rect, title, theme);
        let clip = Rect::new(
            inner.x + 1,
            inner.y,
            inner.width.saturating_sub(2),
            inner.height,
        );
        paint_lines(
            buf,
            clip,
            &review.lines,
            self.scroll,
            visible_review,
            0,
            None,
            theme,
        );
        paint_lines(
            buf,
            clip,
            &footer.lines,
            0,
            footer.lines.len(),
            visible_review + gap,
            footer_highlight.as_ref(),
            theme,
        );
        Some(rect)
    }

    fn render_resize(buf: &mut Buffer, area: Rect, title: &str, theme: &Theme) -> Rect {
        if area.width < 12 || area.height < 4 {
            text::fill_bg(buf, area, theme.roles.surface_raised);
            crate::ui::put_line(
                buf,
                Rect::new(area.x, area.y, area.width, 1),
                "terminal too small",
                theme.bold(theme.roles.warning),
            );
            if area.height > 1 {
                crate::ui::put_line(
                    buf,
                    Rect::new(area.x, area.y + 1, area.width, 1),
                    "resize · Esc cancel",
                    theme.fg(theme.roles.text),
                );
            }
            return area;
        }
        let width = area.width.saturating_sub(2).clamp(12, 36).min(area.width);
        let height = 4.min(area.height);
        let rect = Rect::new(
            area.x + (area.width - width) / 2,
            area.y + (area.height - height) / 2,
            width,
            height,
        );
        let inner = text::draw_box(buf, rect, title, theme);
        let lines = Block::wrap(
            &[
                Span::new("terminal too small", theme.bold(theme.roles.warning)),
                Span::new("\n", theme.fg(theme.roles.warning)),
                Span::new(
                    "resize to view choices · Esc cancel",
                    theme.fg(theme.roles.text),
                ),
            ],
            inner.width.saturating_sub(2).max(1),
            WrapMode::Prose,
        );
        let clip = Rect::new(
            inner.x + 1,
            inner.y,
            inner.width.saturating_sub(2),
            inner.height,
        );
        paint_lines(
            buf,
            clip,
            &lines.lines,
            0,
            lines.lines.len(),
            0,
            None,
            theme,
        );
        rect
    }
}
#[expect(
    clippy::too_many_arguments,
    reason = "line painting takes a viewport window, scroll origin, and highlight range"
)]
fn paint_lines(
    buf: &mut Buffer,
    clip: Rect,
    lines: &[Line],
    start: usize,
    count: usize,
    top: usize,
    highlight: Option<&Range<usize>>,
    theme: &Theme,
) {
    for offset in 0..count {
        let index = start + offset;
        let y = clip.y + u16::try_from(top + offset).unwrap_or(u16::MAX);
        let Some(line) = lines.get(index) else {
            break;
        };
        if y >= clip.bottom() {
            break;
        }
        let mut link_hits = Vec::new();
        text::render_line(
            line,
            (clip.x, y),
            Rect::new(clip.x, y, clip.width, 1),
            buf,
            if highlight.is_some_and(|range| range.contains(&index)) {
                Highlight::Bg(theme.roles.selected_subtle)
            } else {
                Highlight::None
            },
            &mut link_hits,
        );
    }
}
#[expect(
    clippy::needless_pass_by_value,
    reason = "call sites build span vectors inline"
)]
fn add(block: &mut Block, spans: Vec<Span>, width: u16) {
    block.append(Block::wrap(&spans, width, WrapMode::Prose), "\n");
}
const fn permission_key(kind: PermissionKind) -> &'static str {
    match kind {
        PermissionKind::AllowOnce => "y",
        PermissionKind::AllowAlways => "a",
        PermissionKind::RejectOnce => "n",
        PermissionKind::RejectAlways => "N",
    }
}
fn option_shortcut(options: &[PermissionChoice], index: usize) -> String {
    let Some(option) = options.get(index) else {
        return String::new();
    };
    let repeated = options
        .iter()
        .filter(|other| other.kind == option.kind)
        .count()
        > 1;
    if !repeated {
        permission_key(option.kind).to_owned()
    } else if index < 9 {
        format!("{}", index + 1)
    } else {
        "·".to_owned()
    }
}
fn permission_hints(options: &[PermissionChoice]) -> String {
    let mut parts: Vec<String> = options
        .iter()
        .enumerate()
        .map(|(index, option)| {
            format!(
                "{} {}",
                option_shortcut(options, index),
                option.label.to_ascii_lowercase()
            )
        })
        .collect();
    parts.extend([
        "↑↓ select".to_owned(),
        "Enter confirm".to_owned(),
        "Esc cancel".to_owned(),
    ]);
    parts.join(" · ")
}
fn is_ctrl_c(key: &KeyEvent) -> bool {
    key.modifiers == KeyModifiers::CONTROL && key.code == KeyCode::Char('c')
}
fn plain_char(key: &KeyEvent) -> Option<char> {
    if !key.modifiers.difference(KeyModifiers::SHIFT).is_empty() {
        return None;
    }
    let KeyCode::Char(ch) = key.code else {
        return None;
    };
    (ch.is_ascii_uppercase() || key.modifiers.is_empty()).then_some(ch)
}
