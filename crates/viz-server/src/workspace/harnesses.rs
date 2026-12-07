//! The harness catalogue: what each configured harness offers.
//!
//! The list answers from the stored catalogue. A refresh runs in the
//! background, one at a time per harness, when a catalogue was never fetched
//! or is an hour old; a failed refresh is retried after five minutes. Each
//! refresh is announced, so clients list harnesses again. Whether a harness
//! can run is not tracked: a turn that fails says why in its own transcript.

use std::{collections::HashSet, path::Path, sync::Arc};

use futures_util::{StreamExt as _, stream::FuturesUnordered};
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
            .read(async move |db| {
                let __sqlx_arg19_0 = names;
                let rows = sqlx::query!(
                    "SELECT CAST(names.value AS TEXT) AS \"name!: String\",
                            catalogs.data AS \"data: Option<String>\",
                            catalogs.commands AS commands,
                            catalogs.checked_at AS checked_at, catalogs.failed_at AS failed_at
                     FROM json_each(?1) AS names
                     LEFT JOIN harness_catalogs AS catalogs ON catalogs.name = names.value",
                    __sqlx_arg19_0,
                )
                .fetch_all(&mut *db)
                .await?;
                Ok(rows
                    .into_iter()
                    .map(|row| {
                        let catalog = row.data.and_then(|data| {
                            serde_json::from_str::<Option<viz_acp::Catalog>>(&data)
                                .ok()
                                .flatten()
                        });
                        let commands = row
                            .commands
                            .and_then(|data| serde_json::from_str(&data).ok())
                            .unwrap_or_default();
                        (row.name, catalog, row.checked_at, row.failed_at, commands)
                    })
                    .collect::<Vec<_>>())
            })
            .await?;
        let mut harnesses = Vec::with_capacity(stored.len());
        for (name, catalog, checked_at, failed_at, commands) in stored {
            let Some(config) = self.harnesses.get(&name) else {
                continue;
            };
            if refresh_due(now, checked_at, failed_at) {
                if self.checks.send(name.clone()).is_err() {
                    tracing::debug!("the harness checker stopped");
                }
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
            .read(async move |db| {
                let __sqlx_arg20_0 = name_owned.clone();
                let times = sqlx::query!(
                    "SELECT checked_at, failed_at FROM harness_catalogs WHERE name = ?1",
                    __sqlx_arg20_0,
                )
                .fetch_optional(&mut *db)
                .await?;
                let due = times.as_ref().is_none_or(|times| {
                    refresh_due(store::now(), times.checked_at, times.failed_at)
                });
                let stored = load_catalog(db, &name_owned).await?;
                Ok((due, stored))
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
        self.db.write(async move |tx| {
            match &result {
                Ok(catalog) => {
                    save_catalog(tx, &name, catalog).await?;
                    let __sqlx_arg21_0 = name;
                    let __sqlx_arg21_1 = store::now();
                    sqlx::query!(
                        "UPDATE harness_catalogs SET checked_at = ?2, failed_at = NULL WHERE name = ?1", __sqlx_arg21_0, __sqlx_arg21_1,)
                    .execute(&mut **tx)
                    .await?;
                    tx.after(move || ws.harnesses_changed());
                }
                Err(_) => {
                    let __sqlx_arg22_0 = name;
                    let __sqlx_arg22_1 = "null";
                    let __sqlx_arg22_2 = store::now();
                    sqlx::query!(
                        "INSERT INTO harness_catalogs (name, data, failed_at) VALUES (?1, ?2, ?3)
                         ON CONFLICT(name) DO UPDATE SET failed_at = excluded.failed_at", __sqlx_arg22_0, __sqlx_arg22_1, __sqlx_arg22_2,)
                    .execute(&mut **tx)
                    .await?;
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
            .read(async move |db| load_catalog(db, &name_owned).await)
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
                .write(async move |tx| {
                    save_catalog(tx, &name_owned, &updated).await?;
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
