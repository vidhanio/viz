//! Pure decisions for the viz workspace. The shell supplies persisted state and
//! interprets the returned changes and effects, with no I/O in these modules.

pub(crate) mod fork;
pub(crate) mod handoff;
pub(crate) mod lifecycle;
pub(crate) mod options;
pub(crate) mod placement;
pub(crate) mod projects;
pub(crate) mod requests;
pub(crate) mod runs;
pub(crate) mod tasks;
pub(crate) mod threads;
pub(crate) mod titles;
