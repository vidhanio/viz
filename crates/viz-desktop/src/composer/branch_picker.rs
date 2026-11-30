//! Searchable branch / base-ref combobox for the Home bottom Context Strip,
//! reusing cached project checkouts.

use std::rc::Rc;

use rune::{El, KeyEvent, Tx};
use rune_kit::{Placement, PopupItem, PopupList};
use viz_client::protocol::{GitBranch, Project, WorktreeTarget};

use super::context_strip::{close_picker, strip_pill};
use crate::{
    app::Desktop,
    model::{NewThread, Picker, draft_branch_options, worktree_label},
    theme::{S6, Theme},
    ui,
    update::{ComposerMsg, DRAFT_BRANCH_LIST, DRAFT_BRANCH_SEARCH, Msg, SelectionMsg},
};

const BRANCH_POPOVER_WIDTH: f32 = 280.0;
/// Height of a branch row, as compact list rows elsewhere.
const COMPACT_ROW: f32 = 28.0;

/// Renders the Branch / Base-ref selector pill in the Home Context Strip and
/// mounts its searchable combobox popover when open.
pub(super) fn selector(
    s: &Desktop,
    draft: Option<&NewThread>,
    project: &Project,
    compact: bool,
    t: &Theme,
    layer: &mut Vec<El>,
) -> El {
    const TRIGGER: &str = "draft-branch-trigger";
    let m = &s.model;
    let sending = m.launch_sending();
    let open = m.composer.open_picker == Some(Picker::DraftBranch) && !sending;
    let checkouts = m.checkouts(&project.path);
    let is_new_worktree =
        draft.is_some_and(|d| matches!(d.worktree, Some(WorktreeTarget::New { .. })));
    let remote_base = draft.is_some_and(|d| d.remote_base);
    let current_ref = match draft.and_then(|d| d.worktree.as_ref()) {
        Some(WorktreeTarget::New { base, .. }) => base.as_deref().or(project.branch.as_deref()),
        Some(WorktreeTarget::Existing { path }) => {
            let name = worktree_label(checkouts, path);
            return strip_pill(
                TRIGGER,
                &format!("Branch: {name}"),
                &ui::GIT_BRANCH,
                (!compact).then_some(name.as_str()),
                false,
                true,
                false,
                t,
            );
        }
        None | Some(WorktreeTarget::Local) => project.branch.as_deref(),
    };
    let label = match (is_new_worktree, current_ref) {
        (true, Some(base)) => format!("From {base}"),
        (false, Some(branch)) => branch.to_owned(),
        (_, None) => "Select ref".to_owned(),
    };
    let path = project.path.clone();
    let trigger = strip_pill(
        TRIGGER,
        &format!("Branch: {label}"),
        &ui::GIT_BRANCH,
        (!compact).then_some(label.as_str()),
        open,
        sending,
        true,
        t,
    )
    .on_press_tx(move |s: &mut Desktop, tx| {
        s.dispatch(
            Msg::Composer(ComposerMsg::ToggleDraftBranchPicker(path.clone())),
            tx,
        );
    });
    if open {
        popover(
            s,
            project,
            current_ref,
            is_new_worktree,
            remote_base,
            TRIGGER,
            t,
            layer,
        );
    }
    trigger
}

