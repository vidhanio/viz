//! Pending permissions and questions alongside the composer.

mod approval;
mod question;

pub use question::{on_draft_key, sync};

/// Shows pending requests alongside the composer, independent of scrollback.
pub fn dock(app: &crate::app::Desktop, theme: &crate::theme::Theme) -> Option<rune::El> {
    let question = question::drawer(app, theme);
    let mut approvals = approval::approval_rows(app, theme).peekable();
    if question.is_none() && approvals.peek().is_none() {
        return None;
    }
    Some(
        rune::col()
            .key("request-dock")
            .w_full()
            .gap(crate::theme::S8)
            .max_h(260.0)
            .scroll(rune::ScrollSpec::default())
            .children(question)
            .children(approvals),
    )
}
use rune::{Chord, ChordKey, ChordMod, Key, KeyEvent, Tx};

use crate::app::Desktop;

/// Which digit chords pick a request option.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Digits {
    /// A bare `1`–`9`, or `Alt` with it. Used where a digit cannot be draft
    /// text, such as when focus is inside a request card.
    Bare,
    /// `Alt`+`1`–`9` only. Used for shortcuts from the composer:
    /// a bare digit typed into the empty draft (the first character of a
    /// message such as "2 more things") answered an irreversible approval.
    Alt,
}

/// The 1-based digit `event` presses under `digits`, if any.
fn digit(event: &KeyEvent, tx: &Tx, digits: Digits) -> Option<usize> {
    if let Key::Text(text) = &event.key
        && !event.mods.cmd
        && !event.mods.alt
        && !event.mods.ctrl
        && digits == Digits::Bare
        && let Ok(digit @ 1..=9) = text.parse::<usize>()
        && text.len() == 1
    {
        return Some(digit);
    }
    ('1'..='9')
        .zip(1..)
        .find(|&(c, _)| {
            Chord::new(ChordKey::Char(c))
                .with(ChordMod::Alt)
                .matches_tx(event, tx)
        })
        .map(|(_, digit)| digit)
}

/// Runs `choose` with the option `event`'s digit names, counting from one,
/// and reports whether the key named an option.
///
/// An auto-repeated press is swallowed without choosing: holding `1` on a
/// card answered that request, then the next card that slid into its place.
fn on_digit<T>(
    app: &mut Desktop,
    event: &KeyEvent,
    tx: &mut Tx,
    digits: Digits,
    mut options: impl Iterator<Item = T>,
    choose: impl FnOnce(&mut Desktop, T, &mut Tx),
) -> bool {
    let Some(option) = digit(event, tx, digits).and_then(|digit| options.nth(digit - 1)) else {
        return false;
    };
    if !tx.key_repeat() {
        choose(app, option, tx);
    }
    true
}

/// An option button that shows the chord choosing it, for the first nine.
fn choice_button(label: &str, index: usize, disabled: bool, digits: Digits) -> rune_kit::Button {
    let button = rune_kit::Button::new(label).disabled(disabled);
    if index < 9 {
        let digit = index + 1;
        button
            .shortcut(match digits {
                Digits::Bare => digit.to_string(),
                Digits::Alt => format!("alt+{digit}"),
            })
            .show_shortcut()
    } else {
        button
    }
}
