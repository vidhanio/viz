//! Project Filter Combobox anchored below the sidebar filter button.
//!
//! Lists `"All projects"`, pinned projects first (sorted alphabetically),
//! remaining registered projects, and `"No project"`, with search filtering,
//! thread counts, project monograms/icons, and keyboard navigation.

use std::rc::Rc;

use rune::{El, KeyEvent, Tx, icon};
use rune_kit::{Placement, PopupItem, PopupList};

use super::{PROJECT_FILTER_INPUT, PROJECT_FILTER_LIST};
use crate::{
    app::Desktop,
    state::{ProjectFilter, ProjectFilterOption, project_filter_options},
    theme::{ICON_MD, S6, Theme},
    ui::{self, NavKey},
};

/// Element key of the Row 2 filter trigger button used as the combobox anchor.
pub(super) const FILTER_TRIGGER_KEY: &str = "sidebar-project-filter-trigger";
const COMBOBOX_WIDTH: f32 = 248.0;
/// Height of a project row, as compact list rows elsewhere.
const COMPACT_ROW: f32 = 28.0;

/// Mounts the searchable project filter combobox into `layer` while open.
#[expect(
    clippy::too_many_lines,
    reason = "the sidebar filter composes its search, scope picker, and popover"
)]
pub(super) fn combobox(desktop: &Desktop, theme: &Theme, layer: &mut Vec<El>) {
    let model = &desktop.model;
    if !model.sidebar.filter_open {
        return;
    }
    let options = project_filter_options(model);
    let active_idx = model
        .sidebar
        .filter_active
        .min(options.len().saturating_sub(1));
    let active_key = (!options.is_empty()).then(|| ui::option_key(PROJECT_FILTER_LIST, active_idx));

    let search = {
        let input = rune_kit::TextInput::new(&desktop.widgets.project_filter_query)
            .placeholder("Search projects…")
            .leading_icon(&ui::SEARCH)
            .width(None)
            .plain()
            .label("Filter by project")
            .active_descendant(active_key)
            .on_edit(|desktop: &mut Desktop| &mut desktop.widgets.project_filter_query)
            .on_change(|desktop: &mut Desktop, tx: &mut Tx| {
                let query = desktop.widgets.project_filter_query.text.clone();
                desktop.sidebar_project_filter_query(query, tx);
            })
            .on_key(move |desktop: &mut Desktop, ev: &KeyEvent, tx: &mut Tx| {
                on_filter_key(desktop, ev, tx)
            });
        if desktop.widgets.project_filter_query.text.is_empty() {
            input
        } else {
            input
                .clear_button()
                .on_action(|desktop: &mut Desktop, tx: &mut Tx| {
                    desktop.widgets.project_filter_query.clear();
                    desktop.sidebar_project_filter_query(String::new(), tx);
                })
        }
    }
    .build(&theme.kit)
    .key(PROJECT_FILTER_INPUT);

    let filters: Rc<[ProjectFilter]> = options.iter().map(|option| option.to_filter()).collect();
    let empty = options.is_empty();
    let items: Vec<PopupItem> = options
        .into_iter()
        .enumerate()
        .map(|(index, option)| filter_item(desktop, index, option, index == active_idx, theme))
        .collect();
    let list = PopupList::new(PROJECT_FILTER_LIST, "")
        .label("Projects")
        .items(items)
        .active(Some(active_idx))
        .on_active(|desktop: &mut Desktop, index| {
            desktop.sidebar_project_filter_hover(index);
        })
        .on_choose(move |desktop: &mut Desktop, id, tx| {
            let Some(filter) = id.parse::<usize>().ok().and_then(|i| filters.get(i)) else {
                return;
            };
            tx.instant();
            desktop.sidebar_set_project_filter(filter.clone(), tx);
        });

    let shell = ui::combobox_shell(PROJECT_FILTER_LIST)
        .width(COMBOBOX_WIDTH)
        .search(search);
    let shell = if empty {
        shell.empty(ui::list_status("No matching projects", false, theme))
    } else {
        shell.list(ui::option_list(list, COMPACT_ROW, 280.0, theme))
    };
    shell.label("Filter by project").mount(
        &ui::ShellAnchor {
            key: FILTER_TRIGGER_KEY,
            placement: Placement::BottomStart,
            gap: S6,
        },
        close,
        theme,
        layer,
    );
}

fn close(desktop: &mut Desktop) {
    desktop.sidebar_close_project_filter(None);
}

fn on_filter_key(desktop: &mut Desktop, ev: &KeyEvent, tx: &mut Tx) -> bool {
    let preedit = desktop.widgets.project_filter_query.preedit().is_some();
    let Some(key) = ui::nav_key(ev, preedit, tx) else {
        return false;
    };
    if key == NavKey::Enter {
        tx.instant();
    }
    desktop.sidebar_project_filter_key(key, tx);
    true
}

fn filter_item(
    desktop: &Desktop,
    index: usize,
    option: ProjectFilterOption<'_>,
    highlighted: bool,
    theme: &Theme,
) -> PopupItem {
    let selected = desktop.model.sidebar.project_filter == option.to_filter();
    let (label, count, leading) = match option {
        ProjectFilterOption::All { count } => (
            "All projects",
            count,
            icon(&ui::FOLDER, ICON_MD)
                .color(if selected {
                    theme.accent_text
                } else {
                    theme.muted
                })
                .a11y_hidden(),
        ),
        ProjectFilterOption::Project { project, count } => (
            project.name.as_str(),
            count,
            ui::project_mark(Some(project), 16.0, theme),
        ),
        ProjectFilterOption::NoProject { count } => (
            "No project",
            count,
            icon(&ui::MESSAGE_SQUARE_DASHED, ICON_MD)
                .color(if selected {
                    theme.accent_text
                } else {
                    theme.faint
                })
                .a11y_hidden(),
        ),
    };
    let count = (count > 0).then(|| count.to_string());
    PopupItem::new(index.to_string(), label)
        .leading(leading.a11y_hidden())
        .label_with(ui::option_title(label, highlighted || selected, theme))
        .trailing(ui::option_trailing(count.as_deref(), selected, theme))
}

/// Display label and leading mark for the conditional active project filter
/// chip shown below Row 2.
pub(super) fn active_chip_parts<'a>(desktop: &'a Desktop, theme: &Theme) -> Option<(El, &'a str)> {
    match &desktop.model.sidebar.project_filter {
        ProjectFilter::All => None,
        ProjectFilter::NoProject => Some((ui::project_mark(None, ICON_MD, theme), "No project")),
        ProjectFilter::Project(path) => {
            let project = desktop.model.cache.project(path);
            let name = project.map_or(path.as_str(), |project| project.name.as_str());
            Some((ui::project_mark(project, ICON_MD, theme), name))
        }
    }
}
