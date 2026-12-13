//! A launch and its frozen delivery change in one SQLite transaction.
use std::{collections::BTreeMap, path::Path};

use sqlx::{
    SqlitePool,
    sqlite::{SqliteConnectOptions, SqliteJournalMode},
};
use viz_protocol::DraftId;

use super::{DraftData, DraftEffect, DraftMsg, DraftSync, LaunchSettings, PendingSubmission};
use crate::{SessionId, Ticket, core::Effect};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Shared by all environments on this client machine.
#[derive(Debug, Clone)]
pub struct Store {
    dir: std::path::PathBuf,
    pool: std::sync::Arc<tokio::sync::OnceCell<SqlitePool>>,
}

#[derive(Debug, Clone)]
pub(super) struct Row {
    pub settings: LaunchSettings,
    pub data: DraftData,
    pub updated_at: i64,
}

#[derive(Debug)]
struct Snapshot {
    id: DraftId,
    row: Row,
    revision: i64,
    pending: Option<PendingSubmission>,
}

impl Store {
    /// Resolve the store lazily on the first local effect.
    #[must_use]
    pub fn new(dir: std::path::PathBuf) -> Self {
        Self {
            dir,
            pool: std::sync::Arc::default(),
        }
    }

    /// Open and migrate the configured client database.
    ///
    /// # Errors
    /// Returns directory, SQLite or migration failures.
    async fn open(dir: &Path) -> Result<SqlitePool> {
        tokio::fs::create_dir_all(dir).await?;
        let pool = SqlitePool::connect_with(
            SqliteConnectOptions::new()
                .filename(dir.join("client.sqlite"))
                .create_if_missing(true)
                .journal_mode(SqliteJournalMode::Wal),
        )
        .await?;
        sqlx::migrate!().run(&pool).await?;
        Ok(pool)
    }

    async fn load(pool: &SqlitePool, env: &str) -> Result<Vec<Snapshot>> {
        let rows = sqlx::query!(
            r#"SELECT d.draft, settings, prompt, updated_at, revision, p.submission AS "submission?"
               FROM launch_drafts d LEFT JOIN pending_submissions p USING(environment, draft)
               WHERE d.environment = ?"#,
            env,
        )
        .fetch_all(pool)
        .await?;
        rows.into_iter()
            .map(|row| {
                Ok(Snapshot {
                    id: row.draft.parse()?,
                    row: Row {
                        settings: serde_json::from_str(&row.settings)?,
                        data: serde_json::from_str(&row.prompt)?,
                        updated_at: row.updated_at,
                    },
                    revision: row.revision,
                    pending: row
                        .submission
                        .as_deref()
                        .map(serde_json::from_str)
                        .transpose()?,
                })
            })
            .collect()
    }

    async fn write(pool: &SqlitePool, env: &str, write: &Write) -> Result<Option<i64>> {
        let id = write.id.to_string();
        let mut tx = pool.begin().await?;
        if let Some(revision) = write.expected {
            let removed = sqlx::query!(
                "DELETE FROM launch_drafts WHERE environment=? AND draft=? AND revision=?",
                env,
                id,
                revision
            )
            .execute(&mut *tx)
            .await?;
            if removed.rows_affected() == 0 {
                return Err("Launch draft changed in another editor".into());
            }
        }
        let mut revision = None;
        if let Some(row) = &write.row {
            let settings = serde_json::to_string(&row.settings)?;
            let prompt = serde_json::to_string(&row.data)?;
            let saved = sqlx::query!(
                "INSERT INTO launch_drafts(environment, draft, settings, prompt, updated_at)
                 VALUES (?, ?, ?, ?, ?)",
                env,
                id,
                settings,
                prompt,
                row.updated_at
            )
            .execute(&mut *tx)
            .await?;
            revision = Some(saved.last_insert_rowid());
            if let Some(pending) = &write.pending {
                let json = serde_json::to_string(pending)?;
                sqlx::query!(
                    "INSERT INTO pending_submissions(environment,draft,submission) VALUES(?,?,?)",
                    env,
                    id,
                    json
                )
                .execute(&mut *tx)
                .await?;
            }
        }
        tx.commit().await?;
        Ok(revision)
    }
}

#[derive(Debug)]
struct Write {
    id: DraftId,
    ticket: Ticket,
    expected: Option<i64>,
    row: Option<Row>,
    pending: Option<PendingSubmission>,
}

/// One environment-scoped database operation, independent of the RPC session.
#[derive(Debug)]
pub struct LocalJob {
    environment: String,
    write: Option<Box<Write>>,
}

/// Completion of a local operation.
#[derive(Debug)]
pub struct LocalReply {
    environment: String,
    result: Completion,
}

#[derive(Debug)]
enum Completion {
    Loaded(Result<Vec<Snapshot>>),
    Saved(Box<Write>, Result<Option<i64>>),
}

