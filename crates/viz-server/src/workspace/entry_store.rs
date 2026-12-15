//! The stored encoding of transcript entries: `entries.data` and the spilled
//! payload blobs of entries too large to keep inline.

use viz_protocol as wire;

use crate::error::Error;

/// The stored JSON of `data`.
pub(super) fn encode(data: &wire::EntryData) -> Result<String, Error> {
    Ok(serde_json::to_string(data)?)
}

/// The entry `json` stores.
pub(super) fn decode(json: &[u8]) -> Result<wire::EntryData, Error> {
    serde_json::from_slice(json).map_err(Error::corrupt)
}

/// The blobs `data` names: its prompt's attachments, or the agent media
/// extracted from it.
pub(super) fn blobs(data: &wire::EntryData) -> Vec<wire::BlobDigest> {
    match data {
        wire::EntryData::Prompt { prompt, .. } => prompt
            .attachments()
            .map(|attachment| attachment.id)
            .collect(),
        wire::EntryData::Transcript(entry) => match &entry.body {
            wire::Body::Media(media) => media.blob.iter().map(|blob| blob.id.clone()).collect(),
            wire::Body::Text(_)
            | wire::Body::Thought(_)
            | wire::Body::Tool(_)
            | wire::Body::Plan(_)
            | wire::Body::Compaction(_)
            | wire::Body::SessionMessage(_) => Vec::new(),
        },
        wire::EntryData::ToolUpdate { .. }
        | wire::EntryData::Run(_)
        | wire::EntryData::Continued
        | wire::EntryData::Resumed
        | wire::EntryData::TaskResult { .. }
        | wire::EntryData::Reply { .. } => Vec::new(),
    }
}
