use std::borrow::Cow;

use crossterm::event::{KeyCode as Code, KeyEvent, KeyModifiers as Mods};
use nucleo_matcher::{
    Config, Matcher, Utf32Str,
    pattern::{CaseMatching, Normalization, Pattern},
};

use super::workflows::single_line;

/// Whether a row is the value already in effect.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Mark {
    #[default]
    None,
    Current,
}

#[derive(Debug)]
pub struct Item<T> {
    pub group: Cow<'static, str>,
    pub label: String,
    pub hint: String,
    pub mark: Mark,
    pub value: T,
}

impl<T> Item<T> {
    pub fn new(group: impl Into<Cow<'static, str>>, label: impl Into<String>, value: T) -> Self {
        Self {
            group: group.into(),
            label: label.into(),
            hint: String::new(),
            mark: Mark::None,
            value,
        }
    }

    #[must_use]
    pub fn hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = hint.into();
        self
    }

    /// Marks this row as current when `condition` holds.
    #[must_use]
    pub fn current_if(mut self, condition: bool) -> Self {
        if condition {
            self.mark = Mark::Current;
        }
        self
    }
}

/// What the list says when it has no rows of its own to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    Loading,
    Error(String),
    Empty(&'static str),
}

/// Fuzzy-filtered selection dialog. Fields stay private so `query`, `matches`,
/// `selected`, and `items` cannot drift out of sync.
#[derive(Debug)]
pub struct SelectDialog<T> {
    title: &'static str,
    query: String,
    selected: usize,
    items: Vec<Item<T>>,
    matches: Vec<usize>,
    status: Option<Status>,
}

impl<T> SelectDialog<T> {
    /// Opens on the current item when one is marked.
    pub fn new(title: &'static str, items: Vec<Item<T>>) -> Self {
        let matches = (0..items.len()).collect();
        let selected = items
            .iter()
            .position(|item| item.mark == Mark::Current)
            .unwrap_or_default();
        Self {
            title,
            query: String::new(),
            selected,
            items,
            matches,
            status: None,
        }
    }

    #[must_use]
    pub fn with_status(mut self, status: Option<Status>) -> Self {
        self.status = status;
        self
    }

    pub const fn status(&self) -> Option<&Status> {
        self.status.as_ref()
    }

    /// Swaps in a fresh projection, keeping the query and the highlighted row.
    pub fn refresh(&mut self, next: Self)
    where
        T: PartialEq,
    {
        let query = std::mem::take(&mut self.query);
        let highlighted = self
            .matches
            .get(self.selected)
            .map(|index| self.items.swap_remove(*index).value);
        *self = next;
        if !query.is_empty() {
            self.query = query;
            self.filter();
        }
        if let Some(value) = highlighted
            && let Some(position) = self
                .matches
                .iter()
                .position(|index| self.items[*index].value == value)
        {
            self.selected = position;
        }
    }

    pub const fn title(&self) -> &'static str {
        self.title
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    pub const fn selected(&self) -> usize {
        self.selected
    }

    pub fn visible(&self) -> impl Iterator<Item = &Item<T>> + '_ {
        self.matches.iter().map(|index| &self.items[*index])
    }

    pub fn append_query(&mut self, text: &str) {
        let text = single_line(text);
        if text.is_empty() {
            return;
        }
        self.query.push_str(&text);
        self.filter();
    }

    pub const fn select_match(&mut self, index: usize) -> bool {
        if index >= self.matches.len() {
            return false;
        }
        self.selected = index;
        true
    }

    fn selected_item(&self) -> Option<&Item<T>> {
        let index = *self.matches.get(self.selected)?;
        self.items.get(index)
    }

    fn filter(&mut self) {
        let pattern = Pattern::parse(&self.query, CaseMatching::Ignore, Normalization::Smart);
        let mut matcher = Matcher::new(Config::DEFAULT);
        let mut buffer = Vec::new();
        let query = self.query.to_lowercase();
        let mut scored = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| {
                let text = format!("{} {} {}", item.label, item.hint, item.group);
                pattern
                    .score(Utf32Str::new(&text, &mut buffer), &mut matcher)
                    .map(|score| {
                        let label = item.label.to_lowercase();
                        let bonus = if query.is_empty() {
                            0
                        } else if label.starts_with(&query) {
                            2
                        } else {
                            i32::from(label.contains(&query))
                        };
                        (index, score, bonus)
                    })
            })
            .collect::<Vec<_>>();
        scored.sort_by_key(|(_, score, bonus)| {
            (std::cmp::Reverse(*bonus), std::cmp::Reverse(*score))
        });
        self.matches = scored.into_iter().map(|(index, _, _)| index).collect();
        self.selected = 0;
    }

    pub fn key(&mut self, key: KeyEvent) -> Option<&T> {
        let count = self.matches.len().max(1);
        match (key.code, key.modifiers) {
            (Code::Up, _) | (Code::Char('p'), Mods::CONTROL) => {
                self.selected = (self.selected + count - 1) % count;
            }
            (Code::Down, _) | (Code::Char('n'), Mods::CONTROL) => {
                self.selected = (self.selected + 1) % count;
            }
            (Code::PageUp, _) => self.selected = self.selected.saturating_sub(10),
            (Code::PageDown, _) => self.selected = (self.selected + 10).min(count - 1),
            (Code::Home, _) => self.selected = 0,
            (Code::End, _) => self.selected = count - 1,
            (Code::Char('u'), Mods::CONTROL) => {
                self.query.clear();
                self.filter();
            }
            (Code::Enter, _) => {
                return self.selected_item().map(|item| &item.value);
            }
            (Code::Backspace, _) => {
                self.query.pop();
                self.filter();
            }
            (Code::Char(ch), modifiers)
                if !ch.is_control() && !modifiers.intersects(Mods::CONTROL | Mods::ALT) =>
            {
                self.query.push(ch);
                self.filter();
            }
            _ => {}
        }
        None
    }
}
