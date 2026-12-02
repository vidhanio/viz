//! A filterable list for choosing a thread, model, or setting.

use nucleo_matcher::{
    Config, Matcher, Utf32Str,
    pattern::{CaseMatching, Normalization, Pattern},
};
use ratatui::text::{Line, Span};

use super::theme;

/// Rows of the list shown at once.
const VISIBLE: usize = 10;

#[derive(Debug, Clone)]
pub struct Item<T> {
    pub label: String,
    /// Secondary text after the label.
    pub detail: String,
    /// Optional fuller line shown below the list when this row is highlighted.
    pub preview: Option<String>,
    /// Marks the current value.
    pub current: bool,
    pub value: T,
}

#[derive(Debug)]
pub struct Picker<T> {
    pub title: String,
    /// Optional tab bar labels (e.g., `/resume` views) with active tab index.
    pub tabs: Vec<String>,
    pub active_tab: usize,
    items: Vec<Item<T>>,
    query: String,
    /// Indices into `items` that match the query, best first.
    matches: Vec<usize>,
    selected: usize,
}

impl<T> Picker<T> {
    pub fn new(title: impl Into<String>, items: Vec<Item<T>>) -> Self {
        let selected = items.iter().position(|item| item.current).unwrap_or(0);
        let mut picker = Self {
            title: title.into(),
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

    pub fn with_tabs(mut self, tabs: Vec<String>, active_tab: usize) -> Self {
        self.tabs = tabs;
        self.active_tab = active_tab;
        self
    }

    /// Replaces the item list while keeping the current query and tabs.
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

    #[cfg(test)]
    pub fn selected(&self) -> Option<&Item<T>> {
        self.matches
            .get(self.selected)
            .map(|&index| &self.items[index])
    }

    pub fn into_selected(mut self) -> Option<T> {
        let index = *self.matches.get(self.selected)?;
        Some(self.items.swap_remove(index).value)
    }

    #[cfg(test)]
    pub const fn is_empty(&self) -> bool {
        self.matches.is_empty()
    }

    fn filter(&mut self) {
        if self.query.trim().is_empty() {
            self.matches = (0..self.items.len()).collect();
        } else {
            let pattern = Pattern::parse(&self.query, CaseMatching::Smart, Normalization::Smart);
            let mut matcher = Matcher::new(Config::DEFAULT);
            let mut buffer = Vec::new();
            let mut scored: Vec<(usize, u32)> = self
                .items
                .iter()
                .enumerate()
                .filter_map(|(index, item)| {
                    let haystack = format!("{} {}", item.label, item.detail);
                    pattern
                        .score(Utf32Str::new(&haystack, &mut buffer), &mut matcher)
                        .map(|score| (index, score))
                })
                .collect();
            scored.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
            self.matches = scored.into_iter().map(|(index, _)| index).collect();
        }
        self.selected = 0;
    }

    /// The title, optional tabs, query, visible rows, and highlighted preview.
    pub fn lines(&self, width: u16) -> Vec<Line<'static>> {
        let hint = if self.tabs.is_empty() {
            "  ↑↓ choose · enter select · esc cancel"
        } else {
            "  tab view · ↑↓ choose · enter select · esc cancel"
        };
        let mut header = vec![Span::styled(self.title.clone(), theme::bold())];
        if !self.tabs.is_empty() {
            header.push(Span::raw("  "));
            for (index, tab) in self.tabs.iter().enumerate() {
                if index > 0 {
                    header.push(Span::styled(" · ", theme::dim()));
                }
                if index == self.active_tab {
                    header.push(Span::styled(format!("[{tab}]"), theme::accent()));
                } else {
                    header.push(Span::styled(tab.clone(), theme::dim()));
                }
            }
        }
        header.push(Span::styled(hint, theme::dim()));
        let mut lines = vec![Line::from(header)];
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
            lines.push(Line::from(spans));
        }
        if self.matches.len() > VISIBLE {
            lines.push(Line::styled(
                format!("  {}/{}", self.selected + 1, self.matches.len()),
                theme::dim(),
            ));
        }
        if let Some(preview) = self
            .matches
            .get(self.selected)
            .and_then(|&index| self.items[index].preview.as_deref())
            .filter(|preview| !preview.is_empty())
        {
            let room = usize::from(width).saturating_sub(2);
            lines.push(Line::styled(
                format!("  {}", truncate(preview, room)),
                theme::dim(),
            ));
        }
        lines
    }

    /// The cursor's row and column in [`Self::lines`].
    pub fn cursor(&self) -> (u16, u16) {
        let column = 2 + unicode_width::UnicodeWidthStr::width(self.query.as_str());
        (1, u16::try_from(column).unwrap_or(u16::MAX))
    }
}

/// `text` cut to `width` columns with an ellipsis.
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

#[cfg(test)]
mod tests {
    use super::*;

    fn item(label: &str) -> Item<()> {
        Item {
            label: label.into(),
            detail: String::new(),
            preview: None,
            current: false,
            value: (),
        }
    }

    #[test]
    fn filters_fuzzily_best_first() {
        let mut picker = Picker::new("t", vec![item("opus"), item("sonnet"), item("haiku")]);
        picker.set_query("snt".into());
        assert_eq!(
            picker.selected().map(|item| item.label.as_str()),
            Some("sonnet")
        );
        picker.set_query("zzz".into());
        assert!(picker.is_empty());
    }

    #[test]
    fn truncates_by_width() {
        assert_eq!(truncate("abcdef", 4), "abc…");
        assert_eq!(truncate("abc", 4), "abc");
    }
}
