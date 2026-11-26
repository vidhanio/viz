//! Thread details and checkout controls.

mod branch_picker;
pub mod details_card;
pub mod toolbar;

use rune::{El, Tx};
use viz_client::protocol::GitLineStats;

use crate::{
    app::Desktop,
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
