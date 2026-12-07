//! The harness catalogue: what each configured harness offers.
//!
//! The catalogue is a disposable copy of what each harness last reported, held
//! in memory: a restart probes again. The list answers from it. A refresh runs
//! in the background, one at a time per harness, when a catalogue was never
//! fetched or is an hour old; a failed refresh is retried after five minutes.
//! One task owns the reports and publishes each revision to readers; every
//! update arrives over its channel, and a changed report is announced so
//! clients list harnesses again. Whether a harness can run is not tracked: a
//! turn that fails says why in its own transcript.

use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::Arc,
};

use futures_util::{StreamExt as _, stream::FuturesUnordered};
use tokio::sync::{mpsc, oneshot, watch};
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
    /// Bumped whenever live learning changes what this report offers. A probe
    /// that started before a newer live report must not replace it.
    revision: u64,
}

impl Reported {
    fn refresh_due(&self, now: i64) -> bool {
        self.checked_at.is_none_or(|at| now - at > FRESH_FOR)
            && self.failed_at.is_none_or(|at| now - at >= RETRY_AFTER)
    }

    /// Merges a live session's options into the catalogue, and replaces the
    /// commands when the session reported any.
    fn learn(&mut self, snapshot: &SessionSnapshot) -> bool {
        let previous_catalog = self.catalog.clone();
        let previous_commands = self.commands.clone();
        if let Some(merged) =
            Catalog::merge(self.catalog.as_ref(), &snapshot.options, &snapshot.opened)
        {
            self.catalog = Some(merged);
        }
        if !snapshot.commands.is_empty() {
            self.commands.clone_from(&snapshot.commands);
        }
        self.catalog != previous_catalog || self.commands != previous_commands
    }

    /// Applies a completed refresh only when no live session reported anything
    /// newer while it ran.
    fn refreshed(&mut self, catalog: Catalog, revision: u64, at: i64) -> bool {
        self.checked_at = Some(at);
        self.failed_at = None;
        if self.revision != revision || self.catalog.as_ref() == Some(&catalog) {
            return false;
        }
        self.catalog = Some(catalog);
        self.revision += 1;
        true
    }

    const fn failed(&mut self, at: i64) {
        self.failed_at = Some(at);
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

/// A read-only view of the latest published reports.
#[derive(Debug, Clone)]
pub(super) struct Catalogue {
    reports: watch::Receiver<Arc<HashMap<String, Reported>>>,
    updates: mpsc::UnboundedSender<Update>,
}

/// The catalogue task's owned reports, its publish channel, and its update
/// inbox. Only the task holding this value mutates a report.
pub(super) struct CatalogueOwner {
    reports: HashMap<String, Reported>,
    published: watch::Sender<Arc<HashMap<String, Reported>>>,
    inbox: mpsc::UnboundedReceiver<Update>,
}

enum Update {
    Learned {
        harness: String,
        snapshot: Box<SessionSnapshot>,
        done: oneshot::Sender<()>,
    },
    Probed {
        harness: String,
        catalog: Option<Catalog>,
        revision: u64,
        reply: oneshot::Sender<Reported>,
    },
}

impl Catalogue {
    /// A catalogue with an empty report for each `configured` harness, so a
    /// harness no session has started yet is still checked on first listing.
    pub(super) fn new<'a>(
        configured: impl IntoIterator<Item = &'a String>,
    ) -> (Self, CatalogueOwner) {
        let reports: HashMap<_, _> = configured
            .into_iter()
            .map(|harness| (harness.clone(), Reported::default()))
            .collect();
        let (published, readers) = watch::channel(Arc::new(reports.clone()));
        let (updates, inbox) = mpsc::unbounded_channel();
        (
            Self {
                reports: readers,
                updates,
            },
            CatalogueOwner {
                reports,
                published,
                inbox,
            },
        )
    }

    /// The options a new session of `harness` starts from, if it reported any.
    pub(super) fn catalog(&self, harness: &str) -> Option<Catalog> {
        self.reports
            .borrow()
            .get(harness)
            .and_then(|reported| reported.catalog.clone())
    }

    fn reported(&self, harness: &str) -> Reported {
        self.reports
            .borrow()
            .get(harness)
            .cloned()
            .unwrap_or_default()
    }

    fn snapshot(&self, harness: &str) -> (u64, Option<Catalog>) {
        let reports = self.reports.borrow();
        reports.get(harness).map_or((0, None), |reported| {
            (reported.revision, reported.catalog.clone())
        })
    }

    /// Publishes what a live session of `harness` reported, after the owner
    /// has merged it into the latest report. Returns once readers can see it.
    pub(super) async fn learn(
        &self,
        harness: &str,
        snapshot: &SessionSnapshot,
    ) -> Result<(), Error> {
        let (done, applied) = oneshot::channel();
        self.updates
            .send(Update::Learned {
                harness: harness.to_owned(),
                snapshot: Box::new(snapshot.clone()),
                done,
            })
            .map_err(catalogue_closed_with)?;
        applied.await.map_err(catalogue_closed_with)
    }

    /// Merges a probe result into the latest report. A report learned while
    /// the probe ran is newer and wins.
    async fn probe(
        &self,
        harness: &str,
        catalog: Option<Catalog>,
        revision: u64,
    ) -> Result<Reported, Error> {
        let (reply, reported) = oneshot::channel();
        self.updates
            .send(Update::Probed {
                harness: harness.to_owned(),
                catalog,
                revision,
                reply,
            })
            .map_err(catalogue_closed_with)?;
        reported.await.map_err(catalogue_closed_with)
    }
}

fn catalogue_closed() -> Error {
    Error::unavailable("the harness catalogue stopped")
}

fn catalogue_closed_with(error: impl std::fmt::Display) -> Error {
    tracing::debug!(%error, "the harness catalogue stopped");
    catalogue_closed()
}

impl CatalogueOwner {
    /// Merges a live snapshot and publishes the resulting report, returning
    /// whether what clients see changed.
    fn learned(&mut self, harness: &str, snapshot: &SessionSnapshot) -> bool {
        let reported = self.reports.entry(harness.to_owned()).or_default();
        let changed = reported.learn(snapshot);
        if changed {
            reported.revision += 1;
        }
        self.publish();
        changed
    }

