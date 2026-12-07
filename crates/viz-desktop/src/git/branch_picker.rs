//! Paged checkout ref search and worktree base selection.

use rune::{El, ScrollSpec, col};
use rune_kit::Placement;

use crate::{
    app::Desktop,
    state::{
        git::{BranchChoice, BranchChoiceAction, CARD_WIDTH, Popup},
        step_index,
    },
    theme::{S2, S4, Theme},
    ui::{self, NavKey},
};

pub(super) fn mount(s: &Desktop, anchor: &str, t: &'static Theme, overlays: &mut Vec<El>) {
    if s.model.git.popup == Some(Popup::Branch) {
        picker(s, t).mount(
            anchor,
            Placement::BottomEnd,
            S4,
            "New worktree from branch",
            super::close_popup,
            t,
            overlays,
        );
    }
}

/// Branch combobox: the shared shell around a virtualized, paginated ref list.
fn picker(s: &Desktop, t: &'static Theme) -> ui::ComboboxShell {
    let git = &s.model.git;
    let count = git.branch_choice_count();
    let active = git.branch_target_key();
    let search = rune_kit::TextInput::new(&s.widgets.git_query)
        .placeholder("Search refs…")
        .leading_icon(&ui::SEARCH)
        .width(None)
        .plain()
        .active_descendant(active)
        .on_edit(|s: &mut Desktop| &mut s.widgets.git_query)
        .on_key(on_key)
        .on_change(|s: &mut Desktop, tx| {
            let query = s.widgets.git_query.text.clone();
            s.git_search(query, tx);
        })
        .build(&t.kit)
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
            t,
        ))
    } else {
        shell.list(branch_list(count, git.branches_rev, s.model.busy(), t))
    };
    shell = shell.footer(
        rune_kit::Switch::new(git.remote_base)
            .label("Start from remote")
            .on_toggle_tx(|s: &mut Desktop, tx| s.git_toggle_remote_base(tx))
            .build(&t.kit),
    );
    shell
}

fn branch_list(count: usize, version: u64, busy: bool, t: &'static Theme) -> El {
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
                    |s: &Desktop, i| {
                        s.model
                            .git
                            .branch_choice_key(i)
                            .unwrap_or_else(|| format!("branch-missing-{i}"))
                            .into()
                    },
                    move |s: &Desktop, i| {
                        s.model
                            .git
                            .branch_choice(i)
                            .map_or_else(rune::el, |choice| branch_row(s, &choice, t))
                    },
                )
                .virtual_rows_version((version, t.kit.dark, busy))
                .on_visible_rows(|s: &mut Desktop, visible| {
                    let Some(page) = &s.model.git.branches else {
                        return false;
                    };
                    if s.model.git.popup != Some(Popup::Branch)
                        || !s.model.connected()
                        || s.model.git.branch_request.is_some()
                        || page.next.is_none()
                        || visible.end < page.branches.len().div_ceil(2)
                    {
                        return false;
                    }
                    s.git_more_branches(None);
                    true
                }),
        )
}

fn apply_choice(s: &mut Desktop, action: &BranchChoiceAction, tx: &mut rune::Tx) {
    match action {
        BranchChoiceAction::Choose {
            name,
            upstream,
            create,
        } => s.git_choose_branch(name.clone(), upstream.as_deref(), *create, tx),
        BranchChoiceAction::MoreBranches => s.git_more_branches(Some(tx)),
    }
}

fn branch_row(s: &Desktop, choice: &BranchChoice, t: &Theme) -> El {
    let git = &s.model.git;
    let disabled = s.model.busy() && matches!(choice.action, BranchChoiceAction::Choose { .. });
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
    row.on_press_tx(move |s: &mut Desktop, tx| {
        apply_choice(s, &action, tx);
    })
    .build(t)
}

fn on_key(s: &mut Desktop, event: &rune::KeyEvent, tx: &mut rune::Tx) -> bool {
    let preedit = s.widgets.git_query.preedit().is_some();
    let Some(key) = ui::nav_key(event, preedit, tx) else {
        return false;
    };
    if key == NavKey::Escape {
        s.git_set_popup(None, Some(tx));
        tx.focus("draft", false);
        return true;
    }
    let git = &s.model.git;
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
            apply_choice(s, &choice.action, tx);
            return true;
        }
        _ => return false,
    };
    let Some(key) = git.branch_choice_key(pos) else {
        return false;
    };
    s.git_highlight_branch(key.clone(), tx);
    tx.scroll_into_view(key);
    true
}
