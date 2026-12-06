//! Shared persistence helpers and aggregate-specific stores.

mod entry_wire;
mod lifecycle;
mod projects;
mod requests;
mod threads;
mod transcript;

use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Serialize, de::DeserializeOwned};

pub(super) use self::{
    entry_wire::{live_preview, read_entry_chunk, serialized_len, truncate_owned},
    lifecycle::lifecycle,
    projects::{
        ProjectRow, StoredProject, directory, path_text, project_at, project_rows, thread_worktree,
    },
    requests::{
        insert_request, pending_requests_after, read_request, read_request_body, request_state,
        save_request_state, withdraw_gone, withdraw_pending,
    },
    threads::{
        Binding, Handoff, NewThread, SavedSession, StoredThread, ThreadRecord,
        create_thread_record, mark_read, record_setup_failure, require_thread, save_lifecycle,
        save_metadata, save_session, session_model, set_title, state_row, thread_cwd,
        thread_exists, thread_row, thread_rows, touch, updated,
    },
    transcript::{
        PreparedEntry, Publication, Publisher, append_entry, changed_entry, entries, search,
    },
};
use crate::error::Error;

pub(super) fn json<T: Serialize + ?Sized>(value: &T) -> Result<String, Error> {
    Ok(serde_json::to_string(value)?)
}

pub(super) fn from_json<T: DeserializeOwned>(value: &str) -> Result<T, Error> {
    serde_json::from_str(value).map_err(Error::corrupt)
}

pub(super) fn now() -> i64 {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
}
