//! Searchable Home hero Project Picker combobox popover (`288px` flat
//! `combobox_shell` with remote environment badge, `"No project"`, and
//! `"Add project"` footer).

use std::rc::Rc;

use rune::{El, KeyEvent, Tx, icon, row};
use rune_kit::{Placement, PopupItem, PopupList};

use super::PROJECT_TRIGGER_KEY;
use crate::{
    app::{Desktop, HOME_PROJECT_LIST, HOME_PROJECT_SEARCH},
    state::{HomeProjectOption, home_project_options},
    theme::{ICON_MD, S4, S6, Theme},
    ui,
};

/// Width of the Home hero Project Picker combobox popup (`w-72` = `288pt`).
const PROJECT_PICKER_WIDTH: f32 = 288.0;
/// Height of a project row, as compact list rows elsewhere.
const COMPACT_ROW: f32 = 28.0;

/// Mounts the searchable Home hero Project Picker combobox popover anchored
/// beneath [`PROJECT_TRIGGER_KEY`].
pub(super) fn popover(s: &Desktop, t: &Theme, layer: &mut Vec<El>) {
    let m = &s.model;
    let options = home_project_options(m);
    let active_idx = m
        .composer
        .home_project
        .highlighted
        .min(options.len().saturating_sub(1));
    let active_key = (!options.is_empty()).then(|| ui::option_key(HOME_PROJECT_LIST, active_idx));

    let search = rune_kit::TextInput::new(&s.widgets.home_project_query)
        .placeholder("Search projects...")
        .leading_icon(&ui::SEARCH)
        .width(None)
        .plain()
        .label("Search projects")
        .active_descendant(active_key)
        .on_edit(|s: &mut Desktop| &mut s.widgets.home_project_query)
        .on_change(|s: &mut Desktop, tx| {
            let query = s.widgets.home_project_query.text.clone();
            s.home_project_query_changed(query, tx);
        })
        .on_key(on_project_key)
        .build(&t.kit)
        .key(HOME_PROJECT_SEARCH);

    let current_path = m.project_path();
    let remote_env = m
        .connection
        .environment
        .as_deref()
        .filter(|env| !m.is_local_env(env));

    let paths: Rc<[Option<String>]> = options.iter().map(|option| option.path()).collect();
    let empty = options.is_empty();
    let items: Vec<PopupItem> = options
        .into_iter()
        .enumerate()
        .map(|(index, option)| {
            picker_item(
                index,
                option,
                current_path,
                remote_env,
                index == active_idx,
                t,
            )
        })
        .collect();
    let list = PopupList::new(HOME_PROJECT_LIST, "")
        .label("Projects")
        .items(items)
        .active(Some(active_idx))
        .on_active(|s: &mut Desktop, index| {
            s.home_project_hover(index);
        })
        .on_choose(move |s: &mut Desktop, id, tx| {
            let Some(path) = id.parse::<usize>().ok().and_then(|i| paths.get(i)) else {
                return;
            };
            s.choose_draft_project(path.as_deref(), tx);
        });

    let shell = ui::combobox_shell(HOME_PROJECT_LIST)
        .width(PROJECT_PICKER_WIDTH)
        .search(search);
    let shell = if empty {
        shell.empty(ui::list_status("No matching projects", false, t))
    } else {
        shell.list(ui::option_list(list, COMPACT_ROW, 240.0, t))
    };
    shell.footer(add_project_row(t)).mount(
        PROJECT_TRIGGER_KEY,
        Placement::Bottom,
        S6,
        "Choose project",
        close_project_picker,
        t,
        layer,
    );
}

/// The footer row that opens the folder picker to add a project.
fn add_project_row(t: &Theme) -> El {
    ui::list_row("home-project-add", "Add project")
        .leading_icon(&ui::FOLDER_PLUS)
        .on_press_tx(|s: &mut Desktop, tx| {
            s.close_home_project_picker(Some(tx));
            s.project_pick_folder(crate::state::projects::Destination::Add, tx);
        })
        .build(t)
}

fn picker_item(
    index: usize,
    option: HomeProjectOption<'_>,
    current_path: Option<&str>,
    remote_env: Option<&str>,
    highlighted: bool,
    t: &Theme,
) -> PopupItem {
    match option {
        HomeProjectOption::NoProject => {
            let selected = current_path.is_none();
            PopupItem::new(index.to_string(), "No project")
                .leading(
                    icon(&ui::MESSAGE_SQUARE_DASHED, ICON_MD)
                        .color(if selected { t.accent_text } else { t.faint })
                        .a11y_hidden(),
                )
                .label_with(ui::option_title("No project", highlighted || selected, t))
                .trailing(ui::option_trailing(None, selected, t))
        }
        HomeProjectOption::Project(project) => {
            let selected = current_path == Some(project.path.as_str());
            let mut trailing = row().gap(S4).center_y();
            if let Some(env) = remote_env {
                trailing = trailing.child(
                    rune_kit::Badge::new(env)
                        .variant(rune_kit::BadgeVariant::Subtle)
                        .build(&t.kit)
                        .a11y_hidden(),
                );
            }
            trailing = trailing.child(ui::option_trailing(None, selected, t));

            PopupItem::new(index.to_string(), &project.name)
                .leading(ui::project_mark(Some(project), 16.0, t))
                .label_with(ui::option_title(&project.name, highlighted || selected, t))
                .trailing(trailing)
        }
    }
}

fn close_project_picker(s: &mut Desktop) {
    s.close_home_project_picker(None);
}

fn on_project_key(s: &mut Desktop, ev: &KeyEvent, tx: &mut Tx) -> bool {
    let preedit = s.widgets.home_project_query.preedit().is_some();
    let Some(key) = ui::nav_key(ev, preedit, tx) else {
        return false;
    };
    s.home_project_key(key, tx);
    true
}
