//! Key adapter for the composer's `@`, `^`, `&`, `/`, `$`, and `#` completion
//! panels.

use rune::{Key, KeyEvent, Tx};

use crate::{
    app::Desktop,
    model::{CompletionKind, completion_count, completion_token_at, matching_models},
    ui,
    update::{ComposerMsg, Msg, NavKey},
};

/// Handles `Up`/`Down`, `Left`/`Right` (for `^` thinking chips),
/// `Ctrl+P`/`Ctrl+N`, `Enter`/`Tab`, and `Escape` while a completion panel is
/// open.
pub(super) fn on_key(s: &mut Desktop, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if s.widgets.draft.preedit().is_some()
        || s.model.composer.completion.dismissed
        || ev.mods.cmd
        || ev.mods.alt
        || ev.mods.shift
    {
        return false;
    }
    let cursor = s.draft_cursor();
    let Some(token) = completion_token_at(
        &s.widgets.draft.text,
        &cursor,
        &s.widgets.draft_outline.pills,
    )
    .filter(|token| s.model.composer.completion.matches(token)) else {
        return false;
    };
    let (count, has_thinking) = if token.kind == CompletionKind::Model {
        let list = matching_models(&s.model, &token.query);
        let count = list.len();
        let has_thinking = count > 0
            && list
                .get(s.model.composer.completion.highlighted.min(count - 1))
                .is_some_and(|entry| !entry.thinking_levels.is_empty());
        (count, has_thinking)
    } else {
        (completion_count(&s.model, &token), false)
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
    s.dispatch(
        Msg::Composer(ComposerMsg::CompletionKey { key, cursor }),
        tx,
    );
    true
}