impl LocalJob {
    /// Execute the effect without a server connection.
    pub async fn run(self, store: &Store) -> DraftMsg {
        let environment = self.environment;
        let pool = store.pool.get_or_try_init(|| Store::open(&store.dir)).await;
        let result = match self.write {
            None => Completion::Loaded(match pool {
                Ok(pool) => Store::load(pool, &environment).await,
                Err(error) => Err(error),
            }),
            Some(write) => {
                let result = match pool {
                    Ok(pool) => Store::write(pool, &environment, &write).await,
                    Err(error) => Err(error),
                };
                Completion::Saved(write, result)
            }
        };
        DraftMsg::Local(Box::new(LocalReply {
            environment,
            result,
        }))
    }
}

#[derive(Debug, Default)]
pub(super) struct Launches {
    environment: Option<String>,
    pub(super) rows: BTreeMap<DraftId, Row>,
    revisions: BTreeMap<DraftId, i64>,
    pub(super) dirty: BTreeMap<DraftId, Ticket>,
    sending: BTreeMap<DraftId, Ticket>,
}

impl Launches {
    pub(super) fn load(&mut self, environment: &str, out: &mut Vec<Effect>) {
        if self.environment.is_none() {
            self.environment = Some(environment.to_owned());
            out.push(Effect::Draft(DraftEffect::Local(Box::new(LocalJob {
                environment: environment.to_owned(),
                write: None,
            }))));
        }
    }

    pub(super) fn dispatch(
        &mut self,
        id: DraftId,
        pending: Option<&PendingSubmission>,
        out: &mut Vec<Effect>,
    ) {
        if self.sending.contains_key(&id) {
            return;
        }
        let Some(environment) = self.environment.clone() else {
            return;
        };
        let ticket = self.dirty[&id];
        self.sending.insert(id, ticket);
        let write = Write {
            id,
            ticket,
            expected: self.revisions.get(&id).copied(),
            row: self.rows.get(&id).cloned(),
            pending: pending.cloned(),
        };
        out.push(Effect::Draft(DraftEffect::Local(Box::new(LocalJob {
            environment,
            write: Some(Box::new(write)),
        }))));
    }
}

impl LocalReply {
    /// The issuing environment owns the result even after a switch.
    pub(crate) fn environment(&self) -> &str {
        &self.environment
    }

    pub(super) fn apply(
        self,
        drafts: &mut DraftSync,
        online: Option<SessionId>,
        out: &mut Vec<Effect>,
    ) {
        let launches = &mut drafts.launches;
        if launches.environment.as_ref() != Some(&self.environment) {
            return;
        }
        match self.result {
            Completion::Loaded(Ok(rows)) => {
                for snapshot in rows {
                    let id = snapshot.id;
                    if launches.dirty.contains_key(&id) {
                        continue;
                    }
                    launches.rows.insert(id, snapshot.row);
                    launches.revisions.insert(id, snapshot.revision);
                    if let Some(pending) = snapshot.pending {
                        drafts.submissions.insert(id, pending);
                    }
                }
            }
            Completion::Loaded(Err(error)) => {
                out.push(Effect::Draft(DraftEffect::Failed(error.to_string())));
            }
            Completion::Saved(write, result) => {
                let id = write.id;
                if launches.sending.get(&id) != Some(&write.ticket) {
                    return;
                }
                launches.sending.remove(&id);
                match result {
                    Ok(revision) => {
                        if let Some(revision) = revision {
                            launches.revisions.insert(id, revision);
                        } else {
                            launches.revisions.remove(&id);
                        }
                        if launches.dirty.get(&id) == Some(&write.ticket) {
                            launches.dirty.remove(&id);
                        }
                        if let Some(sent) = write.pending
                            && let Some(pending) = drafts.submissions.get_mut(&id)
                            && pending.committed(&sent)
                            && let Some(session) = online
                        {
                            out.push(pending.issue(session, drafts.tickets.next()));
                        }
                        drafts.dispatch(id, out);
                    }
                    Err(error) => {
                        if drafts
                            .submissions
                            .get(&id)
                            .is_some_and(PendingSubmission::saving)
                        {
                            drafts.submissions.remove(&id);
                        }
                        out.push(Effect::Draft(DraftEffect::Failed(error.to_string())));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
impl LocalJob {
    pub(super) fn draft(&self) -> Option<(DraftId, String)> {
        let write = self.write.as_ref()?;
        Some((write.id, write.row.as_ref()?.data.text.clone()))
    }

    pub(super) fn succeed(self) -> DraftMsg {
        let result = self.write.map_or_else(
            || Completion::Loaded(Ok(Vec::new())),
            |write| Completion::Saved(write, Ok(Some(1))),
        );
        DraftMsg::Local(Box::new(LocalReply {
            environment: self.environment,
            result,
        }))
    }
}
