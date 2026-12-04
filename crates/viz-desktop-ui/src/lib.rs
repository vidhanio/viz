//! The viz desktop design system: base16 theme tokens (`theme`), motion
//! primitives (`motion`), the keyboard chord table (`keymap`), and shared
//! Rune widgets (`ui`).
//!
//! This crate knows nothing about the app: no client, no replica, no
//! `Desktop`. Widgets that need app state take a lens (`fn(&mut S) -> &mut
//! T`) and callbacks over a generic host `S`.

pub mod keymap;
pub mod motion;
pub mod theme;
pub mod ui;
