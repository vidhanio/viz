//! Project Filter Combobox anchored below the sidebar filter button.
//!
//! Lists `"All projects"`, pinned projects first (sorted alphabetically),
//! remaining registered projects, and `"No project"`, with search filtering,
//! thread counts, project monograms/icons, and keyboard navigation.

use std::rc::Rc;

use rune::{El, KeyEvent, Tx, icon};
use rune_kit::{Placement, PopupItem, PopupList};

use crate::{
    app::Desktop,
    model::{ProjectFilter, ProjectFilterOption, project_filter_options},
    theme::{ICON_MD, S6, Theme},
    ui,
    update::{Msg, NavKey, PROJECT_FILTER_INPUT, PROJECT_FILTER_LIST, SidebarMsg},
};

/// Element key of the Row 2 filter trigger button used as the combobox anchor.
pub(super) const FILTER_TRIGGER_KEY: &str = "sidebar-project-filter-trigger";
const COMBOBOX_WIDTH: f32 = 248.0;
/// Height of a project row, as compact list rows elsewhere.
const COMPACT_ROW: f32 = 28.0;

/// Mounts the searchable project filter combobox into `layer` while open.
pub(super) fn combobox(s: &Desktop, now: i64, t: &Theme, layer: &mut Vec<El>) {
    let m = &s.model;
    if !m.sidebar.filter_open {
        return;
    }
    let options = project_filter_options(m, now);
    let active_idx = m.sidebar.filter_active.min(options.len().saturating_sub(1));
    let active_key = (!options.is_empty()).then(|| ui::option_key(PROJECT_FILTER_LIST, active_idx));

    let search = {
        let input = rune_kit::TextInput::new(&s.widgets.project_filter_query)
            .placeholder("Search projects…")
            .leading_icon(&ui::SEARCH)
            .width(None)
            .plain()
            .label("Filter by project")
            .active_descendant(active_key)
            .on_edit(|s: &mut Desktop| &mut s.widgets.project_filter_query)
            .on_change(|s: &mut Desktop, tx: &mut Tx| {
                let query = s.widgets.project_filter_query.text.clone();
                s.dispatch(
                    Msg::Sidebar(SidebarMsg::ProjectFilterQueryChanged(query)),
                    tx,
                );
            })
            .on_key(move |s: &mut Desktop, ev: &KeyEvent, tx: &mut Tx| {
                on_filter_key(s, ev, now, tx)
            });
        if s.widgets.project_filter_query.text.is_empty() {
            input
        } else {
            input
                .clear_button()
                .on_action(|s: &mut Desktop, tx: &mut Tx| {
                    s.widgets.project_filter_query.clear();
                    s.dispatch(
                        Msg::Sidebar(SidebarMsg::ProjectFilterQueryChanged(String::new())),
                        tx,
                    );
                })
        }
    }
    .build(&t.k)
    .key(PROJECT_FILTER_INPUT);

    let filters: Rc<[ProjectFilter]> = options.iter().map(|option| option.to_filter()).collect();
    let empty = options.is_empty();
    let items: Vec<PopupItem> = options
        .into_iter()
        .enumerate()
        .map(|(index, option)| filter_item(s, index, option, index == active_idx, t))
        .collect();
    let list = PopupList::new(PROJECT_FILTER_LIST, "")
        .label("Projects")
        .items(items)
        .active(Some(active_idx))
        .on_active(|s: &mut Desktop, index| {
            s.dispatch_local(Msg::Sidebar(SidebarMsg::ProjectFilterHover(index)));
        })
        .on_choose(move |s: &mut Desktop, id, tx| {
            let Some(filter) = id.parse::<usize>().ok().and_then(|i| filters.get(i)) else {
                return;
            };
            tx.instant();
            s.dispatch(
                Msg::Sidebar(SidebarMsg::SetProjectFilter(filter.clone())),
                tx,
            );
        });

    let shell = ui::combobox_shell(PROJECT_FILTER_LIST)
        .width(COMBOBOX_WIDTH)
        .search(search);
    let shell = if empty {
        shell.empty(ui::list_status("No matching projects", false, t))
    } else {
        shell.list(ui::option_list(list, COMPACT_ROW, 280.0, t))
    };
    shell.mount(
        FILTER_TRIGGER_KEY,
        Placement::BottomStart,
        S6,
        "Filter by project",
        close,
        t,
        layer,
    );
}

fn close(s: &mut Desktop) {
    s.dispatch_local(Msg::Sidebar(SidebarMsg::CloseProjectFilter));
}

fn on_filter_key(s: &mut Desktop, ev: &KeyEvent, now: i64, tx: &mut Tx) -> bool {
    let preedit = s.widgets.project_filter_query.preedit().is_some();
    let Some(key) = ui::nav_key(ev, preedit, tx) else {
        return false;
    };
    if key == NavKey::Enter {
        tx.instant();
    }
    s.dispatch(Msg::Sidebar(SidebarMsg::ProjectFilterKey { key, now }), tx);
    true
}

fn filter_item(
    s: &Desktop,
    index: usize,
    option: ProjectFilterOption<'_>,
    highlighted: bool,
    t: &Theme,
) -> PopupItem {
    let selected = s.model.sidebar.project_filter == option.to_filter();
    let (label, count, leading) = match option {
        ProjectFilterOption::All { count } => (
            "All projects",
            count,
            icon(&ui::FOLDER, ICON_MD)
                .color(if selected { t.accent_text } else { t.muted })
                .a11y_hidden(),
        ),
        ProjectFilterOption::Project { project, count } => (
            project.name.as_str(),
            count,
            ui::project_mark(Some(project), 16.0, t),
        ),
        ProjectFilterOption::NoProject { count } => (
            "No project",
            count,
            icon(&ui::MESSAGE_SQUARE_DASHED, ICON_MD)
                .color(if selected { t.accent_text } else { t.faint })
                .a11y_hidden(),
        ),
    };
    let count = (count > 0).then(|| count.to_string());
    PopupItem::new(index.to_string(), label)
        .leading(leading.a11y_hidden())
        .label_with(ui::option_title(label, highlighted || selected, t))
        .trailing(ui::option_trailing(count.as_deref(), selected, t))
}

/// Display label and leading mark for the conditional active project filter
/// chip shown below Row 2.
pub(super) fn active_chip_parts<'a>(s: &'a Desktop, t: &Theme) -> Option<(El, &'a str)> {
    match &s.model.sidebar.project_filter {
        ProjectFilter::All => None,
        ProjectFilter::NoProject => Some((ui::project_mark(None, ICON_MD, t), "No project")),
        ProjectFilter::Project(path) => {
            let project = s.model.cache().project(path);
            let name = project.map_or(path.as_str(), |p| p.name.as_str());
            Some((ui::project_mark(project, ICON_MD, t), name))
        }
    }
}
