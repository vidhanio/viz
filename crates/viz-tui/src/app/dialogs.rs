//! Modal dialog key handling for forms, command palette, catalog pickers,
//! text prompts, and help.

use crossterm::event::{KeyCode as Code, KeyEvent, KeyModifiers as Mods};
use viz_app::{FleetState, protocol::QuestionAnswer};

use super::App;
use crate::{
    Effect,
    dialog::{Choice, Dialog},
    pickers::PickerAction,
};

impl App {
    #[expect(
        clippy::too_many_lines,
        reason = "one modal key router handles every bounded dialog variant"
    )]
    pub(super) fn dialog_key(&mut self, key: KeyEvent, fleet: &FleetState) -> Vec<Effect> {
        match self.dialogs.current() {
            Some(Dialog::Form(form)) => {
                if form.submitting {
                    return vec![];
                }
                let clipped = self.geometry.form_safe == Some(false);
                if clipped {
                    let cancel = key.code == Code::Esc
                        || (key.code == Code::Char('c') && key.modifiers == Mods::CONTROL);
                    if cancel {
                        form.mark_submitting();
                        let id = form.id().clone();
                        let thread = form.key.clone();
                        return vec![Effect::Answer(thread, id, QuestionAnswer::Cancel)];
                    }
                    return vec![];
                }
                if let Some(answer) = form.key(key) {
                    form.mark_submitting();
                    let id = form.id().clone();
                    let thread = form.key.clone();
                    return vec![Effect::Answer(thread, id, answer)];
                }
                vec![]
            }
            Some(Dialog::Picker(select)) => {
                if key.code == Code::Esc {
                    self.dialogs.pop();
                    return vec![];
                }
                let Some(choice) = select.key(key).cloned() else {
                    return vec![];
                };
                self.dialogs.pop();
                match choice {
                    Choice::Open(thread) => self.open(&thread, fleet),
                    Choice::Run(command) => self.command(command, fleet),
                }
            }
            Some(Dialog::Catalog(select)) => {
                if key.code == Code::Esc {
                    self.dialogs.pop();
                    return vec![];
                }
                let Some(action) = select.key(key).cloned() else {
                    return vec![];
                };
                self.dispatch_picker_action(action, fleet)
            }
            Some(Dialog::Text(text)) => {
                if key.code == Code::Esc {
                    self.dialogs.pop();
                    return vec![];
                }
                match (key.code, key.modifiers) {
                    (Code::Enter, _) => {
                        let Some(value) = text.submit() else {
                            return vec![];
                        };
                        let target = text.target.clone();
                        let id = text.option_id.clone();
                        self.dispatch_picker_action(
                            PickerAction::ChooseOption { target, id, value },
                            fleet,
                        )
                    }
                    (Code::Backspace, _) => {
                        text.backspace();
                        vec![]
                    }
                    (Code::Char(ch), _) if !ch.is_control() => {
                        text.push_str(&ch.to_string());
                        vec![]
                    }
                    _ => vec![],
                }
            }
            Some(Dialog::Help(select)) => {
                if key.code == Code::Esc || key.code == Code::Enter {
                    self.dialogs.pop();
                } else {
                    let _selected = select.key(key);
                }
                vec![]
            }
            None => vec![],
        }
    }
}
