//! Paged checkout ref search and worktree base selection.

use rune::{El, ScrollSpec, col};
use rune_kit::Placement;

use crate::{
    app::Desktop,
    model::{
        git::{BranchChoice, BranchChoiceAction, CARD_WIDTH, Popup},
        step_index,
    },
    theme::{S2, S4, Theme},
    ui,
    update::{GitMsg, NavKey},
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
            super::dispatch(s, GitMsg::Search(s.widgets.git_query.text.clone()), tx);
        })
        .build(&t.k)
        .key(crate::update::GIT_BRANCH_SEARCH);
    let mut shell = ui::combobox_shell("git-branch-scroll")
        .width(CARD_WIDTH)
        .nested(s.model.panels.details_open)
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
            .on_toggle_tx(|s: &mut Desktop, tx| super::dispatch(s, GitMsg::RemoteBase, tx))
            .build(&t.k),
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
                .virtual_rows_version((version, t.k.dark, busy))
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
                    s.dispatch_local(crate::update::Msg::Git(GitMsg::MoreBranches));
                    true
                }),
        )
}

fn choice_msg(action: &BranchChoiceAction) -> GitMsg {
    match action {
        BranchChoiceAction::Choose {
            name,
            upstream,
            create,
        } => GitMsg::ChooseBranch {
            name: name.clone(),
            upstream: upstream.clone(),
            create: *create,
        },
        BranchChoiceAction::MoreBranches => GitMsg::MoreBranches,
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
        .focus_ring_for(crate::update::GIT_BRANCH_SEARCH);
    if choice.key == "create-git-branch" {
        row = row.leading_icon(&ui::GIT_BRANCH_PLUS);
    }
    let msg = choice_msg(&choice.action);
    row.on_press_tx(move |s: &mut Desktop, tx| {
        super::dispatch(s, msg.clone(), tx);
    })
    .build(t)
}

fn on_key(s: &mut Desktop, event: &rune::KeyEvent, tx: &mut rune::Tx) -> bool {
    let preedit = s.widgets.git_query.preedit().is_some();
    let Some(key) = ui::nav_key(event, preedit, tx) else {
        return false;
    };
    if key == NavKey::Escape {
        super::dispatch(s, GitMsg::Popup(None), tx);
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
            let msg = choice_msg(&choice.action);
            super::dispatch(s, msg, tx);
            return true;
        }
        _ => return false,
    };
    let Some(key) = git.branch_choice_key(pos) else {
        return false;
    };
    super::dispatch(s, GitMsg::HighlightBranch(key.clone()), tx);
    tx.scroll_into_view(key);
    true
}
