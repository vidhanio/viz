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
#[expect(
    clippy::too_many_lines,
    reason = "one project popover composes its search, list, and empty state"
)]
pub(super) fn popover(desktop: &Desktop, theme: &Theme, layer: &mut Vec<El>) {
    let model = &desktop.model;
    let options = home_project_options(model);
    let active_idx = model
        .composer
        .home_project
        .highlighted
        .min(options.len().saturating_sub(1));
    let active_key = (!options.is_empty()).then(|| ui::option_key(HOME_PROJECT_LIST, active_idx));

    let search = rune_kit::TextInput::new(&desktop.widgets.home_project_query)
        .placeholder("Search projects...")
        .leading_icon(&ui::SEARCH)
        .width(None)
        .plain()
        .label("Search projects")
        .active_descendant(active_key)
        .on_edit(|desktop: &mut Desktop| &mut desktop.widgets.home_project_query)
        .on_change(|desktop: &mut Desktop, tx| {
            let query = desktop.widgets.home_project_query.text.clone();
            desktop.home_project_query_changed(query, tx);
        })
        .on_key(on_project_key)
        .build(&theme.kit)
        .key(HOME_PROJECT_SEARCH);

    let current_path = model.project_path();
    let remote_env = model
        .connection
        .environment
        .as_deref()
        .filter(|env| !model.is_local_env(env));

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
                theme,
            )
        })
        .collect();
    let list = PopupList::new(HOME_PROJECT_LIST, "")
        .label("Projects")
        .items(items)
        .active(Some(active_idx))
        .on_active(|desktop: &mut Desktop, index| {
            desktop.home_project_hover(index);
        })
        .on_choose(move |desktop: &mut Desktop, id, tx| {
            let Some(path) = id.parse::<usize>().ok().and_then(|i| paths.get(i)) else {
                return;
            };
            desktop.choose_draft_project(path.as_deref(), tx);
        });

    let shell = ui::combobox_shell(HOME_PROJECT_LIST)
        .width(PROJECT_PICKER_WIDTH)
        .search(search);
    let shell = if empty {
        shell.empty(ui::list_status("No matching projects", false, theme))
    } else {
        shell.list(ui::option_list(list, COMPACT_ROW, 240.0, theme))
    };
    shell
        .footer(add_project_row(theme))
        .label("Choose project")
        .mount(
            &ui::ShellAnchor {
                key: PROJECT_TRIGGER_KEY,
                placement: Placement::Bottom,
                gap: S6,
            },
            close_project_picker,
            theme,
            layer,
        );
}

/// The footer row that opens the folder picker to add a project.
fn add_project_row(theme: &Theme) -> El {
    ui::list_row("home-project-add", "Add project")
        .leading_icon(&ui::FOLDER_PLUS)
        .on_press_tx(|desktop: &mut Desktop, tx| {
            desktop.close_home_project_picker(Some(tx));
            desktop.project_pick_folder(crate::state::projects::Destination::Add, tx);
        })
        .build(theme)
}

#[expect(
    clippy::too_many_arguments,
    reason = "one project row composes its name, path, and session count"
)]
fn picker_item(
    index: usize,
    option: HomeProjectOption<'_>,
    current_path: Option<&str>,
    remote_env: Option<&str>,
    highlighted: bool,
    theme: &Theme,
) -> PopupItem {
    match option {
        HomeProjectOption::NoProject => {
            let selected = current_path.is_none();
            PopupItem::new(index.to_string(), "No project")
                .leading(
                    icon(&ui::MESSAGE_SQUARE_DASHED, ICON_MD)
                        .color(if selected {
                            theme.accent_text
                        } else {
                            theme.faint
                        })
                        .a11y_hidden(),
                )
                .label_with(ui::option_title(
                    "No project",
                    highlighted || selected,
                    theme,
                ))
                .trailing(ui::option_trailing(None, selected, theme))
        }
        HomeProjectOption::Project(project) => {
            let selected = current_path == Some(project.path.as_str());
            let mut trailing = row().gap(S4).center_y();
            if let Some(env) = remote_env {
                trailing = trailing.child(
                    rune_kit::Badge::new(env)
                        .variant(rune_kit::BadgeVariant::Subtle)
                        .build(&theme.kit)
                        .a11y_hidden(),
                );
            }
            trailing = trailing.child(ui::option_trailing(None, selected, theme));

            PopupItem::new(index.to_string(), &project.name)
                .leading(ui::project_mark(Some(project), 16.0, theme))
                .label_with(ui::option_title(
                    &project.name,
                    highlighted || selected,
                    theme,
                ))
                .trailing(trailing)
        }
    }
}

fn close_project_picker(desktop: &mut Desktop) {
    desktop.close_home_project_picker(None);
}

fn on_project_key(desktop: &mut Desktop, ev: &KeyEvent, tx: &mut Tx) -> bool {
    let preedit = desktop.widgets.home_project_query.preedit().is_some();
    let Some(key) = ui::nav_key(ev, preedit, tx) else {
        return false;
    };
    desktop.home_project_key(key, tx);
    true
}
