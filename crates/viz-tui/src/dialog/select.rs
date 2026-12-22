use crossterm::event::{KeyCode as Code, KeyEvent, KeyModifiers as Mods};
use nucleo_matcher::{
    Config, Matcher, Utf32Str,
    pattern::{CaseMatching, Normalization, Pattern},
};

use super::workflows::single_line;

#[derive(Debug)]
pub struct Item<T> {
    pub group: &'static str,
    pub label: String,
    pub hint: String,
    pub value: T,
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
}

impl<T> SelectDialog<T> {
    pub fn new(title: &'static str, items: Vec<Item<T>>) -> Self {
        let matches = (0..items.len()).collect();
        Self {
            title,
            query: String::new(),
            selected: 0,
            items,
            matches,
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

    pub const fn matched_count(&self) -> usize {
        self.matches.len()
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
                let text = format!("{} {}", item.label, item.hint);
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
