//! Stored prompts: the Markdown text in its owner's row, and one row per
//! reference in `run_prompt_refs` or `draft_prompt_refs`, in `ref:N` order.

use sqlx::SqliteConnection;
use viz_protocol::{BlobDigest, DraftId, Prompt, PromptRef, RunId, ThreadId};

use super::StoredId;
use crate::error::Error;

/// One stored reference, as either table holds it.
#[derive(Debug, sqlx::FromRow)]
struct RefRow {
    kind: String,
    path: Option<String>,
    directory: Option<i64>,
    blob_id: Option<String>,
    name: Option<String>,
    mime: Option<String>,
    uri: Option<String>,
    title: Option<String>,
    thread: Option<Vec<u8>>,
    harness: Option<String>,
    model: Option<String>,
    thinking: Option<String>,
}

impl RefRow {
    fn into_ref(self) -> Result<PromptRef, Error> {
        let malformed = || {
            Error::corrupt(format_args!(
                "a stored {} reference is malformed",
                self.kind
            ))
        };
        Ok(match self.kind.as_str() {
            "file" => PromptRef::File {
                path: self.path.ok_or_else(malformed)?,
                directory: self.directory.ok_or_else(malformed)? != 0,
            },
            "attachment" => PromptRef::Attachment {
                id: BlobDigest::try_from(self.blob_id.ok_or_else(malformed)?)
                    .map_err(Error::corrupt)?,
                name: self.name.ok_or_else(malformed)?,
                mime: self.mime.ok_or_else(malformed)?,
            },
            "link" => PromptRef::Link {
                uri: self.uri.ok_or_else(malformed)?,
                name: self.name.ok_or_else(malformed)?,
                title: self.title,
            },
            "thread" => PromptRef::Thread {
                thread: ThreadId::from_stored(self.thread.as_deref().ok_or_else(malformed)?)?,
            },
            "environment" => PromptRef::Environment {
                name: self.name.ok_or_else(malformed)?,
            },
            "model" => PromptRef::Model {
                harness: self.harness,
                model: self.model.ok_or_else(malformed)?,
                thinking: self.thinking,
            },
            other => {
                return Err(Error::corrupt(format_args!(
                    "unknown prompt reference kind {other}"
                )));
            }
        })
    }
}

/// One reference's columns; the kind names which apply.
#[derive(Default)]
struct RefColumns<'a> {
    path: Option<&'a str>,
    directory: Option<bool>,
    blob_id: Option<&'a str>,
    name: Option<&'a str>,
    mime: Option<&'a str>,
    uri: Option<&'a str>,
    title: Option<&'a str>,
    thread: Option<Vec<u8>>,
    harness: Option<&'a str>,
    model: Option<&'a str>,
    thinking: Option<&'a str>,
}

impl<'a> RefColumns<'a> {
    fn of(target: &'a PromptRef) -> (&'static str, Self) {
        match target {
            PromptRef::File { path, directory } => (
                "file",
                Self {
                    path: Some(path),
                    directory: Some(*directory),
                    ..Self::default()
                },
            ),
            PromptRef::Attachment { id, name, mime } => (
                "attachment",
                Self {
                    blob_id: Some(id.as_str()),
                    name: Some(name),
                    mime: Some(mime),
                    ..Self::default()
                },
            ),
            PromptRef::Link { uri, name, title } => (
                "link",
                Self {
                    uri: Some(uri),
                    name: Some(name),
                    title: title.as_deref(),
                    ..Self::default()
                },
            ),
            PromptRef::Thread { thread } => (
                "thread",
                Self {
                    thread: Some(thread.stored()),
                    ..Self::default()
                },
            ),
            PromptRef::Environment { name } => (
                "environment",
                Self {
                    name: Some(name),
                    ..Self::default()
                },
            ),
            PromptRef::Model {
                harness,
                model,
                thinking,
            } => (
                "model",
                Self {
                    harness: harness.as_deref(),
                    model: Some(model),
                    thinking: thinking.as_deref(),
                    ..Self::default()
                },
            ),
        }
    }
}

fn position(index: usize) -> Result<i64, Error> {
    i64::try_from(index).map_err(Error::corrupt)
}

