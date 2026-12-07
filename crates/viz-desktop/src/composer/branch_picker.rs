//! Searchable branch / base-ref combobox for the Home bottom Context Strip,
//! reusing cached project checkouts.

use std::rc::Rc;

use rune::{El, KeyEvent, Tx};
use rune_kit::{Placement, PopupItem, PopupList};
use viz_client::protocol::{GitBranch, Project, WorktreeTarget};

use super::context_strip::{PillState, StripPill, close_picker};
use crate::{
    app::{DRAFT_BRANCH_LIST, DRAFT_BRANCH_SEARCH, Desktop},
    state::{NewThread, Picker, draft_branch_options, worktree_label},
    theme::{S6, Theme},
    ui,
};

const BRANCH_POPOVER_WIDTH: f32 = 280.0;
/// Height of a branch row, as compact list rows elsewhere.
const COMPACT_ROW: f32 = 28.0;

/// A branch's display name and optional upstream, resolved when chosen.
struct BranchChoice {
    name: String,
    upstream: Option<String>,
}

/// Renders the Branch / Base-ref selector pill in the Home Context Strip and
/// mounts its searchable combobox popover when open.
#[expect(
    clippy::too_many_arguments,
    reason = "one branch selector composes its pill, search, and popover anchor"
)]
pub(super) fn selector(
    desktop: &Desktop,
    draft: Option<&NewThread>,
    project: &Project,
    compact: bool,
    theme: &Theme,
    layer: &mut Vec<El>,
) -> El {
    const TRIGGER: &str = "draft-branch-trigger";
    let model = &desktop.model;
    let sending = model.launch_sending();
    let open = model.composer.open_picker == Some(Picker::DraftBranch) && !sending;
    let checkouts = model.checkouts(&project.path);
    let checkout = draft.map_or(WorktreeTarget::Local, |draft| draft.launch.checkout());
    let is_new_worktree = matches!(checkout, WorktreeTarget::New { .. });
    let remote_base = draft.is_some_and(|draft| draft.launch.remote_base);
    let current_ref = match &checkout {
        // Without a base, the server starts from the source checkout's HEAD;
        // the project's branch is a snapshot that may no longer be HEAD.
        WorktreeTarget::New { base, .. } => base.as_deref(),
        WorktreeTarget::Existing { path } => {
            let name = worktree_label(checkouts, path);
            let shown = (!compact).then_some(name.as_str());
            return branch_pill(&name, shown, PillState::Disabled, false, theme);
        }
        WorktreeTarget::Local => project.branch.as_deref(),
    };
    let label = match (is_new_worktree, current_ref) {
        (true, Some(base)) => format!("From {base}"),
        (true, None) => "From HEAD".to_owned(),
        (false, Some(branch)) => branch.to_owned(),
        (_, None) => "Select ref".to_owned(),
    };
    let path = project.path.clone();
    let state = if sending {
        PillState::Disabled
    } else {
        PillState::active(open)
    };
    let shown = (!compact).then_some(label.as_str());
    let trigger = branch_pill(&label, shown, state, true, theme).on_press_tx(
        move |desktop: &mut Desktop, tx| {
            desktop.toggle_draft_branch_picker(path.clone(), tx);
        },
    );
    if open {
        popover(
            desktop,
            project,
            current_ref,
            is_new_worktree,
            remote_base,
            TRIGGER,
            theme,
            layer,
        );
    }
    trigger
}

fn branch_pill(
    name: &str,
    label: Option<&str>,
    state: PillState,
    show_chevron: bool,
    theme: &Theme,
) -> El {
    let a11y_label = format!("Branch: {name}");
    StripPill {
        key: "draft-branch-trigger",
        a11y_label: &a11y_label,
        glyph: &ui::GIT_BRANCH,
        label,
        state,
        show_chevron,
    }
    .build(theme)
}

