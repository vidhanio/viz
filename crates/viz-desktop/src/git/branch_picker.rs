//! Paged checkout ref search and worktree base selection.

use rune::{El, ScrollSpec, col};
use rune_kit_core::Placement;

use crate::{
    app::Desktop,
    state::{
        git::{BranchChoice, BranchChoiceAction, CARD_WIDTH, Popup},
        step_index,
    },
    theme::{S2, S4, Theme},
    ui::{self, NavKey},
};

pub(super) fn mount(
    desktop: &Desktop,
    anchor: &str,
    theme: &'static Theme,
    overlays: &mut Vec<El>,
) {
    if desktop.model.git.popup == Some(Popup::Branch) {
        picker(desktop, theme)
            .label("New worktree from branch")
            .mount(
                &ui::ShellAnchor {
                    key: anchor,
                    placement: Placement::BottomEnd,
                    gap: S4,
                },
                super::close_popup,
                theme,
                overlays,
            );
    }
}

/// Branch combobox: the shared shell around a virtualized, paginated ref list.
fn picker(desktop: &Desktop, theme: &'static Theme) -> ui::ComboboxShell {
    let git = &desktop.model.git;
    let count = git.branch_choice_count();
    let active = git.branch_target_key();
    let search = rune_kit_core::TextInput::new(&desktop.widgets.git_query)
        .placeholder("Search refs…")
        .leading_icon(&ui::SEARCH)
        .width(None)
        .plain()
        .active_descendant(active)
        .on_edit(|desktop: &mut Desktop| &mut desktop.widgets.git_query)
        .on_key(on_key)
        .on_change(|desktop: &mut Desktop, tx| {
            let query = desktop.widgets.git_query.text.clone();
            desktop.git_search(query, tx);
        })
        .build(&theme.kit)
        .key(super::GIT_BRANCH_SEARCH);
    let mut shell = ui::combobox_shell("git-branch-scroll")
        .width(CARD_WIDTH)
        .search(search);
    shell = if count == 0 {
        let loading = git.branches.is_none() && git.error.is_none();
        let label = if loading {
            "Loading refs…"
        } else {
            "No refs found"
        };
        shell.empty(ui::list_status(
            git.error.as_deref().unwrap_or(label),
            loading,
            theme,
        ))
    } else {
        shell.list(branch_list(
            count,
            git.branches_rev,
            desktop.model.busy(),
            theme,
        ))
    };
    shell = shell.footer(
        rune_kit_core::Switch::new(git.remote_base)
            .label("Start from remote")
            .on_toggle_tx(|desktop: &mut Desktop, tx| desktop.git_toggle_remote_base(tx))
            .build(&theme.kit),
    );
    shell
}

fn branch_list(count: usize, version: u64, busy: bool, theme: &'static Theme) -> El {
    col()
        .key("git-branch-scroll")
        .w_full()
        .max_h(224.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .scroll_fade(rune::ScrollFade::strength(crate::theme::S16).linear())
        .scroll_anchor()
        .child(
            col()
                .key("git-branch-list")
                .w_full()
                .padding(ui::MENU_INSET)
                .gap(S2)
                .growth(rune::GrowthSpec::default())
                .virtual_rows(
                    count,
                    28.0,
                    |desktop: &Desktop, i| {
                        desktop
                            .model
                            .git
                            .branch_choice_key(i)
                            .unwrap_or_else(|| format!("branch-missing-{i}"))
                            .into()
                    },
                    move |desktop: &Desktop, i| {
                        desktop
                            .model
                            .git
                            .branch_choice(i)
                            .map_or_else(rune::el, |choice| branch_row(desktop, &choice, theme))
                    },
                )
                .virtual_rows_version((version, theme.kit.dark, busy))
                .on_visible_rows(|desktop: &mut Desktop, visible| {
                    let Some(page) = &desktop.model.git.branches else {
                        return false;
                    };
                    if desktop.model.git.popup != Some(Popup::Branch)
                        || !desktop.model.connected()
                        || desktop.model.core.catalog().paging()
                        || page.next.is_none()
                        || visible.end < page.branches.len().div_ceil(2)
                    {
                        return false;
                    }
                    desktop.git_more_branches(None);
                    true
                }),
        )
}

fn apply_choice(desktop: &mut Desktop, action: &BranchChoiceAction, tx: &mut rune::Tx) {
    match action {
        BranchChoiceAction::Choose {
            name,
            upstream,
            create,
        } => desktop.git_choose_branch(name.clone(), upstream.as_deref(), *create, tx),
        BranchChoiceAction::MoreBranches => desktop.git_more_branches(Some(tx)),
    }
}

fn branch_row(desktop: &Desktop, choice: &BranchChoice, theme: &Theme) -> El {
    let git = &desktop.model.git;
    let disabled =
        desktop.model.busy() && matches!(choice.action, BranchChoiceAction::Choose { .. });
    let highlighted = git.branch_highlight.as_ref().map_or_else(
        || git.branch_choice_key(0).as_ref() == Some(&choice.key),
        |key| *key == choice.key,
    );
    let mut row = ui::list_row(&choice.key, &choice.title)
        .density(ui::RowDensity::Compact)
        .detail(choice.tag)
        .highlighted(highlighted)
        .selected(choice.tag == "current")
        .disabled(disabled)
        .focus_ring_for(super::GIT_BRANCH_SEARCH);
    if choice.key == "create-git-branch" {
        row = row.leading_icon(&ui::GIT_BRANCH_PLUS);
    }
    let action = choice.action.clone();
    row.on_press(move |desktop: &mut Desktop, tx: &mut rune::Tx| {
        apply_choice(desktop, &action, tx);
    })
    .build(theme)
}

fn on_key(desktop: &mut Desktop, event: &rune::KeyEvent, tx: &mut rune::Tx) -> bool {
    let preedit = desktop.widgets.git_query.preedit().is_some();
    let Some(key) = ui::nav_key(event, preedit, tx) else {
        return false;
    };
    if key == NavKey::Escape {
        desktop.git_set_popup(None, Some(tx));
        tx.focus("draft", false);
        return true;
    }
    let git = &desktop.model.git;
    let count = git.branch_choice_count();
    if count == 0 {
        return false;
    }
    let active = git
        .branch_highlight
        .as_deref()
        .and_then(|target| {
            (0..count).position(|idx| git.branch_choice_key(idx).as_deref() == Some(target))
        })
        .or(Some(0));
    let pos = match key {
        NavKey::Down | NavKey::Up => {
            let Some(pos) = step_index(active, count, key == NavKey::Down) else {
                return false;
            };
            pos
        }
        NavKey::Enter => {
            let Some(pos) = active else {
                return false;
            };
            let Some(choice) = git.branch_choice(pos) else {
                return false;
            };
            apply_choice(desktop, &choice.action, tx);
            return true;
        }
        NavKey::Left | NavKey::Right | NavKey::Tab | NavKey::Escape => return false,
    };
    let Some(key) = git.branch_choice_key(pos) else {
        return false;
    };
    desktop.git_highlight_branch(key.clone(), tx);
    tx.scroll_into_view(key);
    true
}
