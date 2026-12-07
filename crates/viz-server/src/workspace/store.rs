//! Shared persistence helpers and aggregate-specific stores.

mod entry_wire;
mod lifecycle;
mod requests;
mod threads;
mod transcript;

pub(super) use self::{
    entry_wire::{live_preview, read_entry, serialized_len, truncate_owned},
    lifecycle::lifecycle,
    requests::{
        insert_request, pending_requests_after, read_request, read_request_body, request_state,
        save_request_state, withdraw_gone, withdraw_pending,
    },
    threads::{
        Binding, Configuration, Handoff, NewThread, SavedSession, StoredThread, ThreadRecord,
        create_thread_record, mark_read, pending_configurations, record_setup_failure,
        require_thread, save_lifecycle, save_metadata, save_session, session_model, set_title,
        state_row, thread_cwd, thread_exists, thread_row, thread_rows, touch, updated,
    },
    transcript::{
        PreparedEntry, Publication, Publisher, append_entry, changed_entry, entries, search,
    },
};
pub(super) use super::{from_json, json, now};
