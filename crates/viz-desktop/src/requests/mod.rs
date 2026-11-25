//! Inline approval controls and the composer's elicitation drawer.

mod approval;
mod question;

pub use approval::approval_rows;
pub use question::{drawer as question_drawer, on_draft_key, sync};
use rune::{Key, KeyEvent};

/// The option a bare `1`–`9` key picks, counting from one.
fn numeric_choice<T>(event: &KeyEvent, mut options: impl Iterator<Item = T>) -> Option<T> {
    let Key::Text(text) = &event.key else {
        return None;
    };
    if event.mods.cmd || event.mods.alt || event.mods.ctrl || text.len() != 1 {
        return None;
    }
    let index = text.parse::<usize>().ok()?.checked_sub(1)?;
    options.nth(index)
}

/// An option button that shows the digit choosing it, for the first nine.
fn choice_button(label: &str, index: usize, disabled: bool) -> rune_kit::Button {
    let button = rune_kit::Button::new(label).disabled(disabled);
    if index < 9 {
        button.shortcut((index + 1).to_string()).show_shortcut()
    } else {
        button
    }
}
