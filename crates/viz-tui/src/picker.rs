use ratatui::text::{Line, Span};
use viz_client::filter::FuzzyRanker;

use super::theme;

const VISIBLE: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TabMode {
    #[default]
    None,
    Threads,
    Models,
}

#[derive(Debug, Clone)]
pub struct Item<T> {
    pub label: String,
    pub detail: String,
    pub current: bool,
    pub value: T,
}

#[derive(Debug)]
pub struct Picker<T> {
    pub title: String,
    pub mode: TabMode,
    pub tabs: Vec<String>,
    pub active_tab: usize,
    pub items: Vec<Item<T>>,
    pub query: String,
    pub matches: Vec<usize>,
    pub selected: usize,
}

impl<T> Picker<T> {
    pub fn new(title: impl Into<String>, items: Vec<Item<T>>) -> Self {
        let selected = items.iter().position(|item| item.current).unwrap_or(0);
        let mut picker = Self {
            title: title.into(),
            mode: TabMode::None,
            tabs: Vec::new(),
            active_tab: 0,
            matches: (0..items.len()).collect(),
            items,
            query: String::new(),
            selected,
        };
        picker.selected = picker.selected.min(picker.matches.len().saturating_sub(1));
        picker
    }

    pub fn with_tabs(mut self, mode: TabMode, tabs: Vec<String>, active_tab: usize) -> Self {
        self.mode = mode;
        self.tabs = tabs;
        self.active_tab = active_tab;
        self
    }

    pub fn replace_items(&mut self, items: Vec<Item<T>>) {
        self.items = items;
        self.filter();
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn set_query(&mut self, query: String) {
        self.query = query;
        self.filter();
    }

    pub fn push(&mut self, ch: char) {
        self.query.push(ch);
        self.filter();
    }

    pub fn pop(&mut self) {
        self.query.pop();
        self.filter();
    }

    pub const fn up(&mut self) {
        self.selected = self.selected.saturating_sub(1);
    }

    pub const fn down(&mut self) {
        if self.selected + 1 < self.matches.len() {
            self.selected += 1;
        }
    }

    pub const fn page_up(&mut self) {
        self.selected = self.selected.saturating_sub(VISIBLE);
    }

    pub fn page_down(&mut self) {
        self.selected = (self.selected + VISIBLE).min(self.matches.len().saturating_sub(1));
    }

    pub fn into_selected(mut self) -> Option<T> {
        let index = *self.matches.get(self.selected)?;
        Some(self.items.swap_remove(index).value)
    }

    fn filter(&mut self) {
        let ranker = FuzzyRanker::new(&self.query, false);
        if ranker.is_empty() {
            self.matches = (0..self.items.len()).collect();
        } else {
            let mut scored: Vec<(usize, u32)> = self
                .items
                .iter()
                .enumerate()
                .filter_map(|(index, item)| {
                    let haystack = format!("{} {}", item.label, item.detail);
                    ranker.score(&haystack).map(|score| (index, score))
                })
                .collect();
            scored.sort_by(|left, right| right.1.cmp(&left.1).then(left.0.cmp(&right.0)));
            self.matches = scored.into_iter().map(|(index, _)| index).collect();
        }
        self.selected = 0;
    }

    pub fn lines(&self, width: u16) -> Vec<Line<'static>> {
        let mut lines = vec![self.header()];
        lines.push(Line::from(vec![
            Span::styled("› ", theme::accent()),
            Span::raw(self.query.clone()),
        ]));
        if self.matches.is_empty() {
            lines.push(Line::styled("  No matches", theme::dim()));
            return lines;
        }
        let start = self
            .selected
            .saturating_sub(VISIBLE - 1)
            .min(self.matches.len().saturating_sub(VISIBLE));
        for (offset, &index) in self.matches.iter().enumerate().skip(start).take(VISIBLE) {
            lines.push(self.item_line(index, offset, width));
        }
        if self.matches.len() > VISIBLE {
            lines.push(Line::styled(
                format!("  {}/{}", self.selected + 1, self.matches.len()),
                theme::dim(),
            ));
        }
        lines
    }

    fn header(&self) -> Line<'static> {
        let hint = if self.tabs.is_empty() {
            "  ↑↓ choose · enter select · esc cancel"
        } else {
            "  tab view · ↑↓ choose · enter select · esc cancel"
        };
        let mut spans = vec![Span::styled(self.title.clone(), theme::bold())];
        if !self.tabs.is_empty() {
            spans.push(Span::raw("  "));
            for (index, tab) in self.tabs.iter().enumerate() {
                if index > 0 {
                    spans.push(Span::styled(" · ", theme::dim()));
                }
                if index == self.active_tab {
                    spans.push(Span::styled(format!("[{tab}]"), theme::accent()));
                } else {
                    spans.push(Span::styled(tab.clone(), theme::dim()));
                }
            }
        }
        spans.push(Span::styled(hint, theme::dim()));
        Line::from(spans)
    }

    fn item_line(&self, index: usize, offset: usize, width: u16) -> Line<'static> {
        let item = &self.items[index];
        let chosen = offset == self.selected;
        let label_style = if chosen {
            theme::selected()
        } else {
            ratatui::style::Style::new()
        };
        let mut spans = vec![
            Span::styled(if chosen { "› " } else { "  " }, theme::accent()),
            Span::styled(item.label.clone(), label_style),
        ];
        if item.current {
            spans.push(Span::styled(" ✓", theme::success()));
        }
        if !item.detail.is_empty() {
            let used: usize = spans.iter().map(Span::width).sum();
            let room = usize::from(width).saturating_sub(used + 3);
            if room > 4 {
                spans.push(Span::styled(
                    format!("  {}", truncate(&item.detail, room)),
                    theme::dim(),
                ));
            }
        }
        Line::from(spans)
    }

    pub fn cursor(&self) -> (u16, u16) {
        let column = 2 + unicode_width::UnicodeWidthStr::width(self.query.as_str());
        (1, u16::try_from(column).unwrap_or(u16::MAX))
    }
}

pub fn truncate(text: &str, width: usize) -> String {
    use unicode_segmentation::UnicodeSegmentation as _;
    use unicode_width::UnicodeWidthStr as _;

    let text = text.replace(['\n', '\r', '\t'], " ");
    if text.width() <= width {
        return text;
    }
    let mut out = String::new();
    let mut used = 0;
    for grapheme in text.graphemes(true) {
        let grapheme_width = grapheme.width();
        if used + grapheme_width + 1 > width {
            break;
        }
        out.push_str(grapheme);
        used += grapheme_width;
    }
    out.push('…');
    out
}