    /// Applies a refresh only to the report revision it started from.
    fn refreshed(&mut self, harness: &str, catalog: Catalog, revision: u64, at: i64) -> bool {
        let changed = self
            .reports
            .get_mut(harness)
            .is_some_and(|reported| reported.refreshed(catalog, revision, at));
        self.publish();
        changed
    }

    fn failed(&mut self, harness: &str, at: i64) {
        self.reports
            .entry(harness.to_owned())
            .or_default()
            .failed(at);
        self.publish();
    }

    fn probed(
        &mut self,
        harness: &str,
        catalog: Option<Catalog>,
        revision: u64,
    ) -> (Reported, bool) {
        let reported = self.reports.entry(harness.to_owned()).or_default();
        let changed = if reported.revision == revision
            && let Some(catalog) = catalog
            && reported.catalog.as_ref() != Some(&catalog)
        {
            reported.catalog = Some(catalog);
            reported.revision += 1;
            true
        } else {
            false
        };
        let reported = reported.clone();
        self.publish();
        (reported, changed)
    }

    fn publish(&self) {
        self.published.send_replace(Arc::new(self.reports.clone()));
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

    /// Owns the catalogue reports for the workspace's lifetime.
    pub(super) async fn catalogue(
        self: Arc<Self>,
        mut owner: CatalogueOwner,
        mut checks: mpsc::UnboundedReceiver<String>,
    ) {
        let mut active = HashSet::new();
        let mut running = FuturesUnordered::new();
        loop {
            tokio::select! {
                () = self.closing.cancelled() => return,
                Some(update) = owner.inbox.recv() => {
                    self.apply_catalogue_update(&mut owner, update);
                }
                Some(name) = checks.recv() => {
                    if !active.insert(name.clone()) {
                        continue;
                    }
                    let now = super::now();
                    let Some(reported) = owner.reports.get(&name) else {
                        active.remove(&name);
                        continue;
                    };
                    if !reported.refresh_due(now) {
                        active.remove(&name);
                        continue;
                    }
                    let revision = reported.revision;
                    let stored = reported.catalog.clone();
                    let ws = Arc::clone(&self);
                    running.push(async move {
                        let result = ws.run_check(&name, stored).await;
                        (name, revision, result)
                    });
                }
                Some((name, revision, result)) = running.next() => {
                    active.remove(&name);
                    let now = super::now();
                    match result {
                        Ok(catalog) => {
                            if owner.refreshed(&name, catalog, revision, now) {
                                self.harnesses_changed();
                            }
                        }
                        Err(error) => {
                            tracing::warn!(harness = %name, error = %viz_rpc::Report(&error), "refreshing an ACP harness catalogue");
                            owner.failed(&name, now);
                        }
                    }
                }
            }
        }
    }

    fn apply_catalogue_update(&self, owner: &mut CatalogueOwner, update: Update) {
        match update {
            Update::Learned {
                harness,
                snapshot,
                done,
            } => {
                if owner.learned(&harness, &snapshot) {
                    self.harnesses_changed();
                }
                if done.send(()).is_err() {
                    tracing::debug!("the catalogue learner stopped waiting");
                }
            }
            Update::Probed {
                harness,
                catalog,
                revision,
                reply,
            } => {
                let (reported, changed) = owner.probed(&harness, catalog, revision);
                if changed {
                    self.harnesses_changed();
                }
                if reply.send(reported).is_err() {
                    tracing::debug!("the catalogue probe stopped waiting");
                }
            }
        }
    }

    async fn run_check(&self, name: &str, stored: Option<Catalog>) -> Result<Catalog, Error> {
        let (_, config) = self.harness(Some(name))?;
        Ok(acp::refresh(
            &self.harness_processes,
            config,
            self.default_cwd(),
            stored.as_ref(),
        )
        .await?)
    }

    /// The harness as listed once its catalogue knows `model`'s options,
    /// learning them from the harness when the catalogue lacks them.
    ///
    /// The entry is read after the catalogue update, so it is the same
    /// snapshot the next list returns; a learned profile is also announced,
    /// so every client relists.
    pub(crate) async fn probe_model(&self, name: &str, model: &str) -> Result<Harness, Error> {
        let (_, config) = self.harness(Some(name))?;
        let (revision, stored) = self.catalogue.snapshot(name);
        let (_, updated) = acp::catalog(
            &self.harness_processes,
            config,
            self.default_cwd(),
            stored.as_ref(),
            Some(model),
        )
        .await?;
        let reported = self.catalogue.probe(name, updated, revision).await?;
        Ok(reported.harness(self, name, config))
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
