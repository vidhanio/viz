//! Deterministic desktop scenes for headless verification in both themes.

pub mod data;
mod fixtures;
mod git;
mod home_composer;
mod model_picker;
mod overlays;
mod projects;
mod requests;
mod sidebar;
mod timeline;
mod timeline_cards;

use rune::TextEdit;
use rune_kit::ToastEvent;

use crate::{
    app::{Desktop, ToastContent},
    state::UndoTriage,
    ui::Tone,
};

type Scene = (&'static str, fn(&mut Desktop));

/// All registered headless preview scenes.
pub const SCENES: &[Scene] = &[
    ("workspace", workspace),
    ("git-details", git::full),
    ("git-branches", git::branch),
    ("request-question", requests::question),
    ("request-multi-step", requests::multi_step),
    ("activity", activity),
    ("worklog", worklog),
    ("timeline-populated", timeline::populated),
    ("timeline-long", timeline::long),
    ("timeline-expanded", timeline::expanded),
    ("timeline-working", timeline::working),
    ("timeline-queued", timeline::queued),
    ("timeline-status", timeline::status_line),
    ("timeline-setup-failure", timeline::setup_failure),
    ("timeline-queue-held", timeline::queue_held),
    ("file-preview", timeline::file_preview),
    ("entry-output", timeline::entry_output),
    ("user-markdown", timeline::user_markdown),
    ("timeline-entities", timeline::entities),
    ("timeline-cards", timeline_cards::cards),
    ("timeline-continued", timeline::continued),
    ("selectors", model_picker::claude),
    ("model-search", model_picker::search),
    ("model-picker-codex", model_picker::codex),
    ("model-picker-multi", model_picker::multi),
    ("model-picker-favorites", model_picker::favorites),
    (
        "model-picker-favorites-empty",
        model_picker::favorites_empty,
    ),
    ("model-picker-search-empty", model_picker::search_empty),
    ("model-picker-submenu", model_picker::submenu),
    ("model-picker-status", model_picker::status),
    ("model-picker-locked", model_picker::locked),
    ("new-agent", overlays::new_agent),
    ("context-menu", overlays::context_menu),
    ("context-menu-edge", overlays::context_menu_edge),
    ("palette", overlays::palette),
    ("palette-open", overlays::palette_open),
    ("project-folders", projects::folders),
    ("project-settings", projects::settings),
    ("project-icon", projects::icon),
    ("project-icon-colors", projects::colors),
    ("project-sessions", projects::sessions),
    ("attachments", overlays::attachments),
    ("empty", overlays::empty),
    ("loading", overlays::loading),
    ("subagents", subagents),
    ("thread-details-subagents", thread_details_subagents),
    ("agents", agents),
    ("subagent", subagent),
    ("delete", overlays::delete),
    ("overflow", overlays::overflow),
    ("projects", overlays::projects),
    ("draft-worktree", overlays::draft_worktree),
    ("move-thread", overlays::move_thread),
    ("environments", overlays::environments),
    ("offline", overlays::offline),
    ("sidebar-triage", sidebar::triage),
    ("sidebar-filter", sidebar::filter),
    ("sidebar-hover", sidebar::hover),
    ("sidebar-context", sidebar::context),
    ("sidebar-undo", sidebar::undo),
    ("sidebar-collapsed", sidebar::collapsed),
    ("home-no-project", home_composer::home_no_project),
    ("home-project-menu", home_composer::home_project_menu),
    ("draft-branches", home_composer::draft_branches),
    ("home-project", home_composer::home_project),
    ("home-empty", home_composer::home_empty),
    ("composer-chips", home_composer::composer_chips),
    ("composer-markdown", home_composer::composer_markdown),
    ("composer-at", home_composer::composer_at),
    ("composer-caret", home_composer::composer_caret),
    ("composer-amp", home_composer::composer_amp),
    ("composer-slash", home_composer::composer_slash),
    ("composer-dollar", home_composer::composer_dollar),
];

fn workspace(s: &mut Desktop) {
    fixtures::seed_workspace(s);
    s.finish_scene();
}

fn activity(s: &mut Desktop) {
    fixtures::seed_activity(s);
    s.finish_scene();
}

fn worklog(s: &mut Desktop) {
    fixtures::seed_worklog(s);
    s.finish_scene();
}

fn subagents(s: &mut Desktop) {
    fixtures::seed_subagents(s);
    s.finish_scene();
}

fn thread_details_subagents(s: &mut Desktop) {
    fixtures::seed_thread_details_subagents(s);
    s.finish_scene();
    s.widgets.inspector_pane.set_open(true);
}

fn agents(s: &mut Desktop) {
    fixtures::seed_agents(s);
    s.finish_scene();
}

fn subagent(s: &mut Desktop) {
    fixtures::seed_subagent(s);
    s.finish_scene();
}

impl Desktop {
    /// Applies scene-local editor and overlay state after adding fixtures.
    fn finish_scene(&mut self) {
        self.widgets.git_query = TextEdit::new(&self.model.git.query);
        let text = std::mem::take(&mut self.model.composer.draft.text);
        let pills = std::mem::take(&mut self.model.composer.draft.pills);
        self.replace_draft_with_pills(&text, &pills);

        self.widgets.home_project_query = TextEdit::new(&self.model.composer.home_project.query);
        self.widgets.home_project_query.focused =
            self.model.composer.open_picker == Some(crate::state::Picker::HomeProject);
        self.widgets.draft_branch_query = TextEdit::new(&self.model.composer.draft_branch.query);
        self.widgets.draft_branch_query.focused =
            self.model.composer.open_picker == Some(crate::state::Picker::DraftBranch);

        self.widgets.project_filter_query = TextEdit::new(&self.model.sidebar.filter_query);
        self.widgets.project_filter_query.focused = self.model.sidebar.filter_open;
        if let Some(rename) = &self.model.sidebar.inline_rename {
            self.widgets.inline_rename = TextEdit::new(&rename.value);
            self.widgets.inline_rename.focused = true;
            self.widgets
                .inline_rename
                .set_selection(0, rename.value.len());
        } else {
            self.widgets.inline_rename = TextEdit::new("");
        }

        let query = self
            .model
            .palette
            .pages
            .stack
            .last()
            .map_or(&self.model.palette.query, |page| &page.query);
        self.widgets.palette_query = TextEdit::new(query);
        self.widgets.palette_query.focused = self.model.palette.open;

        self.widgets.model_query = TextEdit::new(&self.model.composer.model_menu.query);
        self.widgets.model_query.focused =
            self.model.composer.open_picker == Some(crate::state::Picker::Model);

        self.finish_mutation(None, false);
    }

    /// Adds a persistent toast for preview scenes (no expiry clock).
    fn preview_toast(&mut self, title: &str, detail: &str) {
        self.push_preview_toast(
            format!("{title}\n{detail}"),
            title,
            detail,
            Tone::Danger,
            None,
        );
    }

    /// Adds a persistent triage undo toast for preview scenes.
    fn preview_undo_toast(&mut self, title: &str, detail: &str, undo: UndoTriage) {
        let key = format!("undo-{}-{title}", undo.thread);
        self.push_preview_toast(key, title, detail, Tone::Neutral, Some(undo));
    }

    fn push_preview_toast(
        &mut self,
        key: String,
        title: &str,
        detail: &str,
        tone: Tone,
        undo: Option<UndoTriage>,
    ) {
        let _ = self.widgets.toasts.step(ToastEvent::Shown {
            key,
            options: ToastContent {
                title: title.into(),
                detail: Some(detail.into()),
                tone,
                undo,
            },
            secs: None,
            now: 0.0,
        });
    }
}
