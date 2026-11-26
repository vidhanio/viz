//! Motion tokens and reusable primitives for `viz-desktop`.
//!
//! Every spring is critically damped (`bounce = 0.0`) so utility motion stays
//! calm and preserves instantaneous position and velocity on mid-flight
//! interruption. Elevation during motion (overlays, popovers, lifted drag
//! cards) uses opaque base16 fills and `1px` hairlines — never drop shadows,
//! blur, or glow.
//!
//! Surfaces map onto these primitives directly:
//! - Presence enter/exit: [`fade`], [`popover`], [`anchored_popover`],
//!   [`dialog`], [`scrim`], [`tucked_deck`], [`tucked_menu`], [`chip_enter`],
//!   [`Switch`].
//! - List reorder / FLIP: [`reflow`], [`reflow_container`].
//! - Height disclosure with scroll anchoring: [`fold_container`], [`fold_row`],
//!   [`toggle_anchored`], [`chevron`].
//! - In-place icon crossfade / morph: [`icon_morph`].
//! - Number roll for counters and diff stats: [`rolling_count`],
//!   [`rolling_diff_stat`].
//! - Shared-element move: [`shared_pill`], [`shared_surface`].
//! - Panel slide: [`pane_motion`], [`stable_content`].

mod presence;
mod tokens;
mod widgets;

pub use self::{
    presence::{
        Switch, chip_enter, dialog, fade, pane_motion, popover, scrim, stable_content, tucked_deck,
        tucked_menu,
    },
    tokens::{
        HOVER_OUT, INSTANT, LOADING_DELAY, PRESS_SCALE, QUICK, QUICK_PAIR, SETTLE, SETTLE_PAIR,
        SNAP, TITLE_ENTER_DELAY, TITLE_PAIR, TRAVEL_DRAWER, TRAVEL_PANE, TRAVEL_SMALL,
        TRAVEL_TITLE,
    },
    widgets::{
        chevron, fold_container, fold_row, icon_morph, reflow, reflow_container, rolling_count,
        rolling_diff_stat, shared_pill, shared_surface, toggle_anchored,
    },
};
