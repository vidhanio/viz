//! Fleet terminal frontend.
mod app;
mod attach;
mod dialog;
mod effect;
mod images;
mod keymap;
mod msg;
mod pickers;
mod popup;
mod probe;
mod runtime;
mod sidebar;
mod terminal;
mod threads;
mod view;
pub use app::App;
pub use dialog::SearchHitRow;
pub use effect::{Effect, LaunchOrigin};
pub use images::{AttachmentKey, Images};
pub use msg::{HistoryOutcome, Msg};
pub use runtime::{run, run_with, run_with_images};
#[cfg(test)]
mod tests;
pub use view::Geometry;
