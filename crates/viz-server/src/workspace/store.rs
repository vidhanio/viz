//! Shared persistence helpers and aggregate-specific stores.

mod entry_wire;
mod fork;
mod lifecycle;
mod projects;
mod requests;
mod threads;
mod transcript;

use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Serialize, de::DeserializeOwned};

pub(super) use self::{
    entry_wire::{live_preview, read_entry_chunk},
    fork::{History, fork_prompt, has_entry, turns},
    lifecycle::{lifecycle, save_lifecycle, standings},
    projects::{StoredProject, directory, path_text, project_at, project_rows, thread_worktree},
    requests::{
        StoredProjectAccess, StoredRequest, insert_request, read_chosen_access,
        save_project_access, save_thread_access, withdraw_pending,
    },
    threads::{
        Binding, Handoff, NewThread, SavedSession, StoredThread, create_thread_record, metadata,
        save_metadata, state_row, thread_cwd, thread_row, thread_rows, updated,
    },
    transcript::{
        PreparedEntry, Publication, Publisher, SearchEntry, StoredEntry, StoredEntryKind,
        append_entry, append_prepared, entries, entries_after, latest_entry_id, read_entry_raw,
        search,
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
