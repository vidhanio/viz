//! Oversized transcript entries share the immutable blob store with
//! attachments. The database commits the reference and page projection in
//! the same transaction as the entry revision. Reconciliation removes
//! unreferenced files after interrupted writes, replacement, or deletion.

use viz_fs::Root;
use viz_protocol::{EntryData, limits};

use super::{
    super::{
        blobs::{blob_rel_path, sha256_hex},
        sql::{Conn, exec},
    },
    entry_wire::{bound_tool_content, shorten},
    from_json, now,
};
use crate::error::Error;

pub(super) struct Payload {
    pub(super) data: String,
    pub(super) blob: Option<String>,
    pub(super) bytes: Option<u64>,
}

impl Payload {
    pub(super) fn store(db: &Conn, data: &EntryData) -> Result<Self, Error> {
        let serialized = serde_json::to_string(data)?;
        if serialized.len() <= limits::ENTRY_WIRE_BUDGET {
            return Ok(Self {
                data: serialized,
                blob: None,
                bytes: None,
            });
        }
        let bytes = serialized.len() as u64;
        let mut projected = data.clone();
        shorten(&mut projected, true);
        bound_tool_content(&mut projected);
        let blob = sha256_hex(serialized.as_bytes());
        let root = root(db)?;
        let rel = blob_rel_path(&blob)?;
        if !root.exists(&rel) {
            root.write_atomic_private(&rel, serialized.as_bytes())
                .map_err(|error| Error::unavailable(format!("writing entry payload: {error}")))?;
        }
        exec(
            db,
            "INSERT INTO blobs (id, size, mime, created_at) VALUES (?1, ?2, 'application/json', ?3)
             ON CONFLICT DO NOTHING",
            [blob.as_str().into(), bytes.into(), now().into()],
        )?;
        Ok(Self {
            data: serde_json::to_string(&projected)?,
            blob: Some(blob),
            bytes: Some(bytes),
        })
    }
}

fn root(db: &Conn) -> Result<Root, Error> {
    let path = db
        .path()
        .parent()
        .ok_or_else(|| Error::unavailable("workspace database has no filesystem location"))?;
    Root::open(&path.join("blobs"))
        .map_err(|error| Error::unavailable(format!("opening entry blob store: {error}")))
}

pub(super) fn read_range(
    db: &Conn,
    blob: &str,
    offset: u64,
    len: usize,
) -> Result<(Vec<u8>, u64), Error> {
    root(db)?
        .open_regular_nofollow(&blob_rel_path(blob)?)
        .and_then(|file| file.read_range(offset, len))
        .map_err(|error| Error::unavailable(format!("reading entry payload: {error}")))
}

pub(super) fn decode(
    db: &Conn,
    inline: &str,
    blob: Option<String>,
    bytes: Option<u64>,
) -> Result<EntryData, Error> {
    match (blob, bytes) {
        (Some(blob), Some(bytes)) => {
            let body = root(db)?
                .open_regular_nofollow(&blob_rel_path(&blob)?)
                .and_then(|file| file.read_exact_bounded(bytes))
                .map_err(|error| Error::unavailable(format!("reading entry payload: {error}")))?;
            serde_json::from_slice(&body).map_err(Error::corrupt)
        }
        (None, None) => from_json(inline),
        _ => Err(Error::corrupt("incomplete transcript payload reference")),
    }
}
