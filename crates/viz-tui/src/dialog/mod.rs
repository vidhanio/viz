use crossterm::event::{KeyCode as Code, KeyEvent, KeyModifiers as Mods};
use nucleo_matcher::{
    Config, Matcher, Utf32Str,
    pattern::{CaseMatching, Normalization, Pattern},
};
use viz_app::{
    FleetState, ThreadKey,
    protocol::{Question, QuestionAnswer},
    question::FormValues,
};

use crate::keymap::{ACTIONS, Command};

#[derive(Debug, Clone)]
pub enum Choice {
    Run(Command),
    Open(ThreadKey),
}
#[derive(Debug)]
pub struct Item<T> {
    pub group: &'static str,
    pub label: String,
    pub hint: String,
    pub value: T,
}
#[derive(Debug)]
pub struct SelectDialog<T> {
    pub title: &'static str,
    pub query: String,
    pub selected: usize,
    pub items: Vec<Item<T>>,
    pub matches: Vec<usize>,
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

    pub fn filter(&mut self) {
        let pattern = Pattern::parse(&self.query, CaseMatching::Ignore, Normalization::Smart);
        let mut matcher = Matcher::new(Config::DEFAULT);
        let mut buffer = Vec::new();
        let mut scored = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| {
                let text = format!("{} {}", item.label, item.hint);
                pattern
                    .score(Utf32Str::new(&text, &mut buffer), &mut matcher)
                    .map(|score| (index, score))
            })
            .collect::<Vec<_>>();
        scored.sort_by_key(|(_, score)| std::cmp::Reverse(*score));
        self.matches = scored.into_iter().map(|(index, _)| index).collect();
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
                return self
                    .matches
                    .get(self.selected)
                    .map(|index| &self.items[*index].value);
            }
            (Code::Backspace, _) => {
                self.query.pop();
                self.filter();
            }
            (Code::Char(ch), _) => {
                self.query.push(ch);
                self.filter();
            }
            _ => {}
        }
        None
    }
}
#[derive(Debug)]
pub struct Form {
    pub key: ThreadKey,
    pub question: Question,
    pub values: FormValues,
    pub index: usize,
    pub error: String,
}
impl Form {
    pub fn new(key: ThreadKey, question: Question) -> Self {
        let Question::Form { fields, .. } = &question;
        let values = FormValues::new(fields);
        Self {
            key,
            question,
            values,
            index: 0,
            error: String::new(),
        }
    }

    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "ignore keys unrelated to form input"
    )]
    pub fn key(&mut self, key: KeyEvent) -> Option<QuestionAnswer> {
        let Question::Form { fields, .. } = &self.question;
        let count = fields.len().max(1);
        let index = self.index;
        match key.code {
            Code::Tab | Code::Down => self.index = (index + 1) % count,
            Code::BackTab | Code::Up => self.index = (index + count - 1) % count,
            Code::Left | Code::Right => {
                self.values.choose(index, key.code == Code::Right);
            }
            Code::Backspace => {
                self.values.backspace(index);
            }
            Code::Esc => return Some(QuestionAnswer::Cancel),
            Code::Char('d') if key.modifiers == Mods::CONTROL => {
                return Some(QuestionAnswer::Decline);
            }
            Code::Char(ch) => {
                if ch != ' ' || !self.values.toggle(index) {
                    self.values.append_text(index, &ch.to_string());
                }
            }
            Code::Enter => match self.values.answer() {
                Ok(value) => return Some(value),
                Err(error) => self.error = error,
            },
            _ => {}
        }
        None
    }
}

#[derive(Debug)]
pub enum Dialog {
    Picker(SelectDialog<Choice>),
    Form(Form),
}
impl Dialog {
    pub fn picker(title: &'static str, fleet: Option<&FleetState>) -> Self {
        let mut items = ACTIONS
            .iter()
            .map(|binding| Item {
                group: binding.group(),
                label: binding.title(),
                hint: binding.hint.into(),
                value: Choice::Run(binding.command),
            })
            .collect::<Vec<_>>();
        items.sort_by_key(|item| (item.group == "Navigation", item.group));
        if let Some(state) = fleet {
            for env in state.envs() {
                for thread in env.workspace.threads() {
                    items.push(Item {
                        group: "Threads",
                        label: format!("@{}  {}", env.id, thread.title),
                        hint: thread.id.to_string(),
                        value: Choice::Open(ThreadKey::new(env.id.clone(), thread.id.clone())),
                    });
                }
            }
        }
        Self::Picker(SelectDialog::new(title, items))
    }
}
#[derive(Default, Debug)]
pub struct DialogStack(Vec<Dialog>);
impl DialogStack {
    pub fn push(&mut self, dialog: Dialog) {
        if self.0.len() < 4 {
            self.0.push(dialog);
        }
    }

    pub fn pop(&mut self) {
        self.0.pop();
    }

    pub fn top(&self) -> Option<&Dialog> {
        self.0.last()
    }

    pub fn current(&mut self) -> Option<&mut Dialog> {
        self.0.last_mut()
    }
}

#[cfg(test)]
mod tests {
    use super::{Code, Dialog, DialogStack, Item, KeyEvent, Mods, SelectDialog};
    #[test]
    fn bounded_stack_restores_previous_focus() {
        let mut stack = DialogStack::default();
        for _ in 0..6 {
            stack.push(Dialog::picker("help", None));
        }
        assert_eq!(stack.0.len(), 4);
        stack.pop();
        assert!(matches!(stack.top(), Some(Dialog::Picker(_))));
    }
    #[test]
    fn selection_wraps_and_filter_resets_cursor() {
        let mut select = SelectDialog::new(
            "tools",
            ["First", "Second"]
                .into_iter()
                .map(|name| Item {
                    group: "test",
                    label: name.into(),
                    hint: String::new(),
                    value: name,
                })
                .collect(),
        );
        select.key(KeyEvent::new(Code::Char('p'), Mods::CONTROL));
        assert_eq!(select.key(Code::Enter.into()), Some(&"Second"));
        for ch in "frt".chars() {
            select.key(Code::Char(ch).into());
        }
        assert_eq!(select.key(Code::Enter.into()), Some(&"First"));
        select.key(Code::Char('x').into());
        assert_eq!(select.key(Code::Enter.into()), None);
    }
}
