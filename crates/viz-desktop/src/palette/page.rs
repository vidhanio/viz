//! Nested command palette pages and keyboard navigation.

use rune::{El, Key, ScrollSpec, col, row, text};

use super::{FIELD, LIST, LIST_HEIGHT, query_input};
use crate::{
    app::Desktop,
    projects,
    state::projects::ProjectAction,
    theme::{S8, S16, Size, Theme},
    ui,
};

#[expect(
    clippy::too_many_lines,
    reason = "the project page composes its breadcrumb, list, and footer as one surface"
)]
pub(super) fn mount(
    desktop: &Desktop,
    page: &crate::state::projects::ProjectPage,
    theme: &Theme,
    layer: &mut Vec<El>,
) {
    use crate::{
        motion::{Switch, TRAVEL_TITLE},
        state::projects::{ProjectReply, ProjectView},
    };
    let options = projects::options(&desktop.model, page);
    let choices: Vec<_> = options
        .iter()
        .enumerate()
        .filter_map(|(i, row)| row.action().map(|action| (i, action)))
        .collect();
    let active = page
        .active
        .filter(|active| choices.iter().any(|(i, _)| i == active));
    let count = options.len();
    let list_children: Vec<El> = options
        .into_iter()
        .enumerate()
        .map(|(i, option)| option.build(i, Some(i) == active, theme))
        .collect();
    let list = col()
        .key(LIST)
        .role("listbox")
        .label(page.view.title())
        .max_h(LIST_HEIGHT)
        .min_h(0.0)
        .w_full()
        .padding(S8)
        .gap(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .scroll_edge_fade(S16)
        .instant_changes()
        .children(list_children);
    let submit = projects::submit(page)
        .filter(|_| !page.pending())
        .map(|(_, action, _)| action);
    let completion = match &page.data {
        Some(ProjectReply::Folders(data)) if !page.pending() => data.completion.clone(),
        _ => None,
    };
    let is_folder = matches!(page.view, ProjectView::Folders);
    let field = project_input(
        desktop,
        page.view.placeholder(),
        ProjectInput {
            choices,
            active,
            submit,
            completion,
            is_folder,
            input_disabled: page.write_pending(),
        },
        theme,
    );
    let mut view = col()
        .gap(S8)
        .pb(S8)
        .child(header(page.view.title(), theme))
        .child(ui::rule(theme));
    view = view.child(row().key("field").px(S8).child(field));
    view = view.child(projects::context(page, count, theme).key("context"));
    if count > 0 {
        view = view.child(list);
    }
    if let Some(footer) = projects::footer(page, theme) {
        view = view.child(row().key("footer").px(S16).child(footer));
    }
    view = view
        .child(ui::rule(theme).key("legend-rule"))
        .child(legend(is_folder, theme).key("legend"));
    let pages = &desktop.model.palette.pages;
    let switch = if pages.backwards {
        Switch::Out
    } else {
        Switch::Into
    };
    super::sheet(
        |desktop: &mut Desktop| desktop.palette_close(None),
        [col().child_exit(switch.view_exit(TRAVEL_TITLE)).child(
            view.key(format!("palette-view-{}", pages.revision))
                .transition(switch.view_enter(TRAVEL_TITLE)),
        )],
        theme,
        layer,
    );
}

struct ProjectInput {
    choices: Vec<(usize, ProjectAction)>,
    active: Option<usize>,
    submit: Option<ProjectAction>,
    completion: Option<String>,
    is_folder: bool,
    input_disabled: bool,
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "rune::Key covers the whole keyboard; this input intercepts only navigation keys"
)]
#[expect(
    clippy::too_many_lines,
    reason = "the project input composes its field, legend, and key handling"
)]
fn project_input(desktop: &Desktop, placeholder: &str, input: ProjectInput, theme: &Theme) -> El {
    let ProjectInput {
        choices,
        active,
        submit,
        completion,
        is_folder,
        input_disabled,
    } = input;
    query_input(desktop, placeholder)
        .plain()
        .disabled(input_disabled)
        .active_descendant(active.map(projects::option_key))
        .on_key(move |desktop: &mut Desktop, ev, tx| {
            if desktop.widgets.palette_query.preedit().is_some() {
                return false;
            }
            match ev.key {
                Key::Backspace
                    if desktop.widgets.palette_query.text.is_empty()
                        && !tx.key_repeat()
                        && !ev.mods.ctrl
                        && !ev.mods.cmd
                        && !ev.mods.alt
                        && !ev.mods.shift =>
                {
                    desktop.project_back(tx);
                    true
                }
                Key::Enter if !tx.key_repeat() => {
                    let highlighted = (!ev.mods.ctrl && !ev.mods.cmd)
                        .then(|| choices.iter().find(|(i, _)| Some(*i) == active))
                        .flatten();
                    let next = highlighted
                        .map(|(_, action)| action.clone())
                        .or_else(|| submit.clone())
                        .or_else(|| choices.first().map(|(_, action)| action.clone()));
                    next.is_some_and(|action| {
                        desktop.project_action(action, tx);
                        true
                    })
                }
                Key::Tab if is_folder && !ev.mods.shift => {
                    let folder = choices
                        .iter()
                        .find(|(i, _)| Some(*i) == active)
                        .map(|(_, action)| action.clone())
                        .or_else(|| completion.clone().map(ProjectAction::Browse));
                    folder.is_some_and(|action| {
                        desktop.project_action(action, tx);
                        true
                    })
                }
                Key::Up | Key::Down if !choices.is_empty() => {
                    let n = choices.len();
                    let index =
                        active.and_then(|active| choices.iter().position(|(i, _)| *i == active));
                    let down = ev.key == Key::Down;
                    let next = index.map_or(if down { 0 } else { n - 1 }, |i| {
                        if down { (i + 1) % n } else { (i + n - 1) % n }
                    });
                    desktop.project_highlight(choices[next].0, tx);
                    true
                }
                _ => false,
            }
        })
        .build(&theme.overlay)
        .key(FIELD)
}

fn legend(folder: bool, theme: &Theme) -> El {
    let mut hints: Vec<(&[&str], &str)> = vec![
        (&["↑", "↓"], "Navigate"),
        (&["↵"], "Select"),
        (&["⌫"], "Back"),
    ];
    if folder {
        hints.push((&["Tab"], "Complete"));
    }
    hints.push((&["Esc"], "Close"));
    ui::hint_bar(hints, None, false, theme)
}

fn header(title: &str, theme: &Theme) -> El {
    let back = rune_kit_core::IconButton::new(&ui::ARROW_LEFT)
        .help("Back")
        .variant(rune_kit_core::IconButtonVariant::Ghost)
        .control_size(Size::Compact.kit())
        .on_press(|desktop: &mut Desktop, tx: &mut rune::Tx| desktop.project_back(tx))
        .build(&theme.overlay);
    row()
        .px(S8)
        .gap(S8)
        .h(Size::Large.height())
        .center_y()
        .child(back)
        .child(text(title).font(theme.ui_medium).color(theme.text))
}
