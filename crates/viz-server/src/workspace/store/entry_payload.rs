//! Oversized transcript entries share the immutable blob store with
//! attachments. The database commits the reference and page projection in
//! the same transaction as the entry revision. Reconciliation removes
//! unreferenced files after interrupted writes, replacement, or deletion.

use viz_fs::Root;
use viz_protocol::{EntryData, limits};

use super::{
    super::{
        blobs::{blob_rel_path, sha256_hex},
        sql::{Conn, exec, rows},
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
        project(&mut projected);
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

pub(super) fn project(entry: &mut EntryData) {
    shorten(entry, true);
    bound_tool_content(entry);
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

/// Converts saved GitHub references to ordinary links once, before migration 24
/// is recorded. Keeping reference indices preserves the original Markdown.
pub(in crate::workspace) fn migrate_prompt_links(conn: &mut Conn) -> Result<(), Error> {
    use super::super::sql::immediate;

    let tx = immediate(conn)?;
    for table in ["drafts", "runs", "fork_requests"] {
        let query = format!(
            "SELECT rowid, prompt FROM {table} WHERE EXISTS (
                 SELECT 1 FROM json_each(prompt, '$.refs') WHERE value ->> 'type' = 'github'
             )"
        );
        for mut row in rows(&tx, &query, [])? {
            let id = row.i64(0)?;
            let mut prompt = serde_json::from_str(&row.str(1)?)?;
            migrate_refs(&mut prompt);
            exec(
                &tx,
                &format!("UPDATE {table} SET prompt = ?2 WHERE rowid = ?1"),
                [id.into(), serde_json::to_string(&prompt)?.into()],
            )?;
        }
    }
    let query = "SELECT seq, data, payload_blob, payload_bytes FROM entries
                 WHERE kind = 'prompt' AND (payload_blob IS NOT NULL OR EXISTS (
                     SELECT 1 FROM json_each(data, '$.data.prompt.refs')
                     WHERE value ->> 'type' = 'github'
                 ))";
    for mut row in rows(&tx, query, [])? {
        let id = row.i64(0)?;
        let mut entry: serde_json::Value = match (row.opt_str(2)?, row.opt_u64(3)?) {
            (Some(blob), Some(bytes)) => {
                let (body, _) = read_range(
                    &tx,
                    &blob,
                    0,
                    usize::try_from(bytes).map_err(Error::corrupt)?,
                )?;
                serde_json::from_slice(&body)?
            }
            _ => serde_json::from_str(&row.str(1)?)?,
        };
        if migrate_refs(&mut entry["data"]["prompt"]) {
            let payload = Payload::store(&tx, &serde_json::from_value(entry)?)?;
            exec(
                &tx,
                "UPDATE entries SET data = ?2, payload_blob = ?3, payload_bytes = ?4, rev = rev + 1 WHERE seq = ?1",
                [
                    id.into(),
                    payload.data.into(),
                    payload.blob.into(),
                    payload.bytes.into(),
                ],
            )?;
        }
    }
    tx.commit()?;
    Ok(())
}

fn migrate_refs(prompt: &mut serde_json::Value) -> bool {
    let Some(refs) = prompt["refs"].as_array_mut() else {
        return false;
    };
    let mut changed = false;
    for reference in refs {
        if reference["type"] == "github" {
            let item = &reference["item"];
            *reference = serde_json::json!({
                "type": "link",
                "uri": item["url"],
                "name": item["title"],
                "title": item["title"],
            });
            changed = true;
        }
    }
    changed
}