#[expect(
    clippy::too_many_arguments,
    reason = "anchored draft branch combobox receives trigger key and resolved draft state"
)]
#[expect(
    clippy::fn_params_excessive_bools,
    clippy::too_many_lines,
    reason = "one branch popover composes its search, list, and worktree options"
)]
fn popover(
    desktop: &Desktop,
    project: &Project,
    current: Option<&str>,
    is_new_worktree: bool,
    remote_base: bool,
    anchor: &str,
    theme: &Theme,
    layer: &mut Vec<El>,
) {
    let branches = draft_branch_options(&desktop.model, project);
    let active_idx = desktop
        .model
        .composer
        .draft_branch
        .highlighted
        .min(branches.len().saturating_sub(1));
    let active_key = (!branches.is_empty()).then(|| ui::option_key(DRAFT_BRANCH_LIST, active_idx));
    let search = rune_kit::TextInput::new(&desktop.widgets.draft_branch_query)
        .placeholder("Search refs…")
        .leading_icon(&ui::SEARCH)
        .width(None)
        .plain()
        .label("Search branches")
        .active_descendant(active_key)
        .on_edit(|desktop: &mut Desktop| &mut desktop.widgets.draft_branch_query)
        .on_change(|desktop: &mut Desktop, tx| {
            let query = desktop.widgets.draft_branch_query.text.clone();
            desktop.draft_branch_query_changed(query, tx);
        })
        .on_key(on_branch_key)
        .build(&theme.kit)
        .key(DRAFT_BRANCH_SEARCH);
    let items: Vec<PopupItem> = branches
        .iter()
        .enumerate()
        .map(|(index, branch)| {
            branch_item(index, branch, project, current, index == active_idx, theme)
        })
        .collect();
    let choices: Rc<[BranchChoice]> = branches
        .iter()
        .map(|branch| BranchChoice {
            name: branch.name.clone(),
            upstream: branch.upstream.clone(),
        })
        .collect();
    let list = PopupList::new(DRAFT_BRANCH_LIST, "")
        .label("Branches")
        .items(items)
        .active(Some(active_idx))
        .on_active(|desktop: &mut Desktop, index| {
            desktop.draft_branch_hover(index);
        })
        .on_choose(move |desktop: &mut Desktop, id, tx| {
            let Some(choice) = id.parse::<usize>().ok().and_then(|i| choices.get(i)) else {
                return;
            };
            desktop.choose_draft_branch(choice.name.clone(), choice.upstream.as_deref(), tx);
        });
    let (empty_text, loading) = match desktop.model.cache.checkouts.get(&project.path) {
        None | Some(crate::state::AsyncSlot::Idle | crate::state::AsyncSlot::Loading(_)) => {
            ("Loading refs…", true)
        }
        Some(crate::state::AsyncSlot::Error(error)) => (error.as_str(), false),
        Some(crate::state::AsyncSlot::Ready(_)) => ("No matching refs", false),
    };
    let mut shell = ui::combobox_shell(DRAFT_BRANCH_LIST)
        .width(BRANCH_POPOVER_WIDTH)
        .search(search);
    shell = if branches.is_empty() {
        shell.empty(ui::list_status(empty_text, loading, theme))
    } else {
        shell.list(ui::option_list(list, COMPACT_ROW, 224.0, theme))
    };
    if is_new_worktree {
        shell = shell.footer(
            rune_kit::Switch::new(remote_base)
                .label("Start from remote")
                .on_toggle_tx(|desktop: &mut Desktop, tx| {
                    desktop.toggle_draft_remote_base(tx);
                })
                .build(&theme.kit),
        );
    }
    shell.label("Choose branch").mount(
        &ui::ShellAnchor {
            key: anchor,
            placement: Placement::TopStart,
            gap: S6,
        },
        close_picker,
        theme,
        layer,
    );
}

#[expect(
    clippy::too_many_arguments,
    reason = "one branch row composes its name, upstream, and state marks"
)]
fn branch_item(
    index: usize,
    branch: &GitBranch,
    project: &Project,
    current: Option<&str>,
    highlighted: bool,
    theme: &Theme,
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
        .label_with(ui::option_title(
            &branch.name,
            highlighted || selected,
            theme,
        ))
        .trailing(ui::option_trailing(
            (!tag.is_empty()).then_some(tag),
            selected,
            theme,
        ))
}

fn on_branch_key(desktop: &mut Desktop, ev: &KeyEvent, tx: &mut Tx) -> bool {
    let preedit = desktop.widgets.draft_branch_query.preedit().is_some();
    let Some(key) = ui::nav_key(ev, preedit, tx) else {
        return false;
    };
    desktop.draft_branch_key(key, tx);
    true
}
