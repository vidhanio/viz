//! Key adapter for the composer's `@`, `^`, `&`, `/`, and `$` completion
//! panels.

use rune::{Key, KeyEvent, Tx};

use crate::{
    app::Desktop,
    state::{CompletionKind, completion_count, completion_token_at, matching_models},
    ui::{self, NavKey},
};

/// Handles `Up`/`Down`, `Left`/`Right` (for `^` thinking chips),
/// `Ctrl+P`/`Ctrl+N`, `Enter`/`Tab`, and `Escape` while a completion panel is
/// open.
#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "rune::Key covers the whole keyboard; this handler intercepts only navigation keys"
)]
pub(super) fn on_key(desktop: &mut Desktop, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if desktop.widgets.draft.preedit().is_some()
        || desktop.model.composer.completion.dismissed
        || ev.mods.cmd
        || ev.mods.alt
        || ev.mods.shift
    {
        return false;
    }
    let cursor = desktop.draft_cursor();
    let Some(token) = completion_token_at(
        &desktop.widgets.draft.text,
        &cursor,
        &desktop.widgets.draft_outline.pills,
    )
    .filter(|token| desktop.model.composer.completion.matches(token)) else {
        return false;
    };
    let (count, has_thinking) = if token.kind == CompletionKind::Model {
        let list = matching_models(&desktop.model, &token.query);
        let count = list.len();
        let has_thinking = count > 0
            && list
                .get(desktop.model.composer.completion.highlighted.min(count - 1))
                .is_some_and(|entry| !entry.thinking_levels.is_empty());
        (count, has_thinking)
    } else {
        (completion_count(&desktop.model, &token), false)
    };
    let key = if ev.mods.ctrl {
        (count > 0).then(|| ui::ctrl_nav_key(&ev.key)).flatten()
    } else {
        match ev.key {
            Key::Escape => Some(NavKey::Escape),
            Key::Down if count > 0 => Some(NavKey::Down),
            Key::Up if count > 0 => Some(NavKey::Up),
            Key::Left if has_thinking => Some(NavKey::Left),
            Key::Right if has_thinking => Some(NavKey::Right),
            Key::Enter if count > 0 => Some(NavKey::Enter),
            Key::Tab if count > 0 => Some(NavKey::Tab),
            _ => None,
        }
    };
    let Some(key) = key else {
        return false;
    };
    desktop.composer_completion_key(key, &cursor, tx);
    true
}
