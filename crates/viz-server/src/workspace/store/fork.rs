//! Copy a thread's history into its fork.

use std::collections::{HashMap, HashSet};

use toasty::{Executor, stmt::Value};
use viz_protocol::{EntryId, Prompt, RunId, ThreadId};

use super::{
    super::{
        attachments::{copy_attachments, media_blob},
        blobs::BlobStore,
        runs::StoredRun,
    },
    transcript::{self, PreparedEntry, StoredEntry, StoredEntryKind},
};
use crate::{
    error::Error,
    wire::NewEntry,
    workspace::decisions::fork::{Cut, Turn},
};

/// The started runs of a thread, and its last entry.
pub(in crate::workspace) async fn turns(
    db: &mut dyn Executor,
    thread: ThreadId,
) -> Result<(Vec<Turn>, Option<EntryId>), Error> {
    let turns = toasty::sql::query(
        "SELECT r.id, r.prompt_entry, r.end_entry,
            (SELECT max(e.id) FROM entries AS e WHERE e.thread = r.thread AND e.id < r.prompt_entry)
         FROM runs AS r
         WHERE r.thread = ?1 AND r.prompt_entry IS NOT NULL AND (r.end_entry IS NOT NULL OR r.status = 'running')
         ORDER BY r.prompt_entry",
    )
    .bind(thread.as_uuid().as_bytes().to_vec())
    .exec(db).await?.into_iter().map(|value| {
        let Value::Record(record) = value else {
            return Err(Error::corrupt("expected fork turn record"));
        };
        let [Value::Bytes(run), Value::Bytes(start), end, previous] = <[Value; 4]>::try_from(record.fields)
            .map_err(|_| Error::corrupt("unexpected fork turn width"))?
        else {
            return Err(Error::corrupt("unexpected fork turn types"));
        };
        Ok(Turn {
            run: RunId::from_uuid(uuid::Uuid::from_slice(&run).map_err(Error::corrupt)?),
            start: transcript::entry_id(&start)?,
            end: optional_entry(end)?,
            previous: optional_entry(previous)?,
        })
    }).collect::<Result<_, Error>>()?;
    Ok((turns, transcript::latest_entry_id(db, thread).await?))
}

fn optional_entry(value: Value) -> Result<Option<EntryId>, Error> {
    match value {
        Value::Null => Ok(None),
        Value::Bytes(id) => Ok(Some(transcript::entry_id(&id)?)),
        _ => Err(Error::corrupt("unexpected fork entry ID")),
    }
}

pub(in crate::workspace) async fn has_entry(
    db: &mut dyn Executor,
    thread: ThreadId,
    entry: EntryId,
) -> Result<bool, Error> {
    let fields = StoredEntry::fields();
    Ok(
        StoredEntry::filter_by_id(entry.as_uuid().as_bytes().to_vec())
            .filter(fields.thread().eq(thread.as_uuid().as_bytes().to_vec()))
            .select(fields.id())
            .first()
            .exec(db)
            .await?
            .is_some(),
    )
}

pub(in crate::workspace) async fn fork_prompt(
    db: &mut dyn Executor,
    blobs: &BlobStore,
    thread: ThreadId,
    entry: EntryId,
) -> Result<Option<Prompt>, Error> {
    let fields = StoredEntry::fields();
    let Some(row) = StoredEntry::filter_by_id(entry.as_uuid().as_bytes().to_vec())
        .filter(fields.thread().eq(thread.as_uuid().as_bytes().to_vec()))
        .filter(fields.kind().eq(StoredEntryKind::Prompt))
        .first()
        .exec(db)
        .await?
    else {
        return Ok(None);
    };
    Ok(match row.read_data(blobs).await? {
        NewEntry::Prompt { prompt } => Some(prompt),
        _ => None,
    })
}

#[derive(Default)]
pub(in crate::workspace) struct History {
    entries: Vec<CopiedEntry>,
    ids: HashMap<EntryId, EntryId>,
    media: HashSet<String>,
    last: Option<EntryId>,
}

