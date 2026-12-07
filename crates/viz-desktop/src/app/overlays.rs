//! The app side of [`crate::state::overlay`]: the preview modal's open bit,
//! widget cleanup, and the one dismiss path for Escape and modal opens.

use rune::Tx;

use super::Desktop;
use crate::state::{Picker, overlay::Overlay};

impl Desktop {
    /// Open overlays, topmost first.
    pub(crate) fn overlays(&self) -> Vec<Overlay> {
        self.model.overlays(self.widgets.file_preview.is_some())
    }

    /// Whether an open overlay blocks shell shortcuts.
    pub(crate) fn shortcuts_blocked(&self) -> bool {
        self.model
            .shortcuts_blocked(self.widgets.file_preview.is_some())
    }

    /// Closes `overlay` in state and widgets, without re-rendering.
    fn clear_overlay(&mut self, overlay: Overlay) {
        match overlay {
            Overlay::FilePreview => {
                self.widgets.file_preview = None;
                self.widgets.preview_image = None;
            }
            Overlay::Palette => self.widgets.palette_query.clear(),
            Overlay::Picker(Picker::Model) => self.widgets.model_query.clear(),
            Overlay::Picker(Picker::HomeProject) => self.widgets.home_project_query.clear(),
            Overlay::ProjectFilter => self.widgets.project_filter_query.clear(),
            Overlay::Lightbox
            | Overlay::Picker(
                Picker::HomeEnv
                | Picker::DraftCheckout
                | Picker::DraftBranch
                | Picker::ThreadCheckout,
            )
            | Overlay::GitPopup
            | Overlay::SidebarEdit
            | Overlay::ContextMenu
            | Overlay::FooterMenu(_)
            | Overlay::PlanMenu
            | Overlay::Completion
            | Overlay::InlineRename
            | Overlay::HoverCard => {}
        }
        self.model.close_overlay(overlay);
    }

    /// Closes `overlay` and re-renders.
    pub(crate) fn dismiss_overlay(&mut self, overlay: Overlay, tx: Option<&mut Tx>) {
        self.clear_overlay(overlay);
        self.finish_mutation(tx, true);
    }

    /// Closes the topmost overlay, as Escape does; returns whether one was
    /// open.
    pub(crate) fn dismiss_top_overlay(&mut self, tx: &mut Tx) -> bool {
        let Some(&top) = self.overlays().first() else {
            return false;
        };
        self.dismiss_overlay(top, Some(tx));
        true
    }

    /// Closes every overlay but `keep`, as opening a modal does.
    pub(crate) fn clear_overlays_except(&mut self, keep: Overlay) {
        for overlay in self.overlays() {
            if overlay != keep {
                self.clear_overlay(overlay);
            }
        }
    }
}
