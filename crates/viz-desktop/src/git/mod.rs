//! Thread details and checkout controls.

mod actions;
mod branch_picker;
pub mod details_card;
mod pr_row;
pub mod toolbar;

use rune::{El, Tx};
use viz_client::protocol::GitLineStats;

use crate::{
    app::Desktop,
    model::git::{Dialog, Popup},
    theme::Theme,
    update::{GitMsg, Msg},
};

/// The checkout's rolling `+added −removed` line counts.
pub fn stat(stats: GitLineStats, t: &Theme) -> El {
    let count = |value: usize| u32::try_from(value).unwrap_or(u32::MAX);
    crate::ui::diff_stat_rolling("git-stat", count(stats.added), count(stats.removed), t)
}

pub fn dispatch(s: &mut Desktop, msg: GitMsg, tx: &mut Tx) {
    s.dispatch(Msg::Git(msg), tx);
}

fn close_popup(s: &mut Desktop) {
    s.dispatch_local(Msg::Git(GitMsg::Popup(None)));
}

fn close_dialog(s: &mut Desktop) {
    if !s.model.git.busy {
        s.dispatch_local(Msg::Git(GitMsg::Dialog(None)));
    }
}

fn toggle_popup(s: &mut Desktop, popup: Popup, tx: &mut Tx) {
    let next = (s.model.git.popup != Some(popup)).then_some(popup);
    dispatch(s, GitMsg::Popup(next), tx);
}

pub fn dialogs(s: &Desktop, t: &Theme, layer: &mut Vec<El>) {
    match s.model.git.dialog {
        Some(Dialog::PullRequest) => pr_row::dialog(s, t, layer),
        Some(Dialog::Restore(entry)) => actions::restore_dialog(s, entry, t, layer),
        Some(Dialog::Commit) => actions::commit_dialog(s, t, layer),
        Some(Dialog::Push) => actions::push_dialog(s, t, layer),
        None => {}
    }
}
