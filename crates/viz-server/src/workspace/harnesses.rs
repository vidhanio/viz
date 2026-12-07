//! The harness catalogue: what each configured harness offers.
//!
//! The catalogue is a disposable copy of what each harness last reported, held
//! in memory: a restart probes again. The list answers from it. A refresh runs
//! in the background, one at a time per harness, when a catalogue was never
//! fetched or is an hour old; a failed refresh is retried after five minutes.
//! Each refresh is announced, so clients list harnesses again. Whether a
//! harness can run is not tracked: a turn that fails says why in its own
//! transcript.

use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::Arc,
};

use futures_util::{StreamExt as _, stream::FuturesUnordered};
use tokio::sync::{mpsc, watch};
use viz_acp::{Catalog, SessionSnapshot};
use viz_protocol::{HarnessIcon, SlashCommand};

use super::Workspace;
use crate::{acp, config::HarnessConfig, error::Error, wire::Harness};

/// How long a fetched catalogue stands, in milliseconds.
const FRESH_FOR: i64 = 60 * 60 * 1000;
/// How long to wait before retrying a failed refresh.
const RETRY_AFTER: i64 = 5 * 60 * 1000;

/// What one harness last reported.
#[derive(Debug, Clone, Default)]
struct Reported {
    catalog: Option<Catalog>,
    commands: Vec<SlashCommand>,
    checked_at: Option<i64>,
    failed_at: Option<i64>,
}

impl Reported {
    fn refresh_due(&self, now: i64) -> bool {
        self.checked_at.is_none_or(|at| now - at > FRESH_FOR)
            && self.failed_at.is_none_or(|at| now - at >= RETRY_AFTER)
    }

    /// Merges a live session's options into the catalogue, and replaces the
    /// commands when the session reported any.
    fn learn(&mut self, snapshot: &SessionSnapshot) {
        if let Some(merged) =
            Catalog::merge(self.catalog.as_ref(), &snapshot.options, &snapshot.opened)
        {
            self.catalog = Some(merged);
        }
        if !snapshot.commands.is_empty() {
            self.commands.clone_from(&snapshot.commands);
        }
    }

    fn harness(&self, workspace: &Workspace, id: &str, config: &HarnessConfig) -> Harness {
        Harness {
            name: workspace.harness_name(id).to_owned(),
            default: workspace.default_harness.as_deref() == Some(id),
            icon: icon(&config.command),
            id: id.to_owned(),
            options: self
                .catalog
                .as_ref()
                .map_or_else(Vec::new, |catalog| catalog.options(config, None)),
            commands: self.commands.clone(),
        }
    }
}

/// Every harness's last report, by harness id. Each update is one synchronous
/// closure on the watch value, so readers always see a whole report and no
/// borrow is held across an await.
#[derive(Debug, Clone)]
pub(super) struct Catalogue(watch::Sender<HashMap<String, Reported>>);

impl Catalogue {
    pub(super) fn new() -> Self {
        Self(watch::Sender::new(HashMap::new()))
    }

    /// The options a new session of `harness` starts from, if it reported any.
    pub(super) fn catalog(&self, harness: &str) -> Option<Catalog> {
        self.0
            .borrow()
            .get(harness)
            .and_then(|reported| reported.catalog.clone())
    }

    /// Learns what a live session of `harness` reported.
    pub(super) fn learn(&self, harness: &str, snapshot: &SessionSnapshot) {
        self.update(harness, |reported| reported.learn(snapshot));
    }

    fn reported(&self, harness: &str) -> Reported {
        self.0.borrow().get(harness).cloned().unwrap_or_default()
    }

    fn update(&self, harness: &str, change: impl FnOnce(&mut Reported)) {
        self.0
            .send_modify(|reports| change(reports.entry(harness.to_owned()).or_default()));
    }
}

impl Workspace {
    /// Every configured harness as last reported. Starts refreshes for the
    /// stale.
    pub(crate) fn list_harnesses(&self) -> Vec<Harness> {
        let now = super::now();
        let mut harnesses = Vec::with_capacity(self.harnesses.len());
        for (id, config) in &self.harnesses {
            let reported = self.catalogue.reported(id);
            if reported.refresh_due(now) && self.checks.send(id.clone()).is_err() {
                tracing::debug!("the harness checker stopped");
            }
            harnesses.push(reported.harness(self, id, config));
        }
        harnesses.sort_unstable_by(|left, right| {
            left.name.cmp(&right.name).then(left.id.cmp(&right.id))
        });
        harnesses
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

    async fn run_check(&self, name: &str) -> Result<(), Error> {
        let (_, config) = self.harness(Some(name))?;
        let stored = self.catalogue.reported(name);
        if !stored.refresh_due(super::now()) {
            return Ok(());
        }
        let result = acp::refresh(
            &self.harness_processes,
            config,
            self.default_cwd(),
            stored.catalog.as_ref(),
        )
        .await;
        let now = super::now();
        match result {
            Ok(catalog) => {
                self.catalogue.update(name, |reported| {
                    reported.catalog = Some(catalog);
                    reported.checked_at = Some(now);
                    reported.failed_at = None;
                });
                self.harnesses_changed();
                Ok(())
            }
            Err(error) => {
                self.catalogue
                    .update(name, |reported| reported.failed_at = Some(now));
                Err(error.into())
            }
        }
    }

    /// The harness as listed once its catalogue knows `model`'s options,
    /// learning them from the harness when the catalogue lacks them.
    ///
    /// The entry is read after the catalogue update, so it is the same
    /// snapshot the next list returns; a learned profile is also announced,
    /// so every client relists.
    pub(crate) async fn probe_model(&self, name: &str, model: &str) -> Result<Harness, Error> {
        let (_, config) = self.harness(Some(name))?;
        let stored = self.catalogue.catalog(name);
        let (_, updated) = acp::catalog(
            &self.harness_processes,
            config,
            self.default_cwd(),
            stored.as_ref(),
            Some(model),
        )
        .await?;
        if let Some(updated) = updated {
            self.catalogue
                .update(name, |reported| reported.catalog = Some(updated));
            self.harnesses_changed();
        }
        Ok(self.catalogue.reported(name).harness(self, name, config))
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
