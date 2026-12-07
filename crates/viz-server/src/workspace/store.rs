//! Shared persistence helpers and aggregate-specific stores.

mod lifecycle;
mod threads;

pub(super) use self::{
    lifecycle::lifecycle,
    threads::{
        Binding, Configuration, Handoff, NewThread, SavedSession, StoredThread, ThreadRecord,
        create_thread_record, mark_read, pending_configurations, record_setup_failure,
        require_thread, save_lifecycle, save_metadata, save_session, session_model, set_title,
        state_row, thread_cwd, thread_exists, thread_row, thread_rows, touch, updated,
    },
};
pub(super) use super::{from_json, json, now};
