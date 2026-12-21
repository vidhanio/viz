mod form;
mod select;
mod text;
pub use form::Form;
pub use select::{Item, SelectDialog};
pub use text::TextDialog;
use viz_app::{FleetState, ThreadKey};

use crate::{keymap::ACTIONS, pickers::PickerAction};

#[derive(Debug, Clone)]
pub enum Choice {
    Run(crate::keymap::Command),
    Open(ThreadKey),
}

#[derive(Debug)]
pub enum Dialog {
    Picker(SelectDialog<Choice>),
    Help(SelectDialog<()>),
    Catalog(SelectDialog<PickerAction>),
    Text(TextDialog),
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

    pub fn help() -> Self {
        let mut items = ACTIONS
            .iter()
            .map(|binding| Item {
                group: binding.group(),
                label: binding.title(),
                hint: binding.hint.into(),
                value: (),
            })
            .collect::<Vec<_>>();
        items.sort_by_key(|item| (item.group == "Navigation", item.group));
        Self::Help(SelectDialog::new("Keybindings", items))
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
    use crossterm::event::{KeyCode as Code, KeyEvent, KeyModifiers as Mods};

    use super::{Dialog, DialogStack, Item, SelectDialog};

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
        assert_eq!(
            select.key(KeyEvent::new(Code::Enter, Mods::NONE)),
            Some(&"Second")
        );
        for ch in "frt".chars() {
            select.key(KeyEvent::new(Code::Char(ch), Mods::NONE));
        }
        assert_eq!(
            select.key(KeyEvent::new(Code::Enter, Mods::NONE)),
            Some(&"First")
        );
        select.key(KeyEvent::new(Code::Char('x'), Mods::NONE));
        assert_eq!(select.key(KeyEvent::new(Code::Enter, Mods::NONE)), None);
        assert!(!select.select_match(0));
        for _ in 0..4 {
            select.key(KeyEvent::new(Code::Backspace, Mods::NONE));
        }
        assert_eq!(select.matched_count(), 2);
        assert!(select.select_match(1));
        assert_eq!(select.selected(), 1);
        select.append_query("second");
        assert_eq!(select.matched_count(), 1);
    }

    #[test]
    fn help_lists_keybindings_without_action_values() {
        let mut help = Dialog::help();
        let Dialog::Help(select) = &mut help else {
            panic!("expected help dialog");
        };
        assert_eq!(select.title(), "Keybindings");
        assert!(select.matched_count() > 0);
        assert_eq!(select.visible().count(), select.matched_count());
        let selected = select.select_match(0);
        assert!(selected);
        assert!(select.key(KeyEvent::new(Code::Enter, Mods::NONE)).is_some());
    }
}
