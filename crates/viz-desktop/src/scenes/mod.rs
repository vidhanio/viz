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

/// A compact summary of one scene's post-setup state for golden snapshots.
#[derive(Debug, serde::Serialize)]
pub struct SceneSummary {
    /// Registered scene name.
    pub name: &'static str,
    /// Title of the selected thread, if any.
    pub selected_thread: Option<String>,
    /// Number of transcript items in the open thread.
    pub timeline_items: usize,
    /// Transcript item key and label of every visible reaction.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub reactions: Vec<(String, String)>,
    /// Length of the composer draft text.
    pub draft_len: usize,
    /// Number of draft pills.
    pub draft_pills: usize,
    /// Whether the command palette is open.
    pub palette_open: bool,
    /// Debug name of the open composer picker, if any.
    pub open_picker: Option<String>,
    /// Whether the inspector pane is open.
    pub inspector_open: bool,
    /// Number of pending harness requests in the open thread.
    pub pending_requests: usize,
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

/// Builds the golden summary for every registered scene.
pub fn scene_summaries() -> Vec<SceneSummary> {
    SCENES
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
            let timeline_items = open.map_or(0, |_| desktop.model.core.transcript().items.len());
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
        .collect()
}
