//! The harness catalogue: what each configured harness offers and whether it
//! can run threads.
//!
//! The list answers from what the last check stored. Checks run in the
//! background, one at a time per harness, when a harness was never checked or
//! its result is old; a turn that fails because the user is signed out or out
//! of usage records that at once. Each change is announced, so clients list
//! harnesses again.

use std::{
    collections::HashSet,
    path::Path,
    sync::{Arc, Mutex},
};

use rusqlite::{Connection, params};
use viz_protocol::{HarnessIcon, HarnessStatus, ThreadId};

use super::{
    Workspace,
    sessions::{load_catalog, save_catalog},
    store,
};
use crate::{
    acp,
    error::Error,
    wire::{ConfigOption, Harness},
};

/// How long a check stands, in milliseconds: a working harness is checked
/// hourly, one with a problem every five minutes.
const READY_FOR: i64 = 60 * 60 * 1000;
const PROBLEM_FOR: i64 = 5 * 60 * 1000;

/// Harnesses with a check under way.
#[derive(Default)]
pub(super) struct Checks(Mutex<HashSet<String>>);

impl Workspace {
    /// Every configured harness as last checked. Starts checks for the stale.
    pub(super) async fn list_harnesses(self: &Arc<Self>) -> Result<Vec<Harness>, Error> {
        let now = store::now();
        let names = store::json(&self.harnesses.keys().collect::<Vec<_>>())?;
        let stored = self
            .db
            .read(move |db| {
                let mut query = db.prepare_cached(
                    "SELECT names.value, catalogs.data, catalogs.commands, states.status, states.checked_at
                     FROM json_each(?1) AS names
                     LEFT JOIN harness_catalogs AS catalogs ON catalogs.name = names.value
                     LEFT JOIN harness_status AS states ON states.name = names.value",
                )?;
                Ok(query.query_map([names], |row| {
                    let catalog = row.get::<_, Option<String>>(1)?
                        .and_then(|data| serde_json::from_str::<viz_acp::Catalog>(&data).ok());
                    let commands = row.get::<_, Option<String>>(2)?
                        .and_then(|data| serde_json::from_str(&data).ok())
                        .unwrap_or_default();
                    let status = row.get::<_, Option<String>>(3)?
                        .and_then(|data| serde_json::from_str(&data).ok());
                    let checked_at = row.get::<_, Option<i64>>(4)?;
                    Ok((row.get::<_, String>(0)?, catalog, status.zip(checked_at), commands))
                })?.collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await?;
        let mut harnesses = Vec::with_capacity(stored.len());
        for (name, catalog, saved_status, commands) in stored {
            let Some(config) = self.harnesses.get(&name) else {
                continue;
            };
            let (status, checked_at) = saved_status
                .map_or((HarnessStatus::Unchecked, None), |(status, at)| {
                    (status, Some(at))
                });
            let stale_after = if status == HarnessStatus::Ready {
                READY_FOR
            } else {
                PROBLEM_FOR
            };
            if checked_at.is_none_or(|at| now - at > stale_after) {
                self.check(&name);
            }
            let options = catalog.map_or_else(Vec::new, |catalog| catalog.options(config, None));
            harnesses.push(Harness {
                name: self.harness_name(&name).to_owned(),
                default: self.default_harness.as_deref() == Some(name.as_str()),
                icon: icon(&config.command),
                id: name,
                status,
                checked_at,
                options,
                commands,
            });
        }
        harnesses.sort_unstable_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
        Ok(harnesses)
    }

    /// Checks a harness in the background unless a check is under way.
    fn check(self: &Arc<Self>, name: &str) {
        if !self
            .checks
            .0
            .lock()
            .expect("workspace lock poisoned")
            .insert(name.to_owned())
        {
            return;
        }
        let workspace = Arc::clone(self);
        let name = name.to_owned();
        self.jobs.spawn(async move {
            if let Err(error) = workspace.run_check(&name).await {
                tracing::warn!(harness = %name, %error, "checking an ACP harness");
            }
            workspace
                .checks
                .0
                .lock()
                .expect("workspace lock poisoned")
                .remove(&name);
        });
    }

    async fn run_check(&self, name: &str) -> Result<(), Error> {
        let (_, config) = self.harness(Some(name))?;
        let name_owned = name.to_owned();
        let stored = self
            .db
            .read(move |db| load_catalog(db, &name_owned))
            .await?;
        let checked = acp::refresh(
            &self.harness_processes,
            config,
            self.default_cwd(),
            stored.as_ref(),
        )
        .await;
        let name_owned = name.to_owned();
        self.db
            .write(move |tx| {
                let status = match checked {
                    Ok(catalog) => {
                        save_catalog(tx, &name_owned, &catalog)?;
                        HarnessStatus::Ready
                    }
                    Err(error) => {
                        acp::availability(&error).unwrap_or_else(|| HarnessStatus::Failed {
                            message: error.to_string(),
                        })
                    }
                };
                save_status(tx, &name_owned, &status)
            })
            .await?;
        self.harnesses_changed();
        Ok(())
    }

    /// Records what a thread's failed turn says about its harness.
    pub(super) async fn harness_failed(&self, thread: ThreadId, error: &Error) {
        let Error::Harness(error) = error else {
            return;
        };
        let Ok(name) = self
            .db
            .read(move |db| {
                Ok(store::StoredThread::require(db, thread)?
                    .into_binding()
                    .harness)
            })
            .await
        else {
            return;
        };
        let Some(
            status @ (HarnessStatus::NotInstalled { .. }
            | HarnessStatus::SignedOut { .. }
            | HarnessStatus::LimitReached { .. }),
        ) = acp::availability(error)
        else {
            return;
        };
        let name_for_write = name.clone();
        if let Err(error) = self
            .db
            .write(move |tx| save_status(tx, &name_for_write, &status))
            .await
        {
            tracing::warn!(harness = %name, %error, "recording an ACP harness status");
        }
        self.harnesses_changed();
    }

    /// The options a new thread with `model` starts with, learning them from
    /// the harness when the catalogue lacks them.
    pub(super) async fn harness_options(
        &self,
        name: &str,
        model: Option<&str>,
    ) -> Result<Vec<ConfigOption>, Error> {
        let (_, config) = self.harness(Some(name))?;
        let name_owned = name.to_owned();
        let stored = self
            .db
            .read(move |db| load_catalog(db, &name_owned))
            .await?;
        let (options, updated) = acp::catalog(
            &self.harness_processes,
            config,
            self.default_cwd(),
            stored.as_ref(),
            model,
        )
        .await?;
        if let Some(updated) = updated {
            let name_owned = name.to_owned();
            self.db
                .write(move |tx| save_catalog(tx, &name_owned, &updated))
                .await?;
        }
        Ok(options)
    }
}

/// The mark for a harness command, by its file name.
fn icon(command: &str) -> HarnessIcon {
    let name = Path::new(command)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(command);
    match name {
        name if name.starts_with("claude") => HarnessIcon::Claude,
        name if name.starts_with("codex") => HarnessIcon::Codex,
        "agy" | "antigravity" | "gemini" | "gemini-cli" => HarnessIcon::Gemini,
        "omp" => HarnessIcon::Omp,
        name if name.starts_with("pi") => HarnessIcon::Pi,
        _ => HarnessIcon::Acp,
    }
}

fn save_status(db: &Connection, name: &str, status: &HarnessStatus) -> Result<(), Error> {
    db.execute(
        "INSERT INTO harness_status (name, status, checked_at) VALUES (?1, ?2, ?3)
         ON CONFLICT (name) DO UPDATE SET status = excluded.status,
            checked_at = excluded.checked_at",
        params![name, store::json(status)?, store::now()],
    )?;
    Ok(())
}
