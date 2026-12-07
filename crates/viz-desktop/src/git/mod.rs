//! Thread details and checkout controls.

mod actions;
mod branch_picker;
pub mod toolbar;

pub use actions::GIT_BRANCH_SEARCH;
use rune::El;
use viz_client::protocol::GitLineStats;

use crate::{app::Desktop, theme::Theme};

/// The checkout's rolling `+added −removed` line counts.
pub fn stat(stats: GitLineStats, theme: &Theme) -> El {
    let count = |value: usize| u32::try_from(value).unwrap_or(u32::MAX);
    crate::ui::diff_stat_rolling("git-stat", count(stats.added), count(stats.removed), theme)
}

fn close_popup(desktop: &mut Desktop) {
    desktop.git_set_popup(None, None);
}
