//! Dialog body layout on top of `rune_kit_core::Dialog`, confirmation forms,
//! and the frameless command-palette sheet (the kit dialog always draws a
//! header).

use rune::{El, Tx, col, row, text};
use rune_kit_core::{Button, ButtonVariant};

use crate::{
    app::Desktop,
    theme::{DIALOG_INSET, S8, Size, Theme},
};

/// A dialog's quiet middle-truncated subject (a path or thread title), placed
/// first in its body.
pub fn dialog_subject(subject: &str, theme: &Theme) -> El {
    text(subject)
        .font(theme.ui_medium)
        .color(theme.text)
        .truncate_middle()
        .w_full()
        .px(DIALOG_INSET)
        .pb(S8)
}

/// A dialog's body: its fields followed by its action row at [`DIALOG_INSET`].
pub fn dialog_body(fields: impl IntoIterator<Item = El>, actions: El) -> El {
    col()
        .w_full()
        .px(DIALOG_INSET)
        .pb(DIALOG_INSET)
        .gap(DIALOG_INSET)
        .children(fields)
        .child(actions)
}

/// A dialog's buttons, right-aligned with the primary action last.
pub fn dialog_actions(buttons: impl IntoIterator<Item = El>) -> El {
    row().w_full().justify_end().gap(S8).children(buttons)
}

/// The standard ghost `Cancel` button that dismisses a dialog via `close`.
pub fn dialog_cancel(close: impl Fn(&mut Desktop) + 'static, theme: &Theme) -> El {
    Button::new("Cancel")
        .variant(ButtonVariant::Ghost)
        .control_size(Size::Default.kit())
        .on_press(close)
        .build(&theme.kit)
}

/// A confirmation dialog for a sidebar action.
#[derive(Debug)]
pub struct DialogForm<'a> {
    pub title: &'a str,
    /// What the action is about, as [`dialog_subject`].
    pub subject: Option<&'a str>,
    pub detail: Option<&'a str>,
    pub action: &'a str,
    pub variant: ButtonVariant,
}

impl DialogForm<'_> {
    /// Builds and mounts the confirmation form into `layer`.
    pub fn build(
        self,
        close: impl Fn(&mut Desktop) + Clone + 'static,
        submit: impl Fn(&mut Desktop, &mut Tx) + Clone + 'static,
        theme: &Theme,
        layer: &mut Vec<El>,
    ) {
        let actions = dialog_actions([
            dialog_cancel(close.clone(), theme),
            Button::new(self.action)
                .variant(self.variant)
                .control_size(Size::Default.kit())
                .on_press(submit)
                .build(&theme.kit),
        ]);
        let mut dialog = rune_kit_core::Dialog::new("edit", self.title)
            .open(true)
            .fit()
            .on_close(close);
        if let Some(detail) = self.detail {
            dialog = dialog.description(detail);
        }
        if let Some(subject) = self.subject {
            dialog = dialog.child(dialog_subject(subject, theme));
        }
        dialog
            .child(dialog_body(None, actions))
            .build(&theme.overlay, layer);
    }
}
