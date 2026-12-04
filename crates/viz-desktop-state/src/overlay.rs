//! Which overlays are open, in one precedence order.
//!
//! Each overlay's content stays where it lives (`palette`, `composer`,
//! `sidebar`, ...); this module only reads those fields, so there is no
//! second copy of "is it open" to drift. [`Model::overlays`] lists the open
//! ones topmost first, which decides what Escape dismisses and whether shell
//! shortcuts are blocked. Adding an overlay means adding a variant here, a
//! row in [`Model::overlays`], and a case in [`Model::close_overlay`].

use super::{Model, Picker};

/// An open overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Overlay {
    /// The command palette and its pages.
    Palette,
    /// The file or attachment preview modal. Its content is widget state in
    /// the app, so the app reports it.
    FilePreview,
    /// The composer attachment lightbox.
    Lightbox,
    /// A composer or toolbar picker, including the model picker.
    Picker(Picker),
    /// The Git branch popup.
    GitPopup,
    /// A sidebar dialog (rename, delete, move).
    SidebarEdit,
    /// A thread card's context menu.
    ContextMenu,
    /// The environment menu in the sidebar footer.
    EnvMenu,
    /// The info menu in the sidebar footer.
    InfoMenu,
    /// A plan card's overflow menu.
    PlanMenu,
    /// The sidebar project filter combobox.
    ProjectFilter,
    /// The composer's completion drawer.
    Completion,
    /// Inline rename of a sidebar thread.
    InlineRename,
    /// A sidebar hover card.
    HoverCard,
}

impl Overlay {
    /// Whether shell shortcuts (new thread, toggle panes, jump) wait until
    /// this overlay closes. Modal surfaces, pickers, and menus block; the
    /// passive ones that ride along with typing or hovering do not.
    #[must_use]
    pub const fn blocks_shortcuts(self) -> bool {
        !matches!(
            self,
            Self::Completion | Self::InlineRename | Self::HoverCard
        )
    }
}

impl Model {
    /// Open overlays, topmost first. `file_preview` is whether the app's
    /// preview modal is open.
    #[must_use]
    pub fn overlays(&self, file_preview: bool) -> Vec<Overlay> {
        let sidebar = &self.sidebar;
        [
            self.palette.open.then_some(Overlay::Palette),
            file_preview.then_some(Overlay::FilePreview),
            self.composer.lightbox.map(|_| Overlay::Lightbox),
            sidebar.edit.as_ref().map(|_| Overlay::SidebarEdit),
            self.git.popup.map(|_| Overlay::GitPopup),
            self.composer.open_picker.map(Overlay::Picker),
            sidebar.menu.as_ref().map(|_| Overlay::ContextMenu),
            sidebar.env_menu.then_some(Overlay::EnvMenu),
            sidebar.info_menu.then_some(Overlay::InfoMenu),
            self.timeline
                .open_plan_menu
                .as_ref()
                .map(|_| Overlay::PlanMenu),
            sidebar.filter_open.then_some(Overlay::ProjectFilter),
            self.composer
                .completion
                .token
                .as_ref()
                .map(|_| Overlay::Completion),
            sidebar
                .inline_rename
                .as_ref()
                .map(|_| Overlay::InlineRename),
            sidebar.hover_card.map(|_| Overlay::HoverCard),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    /// Whether an open overlay blocks shell shortcuts.
    #[must_use]
    pub fn shortcuts_blocked(&self, file_preview: bool) -> bool {
        self.overlays(file_preview)
            .into_iter()
            .any(Overlay::blocks_shortcuts)
    }

    /// Clears `overlay`'s state. [`Overlay::FilePreview`] is the app's to
    /// close. Widget-side cleanup (search inputs, focus) is the app's too.
    pub fn close_overlay(&mut self, overlay: Overlay) {
        let sidebar = &mut self.sidebar;
        match overlay {
            Overlay::Palette => {
                self.palette.open = false;
                self.palette.pages.stack.clear();
                self.palette.pages.request = None;
                self.palette.query.clear();
                self.palette.filter.clear();
                self.palette.active = None;
                self.palette.invalidate();
            }
            Overlay::FilePreview => {}
            Overlay::Lightbox => self.composer.lightbox = None,
            Overlay::Picker(picker) => {
                self.composer.open_picker = None;
                match picker {
                    Picker::Model => self.composer.model_menu = super::ModelMenuState::default(),
                    Picker::HomeProject => {
                        self.composer.home_project.query.clear();
                        self.composer.home_project.highlighted = 0;
                    }
                    _ => {}
                }
            }
            Overlay::GitPopup => self.git.popup = None,
            Overlay::SidebarEdit => sidebar.edit = None,
            Overlay::ContextMenu => sidebar.menu = None,
            Overlay::EnvMenu => sidebar.env_menu = false,
            Overlay::InfoMenu => sidebar.info_menu = false,
            Overlay::PlanMenu => self.timeline.open_plan_menu = None,
            Overlay::ProjectFilter => {
                sidebar.filter_open = false;
                sidebar.filter_query.clear();
                sidebar.filter_active = 0;
            }
            Overlay::Completion => self.composer.completion.reset(),
            Overlay::InlineRename => sidebar.inline_rename = None,
            Overlay::HoverCard => sidebar.hover_card = None,
        }
    }

    /// Closes every open overlay except `keep`, as opening a modal does.
    pub fn close_overlays_except(&mut self, keep: Option<Overlay>, file_preview: bool) {
        for overlay in self.overlays(file_preview) {
            if Some(overlay) != keep {
                self.close_overlay(overlay);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closing_each_open_overlay_removes_it_from_the_stack() {
        let mut model = Model::default();
        model.palette.open = true;
        model.composer.lightbox = Some(0);
        model.composer.open_picker = Some(Picker::Model);
        model.sidebar.env_menu = true;
        model.sidebar.info_menu = true;
        model.sidebar.filter_open = true;
        model.sidebar.hover_card = Some(viz_client::protocol::ThreadId::from_u128(1));
        let open = model.overlays(false);
        assert_eq!(open.first(), Some(&Overlay::Palette));
        for overlay in open {
            model.close_overlay(overlay);
            assert!(
                !model.overlays(false).contains(&overlay),
                "{overlay:?} stayed open"
            );
        }
        assert_eq!(model.overlays(false), []);
    }
}
