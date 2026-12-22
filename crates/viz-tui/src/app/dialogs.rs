//! Modal dialog key handling for forms, command palette, catalog pickers,
//! text prompts, and help.

use crossterm::event::{KeyCode as Code, KeyEvent, KeyModifiers as Mods};
use viz_app::{FleetState, protocol::QuestionAnswer};

use super::App;
use crate::{Effect, dialog::Dialog, pickers::CatalogDialog};

impl App {
    #[expect(
        clippy::too_many_lines,
        reason = "one modal key dispatcher covers every dialog variant"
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
                let Some(command) = select.key(key).copied() else {
                    return vec![];
                };
                self.dialogs.pop();
                self.command(command, fleet)
            }
            Some(Dialog::Threads(select)) => {
                if key.code == Code::Esc {
                    self.dialogs.pop();
                    return vec![];
                }
                let Some(thread) = select.key(key).cloned() else {
                    return vec![];
                };
                self.dialogs.pop();
                self.open(&thread, fleet)
            }
            Some(Dialog::Catalog(CatalogDialog { select, .. })) => {
                if key.code == Code::Esc {
                    self.dialogs.pop();
                    return vec![];
                }
                let Some(action) = select.key(key).cloned() else {
                    return vec![];
                };
                self.dispatch_picker_action(action, fleet)
            }
            Some(Dialog::Help(select)) => {
                if key.code == Code::Esc || key.code == Code::Enter {
                    self.dialogs.pop();
                } else {
                    let _selected = select.key(key);
                }
                vec![]
            }
            Some(Dialog::Search(_)) => self.search_key(key, fleet),
            Some(Dialog::Usage(_)) => self.usage_key(key, fleet),
            Some(Dialog::Confirm(_)) => self.confirm_key(key, fleet),
            Some(Dialog::Prompt(_)) => self.prompt_key(key, fleet),
            Some(Dialog::Workflow(_)) => self.workflow_key(key, fleet),
            None => vec![],
        }
    }
}
