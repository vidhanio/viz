//! Dialog body layout on top of `rune_kit::Dialog`, confirmation forms, and
//! the frameless command-palette sheet (the kit dialog always draws a header).

use rune::{El, Tx, col, el, row, text};
use rune_kit::{Button, ButtonVariant};

use super::overlay_surface;
use crate::{
    motion,
    theme::{DIALOG_INSET, RADIUS_SURFACE, S8, Size, Theme},
};

/// A frameless modal sheet without a header row (for the command palette or
/// custom top search overlays).
#[expect(
    clippy::too_many_arguments,
    reason = "public sheet signature is shared with viz-desktop; key, label, width, close handler, body, theme, and layer are all distinct"
)]
pub fn sheet<S: 'static>(
    key: &str,
    label: &str,
    width: f32,
    close: impl Fn(&mut S) + 'static,
    body: impl IntoIterator<Item = El>,
    theme: &Theme,
    layer: &mut Vec<El>,
) {
    let panel = overlay_surface(
        col()
            .label(label)
            .children(body)
            .key(format!("{key}-dialog"))
            .role("dialog")
            .w_full()
            .max_w(width),
        RADIUS_SURFACE,
        theme,
    )
    .clip_rounded(RADIUS_SURFACE)
    .transition(motion::dialog())
    .modal(true, close);
    layer.push(
        rune_kit::scrim(format!("{key}-scrim"), |_: &mut S| {})
            .fill(theme.scrim)
            .transition(motion::scrim())
            .a11y_hidden(),
    );
    layer.push(
        el().key(format!("{key}-layer"))
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .padding(DIALOG_INSET)
            .center()
            .child(panel),
    );
}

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
pub fn dialog_cancel<S: 'static>(close: impl Fn(&mut S) + 'static, theme: &Theme) -> El {
    Button::new("Cancel")
        .variant(ButtonVariant::Ghost)
        .control_size(Size::Default.kit())
        .on_press(close)
        .build(&theme.k)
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
    pub fn build<S: 'static>(
        self,
        close: impl Fn(&mut S) + Clone + 'static,
        submit: impl Fn(&mut S, &mut Tx) + Clone + 'static,
        theme: &Theme,
        layer: &mut Vec<El>,
    ) {
        let actions = dialog_actions([
            dialog_cancel(close.clone(), theme),
            Button::new(self.action)
                .variant(self.variant)
                .control_size(Size::Default.kit())
                .on_press_tx(submit)
                .build(&theme.k),
        ]);
        let mut dialog = rune_kit::Dialog::new("edit", self.title)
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