struct CopiedEntry {
    id: EntryId,
    original: StoredEntry,
    rewritten: Option<(NewEntry, PreparedEntry)>,
}

impl History {
    pub(in crate::workspace) fn staged_blobs(&self) -> Vec<&str> {
        self.entries
            .iter()
            .filter_map(|entry| entry.rewritten.as_ref())
            .filter_map(|(_, payload)| payload.blob_id())
            .collect()
    }

    /// Unchanged records share their existing blobs. Tool updates whose
    /// target changes need their revised payload staged before the write.
    /// Media projections retain the blob reference for the membership ledger.
    pub(in crate::workspace) async fn prepare(
        db: &mut dyn Executor,
        blobs: &BlobStore,
        source: ThreadId,
        cut: &Cut,
    ) -> Result<Self, Error> {
        let Some(through) = cut.through else {
            return Ok(Self::default());
        };
        let fields = StoredEntry::fields();
        let rows = transcript::thread_entries(source)
            .filter(fields.id().le(through.as_uuid().as_bytes().to_vec()))
            .order_by(fields.id().asc())
            .exec(db)
            .await?;
        let mut history = Self::default();
        for original in rows {
            if matches!(original.kind, StoredEntryKind::Transcript)
                && let NewEntry::Transcript(entry) = original.projection()?
                && let Some(blob) = media_blob(&entry.body)
            {
                history.media.insert(blob.id.clone());
            }
            let id = EntryId::new();
            let original_id = original.entry_id()?;
            let rewritten = if matches!(original.kind, StoredEntryKind::ToolUpdate)
                && let NewEntry::ToolUpdate { entry, record } = original.read_data(blobs).await?
                && let Some(&entry) = history.ids.get(&entry)
            {
                let data = NewEntry::ToolUpdate { entry, record };
                let payload = PreparedEntry::stage(blobs, &data).await?;
                Some((data, payload))
            } else {
                None
            };
            history.ids.insert(original_id, id);
            history.last = Some(original_id);
            history.entries.push(CopiedEntry {
                id,
                original,
                rewritten,
            });
        }
        Ok(history)
    }

    /// Search finds the originals only.
    pub(in crate::workspace) async fn copy_history(
        &self,
        db: &mut dyn Executor,
        source: ThreadId,
        fork: ThreadId,
        cut: &Cut,
    ) -> Result<Option<EntryId>, Error> {
        for entry in &self.entries {
            if let Some((data, payload)) = &entry.rewritten {
                transcript::insert(db, fork, entry.id, data, payload, None).await?;
            } else {
                entry.original.copy_to(db, fork, entry.id).await?;
            }
        }
        copy_attachments(db, source, fork, self.media.iter().cloned()).await?;
        for run in &cut.runs {
            let Some(run) = StoredRun::filter_by_id(run.as_uuid().as_bytes().to_vec())
                .first()
                .exec(db)
                .await?
            else {
                continue;
            };
            let target = |id: Option<&[u8]>| -> Result<_, Error> {
                Ok(id
                    .map(transcript::entry_id)
                    .transpose()?
                    .and_then(|entry| self.ids.get(&entry))
                    .map(|id| id.as_uuid().as_bytes().to_vec()))
            };
            copy_attachments(
                db,
                source,
                fork,
                run.prompt.0.attachments().map(|item| item.id),
            )
            .await?;
            StoredRun::create()
                .id(RunId::new().as_uuid().as_bytes().to_vec())
                .thread(fork.as_uuid().as_bytes().to_vec())
                .kind(run.kind)
                .status(run.status)
                .position(0)
                .resume(false)
                .prompt(run.prompt)
                .prompt_entry(target(run.prompt_entry.as_deref())?)
                .end_entry(target(run.end_entry.as_deref())?)
                .answer(run.answer)
                .error(run.error)
                .usage(run.usage)
                .exec(db)
                .await?;
        }
        Ok(self.last)
    }
}
