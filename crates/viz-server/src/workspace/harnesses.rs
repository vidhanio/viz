//! The harness catalogue: what each configured harness offers.
//!
//! The list answers from the stored catalogue. A refresh runs in the
//! background, one at a time per harness, when a catalogue was never fetched
//! or is an hour old; a failed refresh is retried after five minutes. Each
//! refresh is announced, so clients list harnesses again. Whether a harness
//! can run is not tracked: a turn that fails says why in its own transcript.

use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use rusqlite::params;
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
const RETRY_AFTER: Duration = Duration::from_mins(5);

/// Refreshes under way, and when each harness's last refresh failed.
#[derive(Default)]
pub(super) struct Checks(Mutex<HashMap<String, Option<Instant>>>);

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
                    "SELECT names.value, catalogs.data, catalogs.commands, catalogs.checked_at
                     FROM json_each(?1) AS names
                     LEFT JOIN harness_catalogs AS catalogs ON catalogs.name = names.value",
                )?;
                Ok(query
                    .query_map([names], |row| {
                        let catalog = row
                            .get::<_, Option<String>>(1)?
                            .and_then(|data| serde_json::from_str::<viz_acp::Catalog>(&data).ok());
                        let commands = row
                            .get::<_, Option<String>>(2)?
                            .and_then(|data| serde_json::from_str(&data).ok())
                            .unwrap_or_default();
                        let checked_at = row.get::<_, Option<i64>>(3)?;
                        Ok((row.get::<_, String>(0)?, catalog, checked_at, commands))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await?;
        let mut harnesses = Vec::with_capacity(stored.len());
        for (name, catalog, checked_at, commands) in stored {
            let Some(config) = self.harnesses.get(&name) else {
                continue;
            };
            if checked_at.is_none_or(|at| now - at > FRESH_FOR) {
                self.check(&name);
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

    /// Refreshes a harness's catalogue in the background unless one is under
    /// way or the last one failed recently.
    fn check(self: &Arc<Self>, name: &str) {
        {
            let mut checks = self.checks.0.lock().expect("workspace lock poisoned");
            match checks.get(name) {
                Some(None) => return,
                Some(Some(failed)) if failed.elapsed() < RETRY_AFTER => return,
                _ => {}
            }
            checks.insert(name.to_owned(), None);
        }
        let workspace = Arc::clone(self);
        let name = name.to_owned();
        self.jobs.spawn(async move {
            let result = workspace.run_check(&name).await;
            let mut checks = workspace.checks.0.lock().expect("workspace lock poisoned");
            match result {
                Ok(()) => {
                    checks.remove(&name);
                }
                Err(error) => {
                    tracing::warn!(harness = %name, error = &error as &dyn std::error::Error, "refreshing an ACP harness catalogue");
                    checks.insert(name, Some(Instant::now()));
                }
            }
        });
    }

    async fn run_check(self: &Arc<Self>, name: &str) -> Result<(), Error> {
        let (_, config) = self.harness(Some(name))?;
        let name_owned = name.to_owned();
        let stored = self
            .db
            .read(move |db| load_catalog(db, &name_owned))
            .await?;
        let catalog = acp::refresh(
            &self.harness_processes,
            config,
            self.default_cwd(),
            stored.as_ref(),
        )
        .await?;
        let name = name.to_owned();
        let ws = Arc::clone(self);
        self.db
            .write(move |tx| {
                save_catalog(tx, &name, &catalog)?;
                tx.execute(
                    "UPDATE harness_catalogs SET checked_at = ?2 WHERE name = ?1",
                    params![name, store::now()],
                )?;
                tx.after(move || ws.harnesses_changed());
                Ok(())
            })
            .await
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
