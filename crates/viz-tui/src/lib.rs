//! Fleet terminal frontend.
mod app;
mod dialog;
mod effect;
mod images;
mod keymap;
mod msg;
mod runtime;
mod sidebar;
mod terminal;
mod view;
pub use app::App;
pub use effect::{Effect, LaunchOrigin};
pub use images::{AttachmentKey, Images};
pub use msg::Msg;
pub use runtime::{run, run_with};
#[cfg(test)]
mod tests;
pub use view::Geometry;