#[expect(
    clippy::too_many_arguments,
    reason = "anchored draft branch combobox receives trigger key and resolved draft state"
)]
fn popover(
    s: &Desktop,
    project: &Project,
    current: Option<&str>,
    is_new_worktree: bool,
    remote_base: bool,
    anchor: &str,
    t: &Theme,
    layer: &mut Vec<El>,
) {
    let branches = draft_branch_options(&s.model, project);
    let active_idx = s
        .model
        .composer
        .draft_branch
        .highlighted
        .min(branches.len().saturating_sub(1));
    let active_key = (!branches.is_empty()).then(|| ui::option_key(DRAFT_BRANCH_LIST, active_idx));
    let search = rune_kit::TextInput::new(&s.widgets.draft_branch_query)
        .placeholder("Search refs…")
        .leading_icon(&ui::SEARCH)
        .width(None)
        .plain()
        .label("Search branches")
        .active_descendant(active_key)
        .on_edit(|s: &mut Desktop| &mut s.widgets.draft_branch_query)
        .on_change(|s: &mut Desktop, tx| {
            let query = s.widgets.draft_branch_query.text.clone();
            s.dispatch(
                Msg::Composer(ComposerMsg::DraftBranchQueryChanged(query)),
                tx,
            );
        })
        .on_key(on_branch_key)
        .build(&t.k)
        .key(DRAFT_BRANCH_SEARCH);
    let items: Vec<PopupItem> = branches
        .iter()
        .enumerate()
        .map(|(index, branch)| branch_item(index, branch, project, current, index == active_idx, t))
        .collect();
    let choices: Rc<[(String, Option<String>)]> = branches
        .iter()
        .map(|branch| (branch.name.clone(), branch.upstream.clone()))
        .collect();
    let list = PopupList::new(DRAFT_BRANCH_LIST, "")
        .label("Branches")
        .items(items)
        .active(Some(active_idx))
        .on_active(|s: &mut Desktop, index| {
            s.dispatch_local(Msg::Composer(ComposerMsg::DraftBranchHover(index)));
        })
        .on_choose(move |s: &mut Desktop, id, tx| {
            let Some((name, upstream)) = id.parse::<usize>().ok().and_then(|i| choices.get(i))
            else {
                return;
            };
            s.dispatch(
                Msg::Selection(SelectionMsg::ChooseDraftBranch {
                    name: name.clone(),
                    upstream: upstream.clone(),
                }),
                tx,
            );
        });
    let (empty_text, loading) = match s.model.cache().checkouts.get(&project.path) {
        None | Some(crate::model::AsyncSlot::Idle | crate::model::AsyncSlot::Loading(_)) => {
            ("Loading refs…", true)
        }
        Some(crate::model::AsyncSlot::Error(error)) => (error.as_str(), false),
        Some(crate::model::AsyncSlot::Ready(_)) => ("No matching refs", false),
    };
    let mut shell = ui::combobox_shell(DRAFT_BRANCH_LIST)
        .width(BRANCH_POPOVER_WIDTH)
        .search(search);
    shell = if branches.is_empty() {
        shell.empty(ui::list_status(empty_text, loading, t))
    } else {
        shell.list(ui::option_list(list, COMPACT_ROW, 224.0, t))
    };
    if is_new_worktree {
        shell = shell.footer(
            rune_kit::Switch::new(remote_base)
                .label("Start from remote")
                .on_toggle_tx(|s: &mut Desktop, tx| {
                    s.dispatch(Msg::Selection(SelectionMsg::ToggleDraftRemoteBase), tx);
                })
                .build(&t.k),
        );
    }
    shell.mount(
        anchor,
        Placement::TopStart,
        S6,
        "Choose branch",
        close_picker,
        t,
        layer,
    );
}

fn branch_item(
    index: usize,
    branch: &GitBranch,
    project: &Project,
    current: Option<&str>,
    highlighted: bool,
    t: &Theme,
) -> PopupItem {
    let selected = current == Some(branch.name.as_str());
    let tag = if selected {
        "current"
    } else if branch.checked_out_elsewhere {
        "worktree"
    } else if branch.remote {
        "remote"
    } else if project.branch.as_deref() == Some(branch.name.as_str()) {
        "default"
    } else {
        ""
    };
    PopupItem::new(index.to_string(), &branch.name)
        .label_with(ui::option_title(&branch.name, highlighted || selected, t))
        .trailing(ui::option_trailing(
            (!tag.is_empty()).then_some(tag),
            selected,
            t,
        ))
}

fn on_branch_key(s: &mut Desktop, ev: &KeyEvent, tx: &mut Tx) -> bool {
    let preedit = s.widgets.draft_branch_query.preedit().is_some();
    let Some(key) = ui::nav_key(ev, preedit, tx) else {
        return false;
    };
    s.dispatch(Msg::Composer(ComposerMsg::DraftBranchKey(key)), tx);
    true
}