/// The prompt of run `run`, whose text its row holds.
pub(super) async fn run_prompt(
    db: &mut SqliteConnection,
    run: RunId,
    text: String,
) -> Result<Prompt, Error> {
    let run_key = run.stored();
    let rows = sqlx::query_as!(
        RefRow,
        "SELECT kind, path, directory, blob_id, name, mime, uri, title, thread, harness, model,
                thinking
         FROM run_prompt_refs WHERE run = ?1 ORDER BY position",
        run_key,
    )
    .fetch_all(db)
    .await?;
    Ok(Prompt {
        text,
        refs: rows
            .into_iter()
            .map(RefRow::into_ref)
            .collect::<Result<_, _>>()?,
    })
}

/// Replaces the references of run `run` with `prompt`'s. The caller writes
/// the text.
pub(super) async fn save_run_refs(
    db: &mut SqliteConnection,
    run: RunId,
    prompt: &Prompt,
) -> Result<(), Error> {
    let run_key = run.stored();
    sqlx::query!("DELETE FROM run_prompt_refs WHERE run = ?1", run_key)
        .execute(&mut *db)
        .await?;
    sqlx::query!(
        "DELETE FROM blob_refs WHERE owner_kind = 'run_input' AND owner_id = ?1",
        run_key,
    )
    .execute(&mut *db)
    .await?;
    for (index, target) in prompt.refs.iter().enumerate() {
        let position = position(index)?;
        let (kind, columns) = RefColumns::of(target);
        sqlx::query!(
            "INSERT INTO run_prompt_refs (run, position, kind, path, directory, blob_id, name,
                mime, uri, title, thread, harness, model, thinking)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            run_key,
            position,
            kind,
            columns.path,
            columns.directory,
            columns.blob_id,
            columns.name,
            columns.mime,
            columns.uri,
            columns.title,
            columns.thread,
            columns.harness,
            columns.model,
            columns.thinking,
        )
        .execute(&mut *db)
        .await?;
    }
    sqlx::query!(
        "INSERT OR IGNORE INTO blob_refs (owner_kind, owner_id, digest)
         SELECT 'run_input', ?1, blob_id FROM run_prompt_refs
         WHERE run = ?1 AND blob_id IS NOT NULL",
        run_key,
    )
    .execute(&mut *db)
    .await?;
    Ok(())
}

/// The prompt of draft `draft`, whose text its row holds.
pub(super) async fn draft_prompt(
    db: &mut SqliteConnection,
    draft: DraftId,
    text: String,
) -> Result<Prompt, Error> {
    let draft_key = draft.stored();
    let rows = sqlx::query_as!(
        RefRow,
        "SELECT kind, path, directory, blob_id, name, mime, uri, title, thread, harness, model,
                thinking
         FROM draft_prompt_refs WHERE draft = ?1 ORDER BY position",
        draft_key,
    )
    .fetch_all(db)
    .await?;
    Ok(Prompt {
        text,
        refs: rows
            .into_iter()
            .map(RefRow::into_ref)
            .collect::<Result<_, _>>()?,
    })
}

/// Writes the references of a newly written draft `draft`. The caller writes
/// the text.
pub(super) async fn save_draft_refs(
    db: &mut SqliteConnection,
    draft: DraftId,
    prompt: &Prompt,
) -> Result<(), Error> {
    let draft_key = draft.stored();
    sqlx::query!(
        "DELETE FROM blob_refs WHERE owner_kind = 'draft' AND owner_id = ?1",
        draft_key,
    )
    .execute(&mut *db)
    .await?;
    for (index, target) in prompt.refs.iter().enumerate() {
        let position = position(index)?;
        let (kind, columns) = RefColumns::of(target);
        sqlx::query!(
            "INSERT INTO draft_prompt_refs (draft, position, kind, path, directory, blob_id, name,
                mime, uri, title, thread, harness, model, thinking)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            draft_key,
            position,
            kind,
            columns.path,
            columns.directory,
            columns.blob_id,
            columns.name,
            columns.mime,
            columns.uri,
            columns.title,
            columns.thread,
            columns.harness,
            columns.model,
            columns.thinking,
        )
        .execute(&mut *db)
        .await?;
    }
    sqlx::query!(
        "INSERT OR IGNORE INTO blob_refs (owner_kind, owner_id, digest)
         SELECT 'draft', ?1, blob_id FROM draft_prompt_refs
         WHERE draft = ?1 AND blob_id IS NOT NULL",
        draft_key,
    )
    .execute(&mut *db)
    .await?;
    Ok(())
}
