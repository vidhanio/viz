//! Deterministic desktop scenes for headless verification in both themes.

pub mod fixtures;
mod previews;

use rune::TextEdit;

use crate::{app::Desktop, state::Picker};

type Scene = (&'static str, fn(&mut Desktop));

/// All registered headless preview scenes.
pub const SCENES: &[Scene] = &[
    ("home-empty", previews::home_empty),
    ("home-project", previews::home_project),
    ("sidebar", previews::sidebar),
    ("timeline", previews::timeline),
    ("timeline-working", previews::timeline_working),
    ("composer", previews::composer),
    ("model-picker", previews::model_picker),
    ("palette", previews::palette),
    ("question", previews::question),
];

/// Applies scene-local editor and overlay state after adding fixtures.
pub fn finish_scene(s: &mut Desktop) {
    let text = std::mem::take(&mut s.model.composer.draft.text);
    let pills = std::mem::take(&mut s.model.composer.draft.pills);
    s.replace_draft_with_pills(&text, &pills);
    s.widgets.palette_query = TextEdit::new(&s.model.palette.query);
    s.widgets.palette_query.focused = s.model.palette.open;
    s.widgets.model_query = TextEdit::new(&s.model.composer.model_menu.query);
    s.widgets.model_query.focused = s.model.composer.open_picker == Some(Picker::Model);
    s.finish_mutation(None, false);
}
