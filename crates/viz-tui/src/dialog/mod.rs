mod form;
mod select;
mod workflows;
pub use form::Form;
pub use select::{Item, Mark, SelectDialog, Status};
use viz_app::{
    FleetState, ThreadKey,
    actions::{ACTIONS as SHARED_ACTIONS, Action, ActionContext},
};
pub use workflows::{
    ConfirmChoice, ConfirmDialog, GitKind, GitLoading, GitOrigin, PromptPurpose, SearchDialog,
    SearchHitRow, TextInput, TextPrompt, UsageDialog, WorkflowChoice, WorkflowDialog, single_line,
};

use crate::{
    keymap::{BINDINGS, Command},
    pickers::CatalogDialog,
};

#[derive(Debug)]
pub enum Dialog {
    Picker(SelectDialog<Command>),
    Help(SelectDialog<()>),
    Threads(SelectDialog<ThreadKey>),
    Catalog(CatalogDialog),
    Form(Form),
    Search(SearchDialog),
    Usage(UsageDialog),
    Confirm(ConfirmDialog),
    Prompt(TextPrompt),
    Workflow(WorkflowDialog),
}

impl Dialog {
    /// Everything runnable right now, grouped, with its shortcut.
    pub fn palette(context: &ActionContext) -> Self {
        let mut commands = SHARED_ACTIONS
            .iter()
            .filter(|spec| {
                spec.is_available(context)
                    && !matches!(
                        spec.action,
                        // Keys that only make sense typed, or this very dialog.
                        Action::SubmitPrompt
                            | Action::DeclineQuestion
                            | Action::LoadOlder
                            | Action::OpenCommandPalette
                    )
            })
            .map(|spec| Command::Shared(spec.action))
            .collect::<Vec<_>>();
        if context.has_thread {
            commands.extend([Command::Subagents, Command::JumpToParent]);
        }
        commands.push(Command::ToggleArchived);
        commands.sort_by_key(|command| command.group());
        let items = commands
            .into_iter()
            .map(|command| {
                let slash = match command {
                    Command::Shared(action) => action.spec().slash.unwrap_or_default(),
                    _ => "",
                };
                let hint = match command.hint() {
                    "" => slash,
                    chord => chord,
                };
                Item::new(command.group().title(), command.title(), command).hint(hint)
            })
            .collect();
        Self::Picker(SelectDialog::new("Commands", items))
    }

    /// Every thread worth jumping to.
    pub fn threads(fleet: &FleetState, active: Option<&ThreadKey>) -> Self {
        let items = crate::threads::items(fleet, active);
        let status = items.is_empty().then_some(Status::Empty("No threads yet"));
        Self::Threads(SelectDialog::new("Threads", items).with_status(status))
    }

    pub fn help() -> Self {
        let mut bindings = BINDINGS.iter().collect::<Vec<_>>();
        bindings.sort_by_key(|binding| binding.command.group());
        let items = bindings
            .into_iter()
            .map(|binding| {
                Item::new(binding.command.group().title(), binding.command.title(), ())
                    .hint(binding.hint)
            })
            .collect();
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

    /// Whether the open dialog is waiting for something.
    pub fn loading(&self) -> bool {
        match self.top() {
            Some(Dialog::Catalog(catalog)) => catalog.select.status() == Some(&Status::Loading),
            Some(Dialog::Workflow(workflow)) => workflow.loading.is_some(),
            Some(Dialog::Search(search)) => search.loading(),
            Some(Dialog::Usage(usage)) => usage.loading(),
            Some(Dialog::Form(form)) => form.submitting,
            Some(
                Dialog::Picker(_)
                | Dialog::Threads(_)
                | Dialog::Help(_)
                | Dialog::Confirm(_)
                | Dialog::Prompt(_),
            )
            | None => false,
        }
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
            stack.push(Dialog::help());
        }
        assert_eq!(stack.0.len(), 4);
        stack.pop();
        assert!(matches!(stack.top(), Some(Dialog::Help(_))));
    }

    #[test]
    fn selection_wraps_and_filter_resets_cursor() {
        let mut select = SelectDialog::new(
            "tools",
            ["First", "Second"]
                .into_iter()
                .map(|name| Item::new("test", name, name))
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
        assert_eq!(select.visible().count(), 2);
        assert!(select.select_match(1));
        assert_eq!(select.selected(), 1);
        select.append_query("second");
        assert_eq!(select.visible().count(), 1);
    }

    #[test]
    fn help_lists_keybindings_without_action_values() {
        let mut help = Dialog::help();
        let Dialog::Help(select) = &mut help else {
            panic!("expected help dialog");
        };
        assert_eq!(select.title(), "Keybindings");
        assert!(select.visible().count() > 0);
        let selected = select.select_match(0);
        assert!(selected);
        assert!(select.key(KeyEvent::new(Code::Enter, Mods::NONE)).is_some());
    }

    #[test]
    fn select_dialog_rejects_modified_chars_and_normalizes_multiline_paste() {
        let mut select = SelectDialog::new("tools", Vec::<Item<&str>>::new());
        select.key(KeyEvent::new(Code::Char('x'), Mods::CONTROL));
        select.key(KeyEvent::new(Code::Char('x'), Mods::ALT));
        assert_eq!(select.query(), "");
        select.append_query("alpha\nbeta\r\ngamma");
        assert_eq!(select.query(), "alpha beta gamma");
    }

    #[test]
    fn palette_filters_archive_action_exactly() {
        let context = viz_app::actions::ActionContext {
            has_thread: true,
            has_active_tab: true,
            has_tabs: true,
            ..viz_app::actions::ActionContext::default()
        };
        let mut picker = Dialog::palette(&context);
        let Dialog::Picker(select) = &mut picker else {
            panic!("picker");
        };
        select.append_query("Archive thread");
        let labels = select
            .visible()
            .map(|item| item.label.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            labels.first().copied(),
            Some("Archive thread"),
            "{labels:?}"
        );
    }
}
