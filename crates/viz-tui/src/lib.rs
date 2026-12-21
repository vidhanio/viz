//! Fleet terminal frontend.
mod app;
mod dialog;
mod effect;
mod images;
mod keymap;
mod msg;
mod probe;
mod runtime;
mod sidebar;
mod terminal;
mod view;
pub use app::App;
pub use effect::{Effect, LaunchOrigin};
pub use images::{AttachmentKey, Images};
pub use msg::{AttachmentOutcome, Msg};
pub use runtime::{run, run_with, run_with_images};
#[cfg(test)]
mod tests;
pub use view::Geometry;
