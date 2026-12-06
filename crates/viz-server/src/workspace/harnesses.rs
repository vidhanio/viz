//! The harness catalogue: what each configured harness offers.
//!
//! The list answers from the stored catalogue. A refresh runs in the
//! background, one at a time per harness, when a catalogue was never fetched
//! or is an hour old; a failed refresh is retried after five minutes. Each
//! refresh is announced, so clients list harnesses again. Whether a harness
//! can run is not tracked: a turn that fails says why in its own transcript.

use std::{collections::HashSet, path::Path, sync::Arc};

use futures_util::{StreamExt as _, stream::FuturesUnordered};
use rusqlite::{OptionalExtension as _, params};
use tokio::sync::mpsc;
use viz_protocol::HarnessIcon;

use super::{
    Workspace,
    sessions::{load_catalog, save_catalog},
    store,
};
use crate::{acp, error::Error, wire::Harness};

/// How long a fetched catalogue stands, in milliseconds.
const FRESH_FOR: i64 = 60 * 60 * 1000;
/// How long to wait before retrying a failed refresh.
const RETRY_AFTER: i64 = 5 * 60 * 1000;

fn refresh_due(now: i64, checked_at: Option<i64>, failed_at: Option<i64>) -> bool {
    checked_at.is_none_or(|at| now - at > FRESH_FOR)
        && failed_at.is_none_or(|at| now - at >= RETRY_AFTER)
}

impl Workspace {
    /// Every configured harness's stored catalogue. Starts refreshes for the
    /// stale.
    pub(super) async fn list_harnesses(self: &Arc<Self>) -> Result<Vec<Harness>, Error> {
        let mut harnesses = self
            .stored_harnesses(self.harnesses.keys().map(String::as_str).collect())
            .await?;
        harnesses.sort_unstable_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
        Ok(harnesses)
    }

    /// The named harnesses as their stored catalogues describe them now,
    /// skipping names that aren't configured. Starts refreshes for the stale.
    async fn stored_harnesses(self: &Arc<Self>, names: Vec<&str>) -> Result<Vec<Harness>, Error> {
        let now = store::now();
        let names = store::json(&names)?;
        let stored = self
            .db
            .read(move |db| {
                let mut query = db.prepare_cached(
                    "SELECT names.value, catalogs.data, catalogs.commands, catalogs.checked_at, catalogs.failed_at
                     FROM json_each(?1) AS names
                     LEFT JOIN harness_catalogs AS catalogs ON catalogs.name = names.value",
                )?;
                Ok(query
                    .query_map([names], |row| {
                        let catalog = row
                            .get::<_, Option<String>>(1)?
                            .and_then(|data| serde_json::from_str::<Option<viz_acp::Catalog>>(&data).ok().flatten());
                        let commands = row
                            .get::<_, Option<String>>(2)?
                            .and_then(|data| serde_json::from_str(&data).ok())
                            .unwrap_or_default();
                        let checked_at = row.get::<_, Option<i64>>(3)?;
                        Ok((row.get::<_, String>(0)?, catalog, checked_at, row.get::<_, Option<i64>>(4)?, commands))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await?;
        let mut harnesses = Vec::with_capacity(stored.len());
        for (name, catalog, checked_at, failed_at, commands) in stored {
            let Some(config) = self.harnesses.get(&name) else {
                continue;
            };
            if refresh_due(now, checked_at, failed_at) {
                let _ = self.checks.send(name.clone());
            }
            let options = catalog.map_or_else(Vec::new, |catalog| catalog.options(config, None));
            harnesses.push(Harness {
                name: self.harness_name(&name).to_owned(),
                default: self.default_harness.as_deref() == Some(name.as_str()),
                icon: icon(&config.command),
                id: name,
                options,
                commands,
            });
        }
        Ok(harnesses)
    }

    pub(super) async fn catalogue(self: Arc<Self>, mut inbox: mpsc::UnboundedReceiver<String>) {
        let mut active = HashSet::new();
        let mut checks = FuturesUnordered::new();
        loop {
            tokio::select! {
                () = self.closing.cancelled() => return,
                Some(name) = inbox.recv() => {
                    if active.insert(name.clone()) {
                        let ws = Arc::clone(&self);
                        checks.push(async move {
                            if let Err(error) = ws.run_check(&name).await {
                                tracing::warn!(harness = %name, error = %viz_rpc::Report(&error), "refreshing an ACP harness catalogue");
                            }
                            name
                        });
                    }
                }
                Some(name) = checks.next() => { active.remove(&name); }
            }
        }
    }

    async fn run_check(self: &Arc<Self>, name: &str) -> Result<(), Error> {
        let (_, config) = self.harness(Some(name))?;
        let name_owned = name.to_owned();
        let (due, stored) = self
            .db
            .read(move |db| {
                let times = db
                    .query_row(
                        "SELECT checked_at, failed_at FROM harness_catalogs WHERE name = ?1",
                        [&name_owned],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?;
                let due = times
                    .is_none_or(|(checked, failed)| refresh_due(store::now(), checked, failed));
                Ok((due, load_catalog(db, &name_owned)?))
            })
            .await?;
        if !due {
            return Ok(());
        }
        let result = acp::refresh(
            &self.harness_processes,
            config,
            self.default_cwd(),
            stored.as_ref(),
        )
        .await;
        let name = name.to_owned();
        let ws = Arc::clone(self);
        self.db.write(move |tx| {
            match &result {
                Ok(catalog) => {
                    save_catalog(tx, &name, catalog)?;
                    tx.execute(
                        "UPDATE harness_catalogs SET checked_at = ?2, failed_at = NULL WHERE name = ?1",
                        params![name, store::now()],
                    )?;
                    tx.after(move || ws.harnesses_changed());
                }
                Err(_) => {
                    tx.execute(
                        "INSERT INTO harness_catalogs (name, data, failed_at) VALUES (?1, ?2, ?3)
                         ON CONFLICT(name) DO UPDATE SET failed_at = excluded.failed_at",
                        params![name, "null", store::now()],
                    )?;
                }
            }
            Ok(result)
        }).await?.map(drop).map_err(Error::from)
    }

    /// The harness as listed once its catalogue knows `model`'s options,
    /// learning them from the harness when the catalogue lacks them.
    ///
    /// The entry is read after the catalogue write, so it is the same
    /// authoritative snapshot the next list returns; a learned profile is also
    /// announced, so every client relists.
    pub(super) async fn probe_model(
        self: &Arc<Self>,
        name: &str,
        model: &str,
    ) -> Result<Harness, Error> {
        let (_, config) = self.harness(Some(name))?;
        let name_owned = name.to_owned();
        let stored = self
            .db
            .read(move |db| load_catalog(db, &name_owned))
            .await?;
        let (_, updated) = acp::catalog(
            &self.harness_processes,
            config,
            self.default_cwd(),
            stored.as_ref(),
            Some(model),
        )
        .await?;
        if let Some(updated) = updated {
            let name_owned = name.to_owned();
            let ws = Arc::clone(self);
            self.db
                .write(move |tx| {
                    save_catalog(tx, &name_owned, &updated)?;
                    tx.after(move || ws.harnesses_changed());
                    Ok(())
                })
                .await?;
        }
        self.stored_harnesses(vec![name])
            .await?
            .pop()
            .ok_or_else(|| Error::not_found("harness"))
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
