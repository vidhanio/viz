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
pub fn finish_scene(desktop: &mut Desktop) {
    let text = std::mem::take(&mut desktop.model.composer.draft.text);
    let pills = std::mem::take(&mut desktop.model.composer.draft.pills);
    desktop.replace_draft_with_pills(&text, &pills);
    desktop.widgets.palette_query = TextEdit::new(&desktop.model.palette.query);
    desktop.widgets.palette_query.focused = desktop.model.palette.open;
    desktop.widgets.model_query = TextEdit::new(&desktop.model.composer.model_menu.query);
    desktop.widgets.model_query.focused = desktop.model.composer.open_picker == Some(Picker::Model);
    desktop.finish_mutation(None, false);
}

#[cfg(test)]
mod tests {
    use serde::Serialize;

    use super::SCENES;
    use crate::app::Desktop;

    #[derive(Serialize)]
    struct SceneSummary {
        name: &'static str,
        selected_thread: Option<String>,
        timeline_items: usize,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        reactions: Vec<(String, String)>,
        draft_len: usize,
        draft_pills: usize,
        palette_open: bool,
        open_picker: Option<String>,
        inspector_open: bool,
        pending_requests: usize,
    }

    fn scene_reactions(transcript: &viz_transcript::Transcript) -> Vec<(String, String)> {
        let mut reactions = Vec::new();
        for item in &transcript.items {
            for reaction in transcript.reactions(item) {
                reactions.push((
                    item.key().to_owned(),
                    viz_transcript::present::reaction_label(reaction),
                ));
            }
        }
        reactions
    }

    #[test]
    fn registered_scenes_match_golden_summary() {
        let summaries: Vec<SceneSummary> = SCENES
            .iter()
            .map(|(name, setup)| {
                let mut desktop = Desktop::detached();
                setup(&mut desktop);
                let selected_id = desktop.model.selection.selected();
                let selected_thread = selected_id.and_then(|thread_id| {
                    desktop
                        .model
                        .core
                        .workspace()
                        .summary(thread_id)
                        .map(|summary| summary.title.clone())
                });
                let open = selected_id.and_then(|id| desktop.model.cache.open_thread(id));
                let timeline_items =
                    open.map_or(0, |_| desktop.model.core.transcript().items.len());
                let pending_requests = open
                    .and_then(|thread| thread.state.as_ref())
                    .map_or(0, |state| state.requests.len());
                SceneSummary {
                    name,
                    selected_thread,
                    timeline_items,
                    reactions: open.map_or_else(Vec::new, |_| {
                        scene_reactions(desktop.model.core.transcript())
                    }),
                    draft_len: desktop.widgets.draft.text.len(),
                    draft_pills: desktop.widgets.draft_outline.pills.len(),
                    palette_open: desktop.model.palette.open,
                    open_picker: desktop
                        .model
                        .composer
                        .open_picker
                        .map(|picker| format!("{picker:?}")),
                    inspector_open: desktop.widgets.inspector_pane.is_open(),
                    pending_requests,
                }
            })
            .collect();
        insta::assert_json_snapshot!("registered_scenes", summaries);
    }
}
