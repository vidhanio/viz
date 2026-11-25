//! Paged checkout ref search and worktree base selection.

use rune::{El, ScrollSpec, col, row, text};
use rune_kit::Placement;

use crate::{
    app::Desktop,
    model::git::{BranchChoice, BranchChoiceAction, CARD_WIDTH, Popup},
    theme::{S2, S4, S6, S8, S12, Theme},
    ui,
    update::GitMsg,
};

const ANCHOR: &str = "git-branch-trigger";

pub fn view(s: &Desktop, t: &'static Theme, overlays: &mut Vec<El>) -> El {
    let git = &s.model.git;
    let current = git
        .status
        .as_ref()
        .and_then(|status| status.branch.as_deref());
    let open = git.popup == Some(Popup::Branch);
    let trigger = ui::list_row(ANCHOR, current.unwrap_or("Detached HEAD"))
        .leading_icon(&ui::GIT_BRANCH)
        .detail("Branch")
        .disabled(!s.model.connected() || s.model.busy() || git.busy)
        .on_press_tx(|s: &mut Desktop, tx| {
            s.widgets.git_query = rune::TextEdit::new("");
            super::toggle_popup(s, Popup::Branch, tx);
            tx.focus_when_shown("git-branch-search", false);
        })
        .build(t);
    if open {
        overlays.push(
            rune_kit::popover::anchored(
                &t.overlay,
                ui::popover_frame("git-branches", CARD_WIDTH, t).child(contents(s, t)),
                ANCHOR,
                Placement::BottomEnd,
                S4,
            )
            .modal(true, super::close_popup),
        );
    }
    trigger
}

fn contents(s: &Desktop, t: &'static Theme) -> El {
    let git = &s.model.git;
    let choices = &git.branch_choices;
    let active = git
        .branch_highlight
        .as_ref()
        .filter(|key| choices.iter().any(|choice| choice.key == **key))
        .cloned();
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
        .key("git-branch-search");
    let list = if choices.is_empty() {
        let label = if git.branches.is_some() {
            "No refs found"
        } else {
            "Loading refs…"
        };
        text(git.error.as_deref().unwrap_or(label))
            .font(t.small)
            .color(t.muted)
            .padding(S12)
    } else {
        branch_list(choices.len(), git.branch_choices_rev, t)
    };
    let mut body = col()
        .w_full()
        .child(row().w_full().px(S6).py(S4).child(search))
        .child(ui::rule(t))
        .child(list);
    if git.new_worktree {
        body = body.child(ui::rule(t)).child(
            row().w_full().px(S8).py(S6).child(
                rune_kit::Switch::new(git.remote_base)
                    .label("Start from remote")
                    .description("Use the tracked remote branch or the matching branch on origin")
                    .on_toggle_tx(|s: &mut Desktop, tx| super::dispatch(s, GitMsg::RemoteBase, tx))
                    .build(&t.k),
            ),
        );
    }
    body
}

fn branch_list(count: usize, version: u64, t: &'static Theme) -> El {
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
                            .branch_choices
                            .get(i)
                            .map_or_else(|| format!("branch-missing-{i}"), |c| c.key.clone())
                            .into()
                    },
                    move |s: &Desktop, i| {
                        s.model
                            .git
                            .branch_choices
                            .get(i)
                            .map_or_else(rune::el, |choice| branch_row(s, choice, t))
                    },
                )
                .virtual_rows_version(version)
                .on_visible_rows(|s: &mut Desktop, visible| {
                    let Some(page) = &s.model.git.branches else {
                        return false;
                    };
                    if s.model.git.popup != Some(Popup::Branch)
                        || !s.model.connected()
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
    let mut row = ui::list_row(&choice.key, &choice.title)
        .density(ui::RowDensity::Compact)
        .detail(choice.tag)
        .highlighted(s.model.git.branch_highlight.as_ref() == Some(&choice.key))
        .selected(choice.tag == "current")
        .disabled(choice.disabled);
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
    use rune::Key;
    if event.mods.ctrl
        || event.mods.cmd
        || event.mods.alt
        || event.mods.shift
        || event.mods.logo
        || s.widgets.git_query.preedit().is_some()
    {
        return false;
    }
    let git = &s.model.git;
    let enabled: Vec<usize> = git
        .branch_choices
        .iter()
        .enumerate()
        .filter_map(|(idx, choice)| (!choice.disabled).then_some(idx))
        .collect();
    let active = enabled
        .iter()
        .position(|&idx| git.branch_highlight.as_ref() == Some(&git.branch_choices[idx].key));
    let count = enabled.len();
    if count == 0 {
        return false;
    }
    let pos = match event.key {
        Key::Down => active.map_or(0, |i| (i + 1).min(count - 1)),
        Key::Up => active.map_or(count - 1, |i| i.saturating_sub(1)),
        Key::Enter if !tx.key_repeat() => {
            let Some(pos) = active else {
                return false;
            };
            let msg = choice_msg(&git.branch_choices[enabled[pos]].action);
            super::dispatch(s, msg, tx);
            return true;
        }
        _ => return false,
    };
    let key = git.branch_choices[enabled[pos]].key.clone();
    super::dispatch(s, GitMsg::HighlightBranch(key.clone()), tx);
    tx.scroll_into_view(key);
    true
}
