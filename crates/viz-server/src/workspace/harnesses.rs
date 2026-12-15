//! The harness catalog: what each configured harness offers.
//!
//! The catalog is a disposable copy of what each harness last reported, held
//! in memory: a restart probes again. The list answers from it. A refresh runs
//! in the background, one at a time per harness, when a catalog was never
//! fetched or is an hour old; a failed refresh is retried after five minutes.
//! One task owns the reports and publishes each revision to readers; every
//! update arrives over its channel, and a changed report is announced with
//! the updated catalog. Whether a harness can run is not tracked: a turn that
//! fails says why in its own transcript.

use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::Arc,
};

use futures_util::{StreamExt as _, stream::FuturesUnordered};
use tokio::sync::{mpsc, oneshot, watch};
use viz_acp::{Catalog, SessionSnapshot};
use viz_protocol::{AgentInfo, HarnessIcon, SlashCommand};

use super::Workspace;
use crate::{acp, config::HarnessConfig, error::Error, wire::Harness};

/// How long a fetched catalog stands, in milliseconds.
const FRESH_FOR: i64 = 60 * 60 * 1000;
/// How long to wait before retrying a failed refresh.
const RETRY_AFTER: i64 = 5 * 60 * 1000;

/// What one harness last reported.
#[derive(Debug, Clone, Default)]
struct Reported {
    catalog: Option<Catalog>,
    commands: Vec<SlashCommand>,
    agent_info: Option<AgentInfo>,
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

    /// Merges a live session's options into the catalog, and replaces the
    /// commands when the session reported any.
    fn learn(&mut self, snapshot: &SessionSnapshot) -> bool {
        let previous_catalog = self.catalog.clone();
        let previous_commands = self.commands.clone();
        let previous_agent_info = self.agent_info.clone();
        if let Some(merged) =
            Catalog::merge(self.catalog.as_ref(), &snapshot.options, &snapshot.opened)
        {
            self.catalog = Some(merged);
        }
        if !snapshot.commands.is_empty() {
            self.commands.clone_from(&snapshot.commands);
        }
        if let Some(info) = &snapshot.agent_info {
            self.agent_info = Some(info.clone());
        }
        self.catalog != previous_catalog
            || self.commands != previous_commands
            || self.agent_info != previous_agent_info
    }

    /// Applies a completed refresh only when no live session reported anything
    /// newer while it ran.
    fn refreshed(&mut self, catalog: Catalog, revision: u64, at: i64) -> bool {
        self.checked_at = Some(at);
        self.failed_at = None;
        if self.revision != revision {
            return false;
        }
        let info_changed = catalog
            .agent_info()
            .is_some_and(|info| self.agent_info.as_ref() != Some(info));
        let catalog_changed = self.catalog.as_ref() != Some(&catalog);
        if !catalog_changed && !info_changed {
            return false;
        }
        if let Some(info) = catalog.agent_info() {
            self.agent_info = Some(info.clone());
        }
        self.catalog = Some(catalog);
        self.revision += 1;
        true
    }

    const fn failed(&mut self, at: i64) {
        self.failed_at = Some(at);
    }

    /// Applies a model probe result. A newer refresh or live session that
    /// landed while the probe ran keeps its catalog, gaining only the model
    /// profiles and identity the probe learned.
    fn probed(&mut self, catalog: Option<Catalog>, revision: u64) -> bool {
        let Some(catalog) = catalog else {
            return false;
        };
        if self.revision == revision {
            let info_changed = catalog
                .agent_info()
                .is_some_and(|info| self.agent_info.as_ref() != Some(info));
            let catalog_changed = self.catalog.as_ref() != Some(&catalog);
            if !catalog_changed && !info_changed {
                return false;
            }
            if let Some(info) = catalog.agent_info() {
                self.agent_info = Some(info.clone());
            }
            self.catalog = Some(catalog);
            self.revision += 1;
            return true;
        }
        let catalog_changed = if let Some(current) = self.catalog.as_mut() {
            current.merge_missing(&catalog)
        } else {
            self.catalog = Some(catalog.clone());
            true
        };
        let info_changed = catalog
            .agent_info()
            .is_some_and(|info| self.agent_info.as_ref() != Some(info));
        if info_changed {
            self.agent_info = catalog.agent_info().cloned();
        }
        let changed = catalog_changed || info_changed;
        if changed {
            self.revision += 1;
        }
        changed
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
            agent_info: self.agent_info.clone(),
        }
    }
}

/// A read-only view of the latest published reports.
#[derive(Debug, Clone)]
pub(super) struct Catalogs {
    reports: watch::Receiver<Arc<HashMap<String, Reported>>>,
    updates: mpsc::UnboundedSender<Update>,
}

/// The catalog task's owned reports, its publish channel, and its update
/// inbox. Only the task holding this value mutates a report.
pub(super) struct CatalogsOwner {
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

impl Catalogs {
    /// A catalog with an empty report for each `configured` harness, so a
    /// harness no session has started yet is still checked on first listing.
    pub(super) fn new<'a>(
        configured: impl IntoIterator<Item = &'a String>,
    ) -> (Self, CatalogsOwner) {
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
            CatalogsOwner {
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
            .map_err(catalog_closed_with)?;
        applied.await.map_err(catalog_closed_with)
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
            .map_err(catalog_closed_with)?;
        reported.await.map_err(catalog_closed_with)
    }
}

fn catalog_closed() -> Error {
    Error::unavailable("the harness catalog stopped")
}

fn catalog_closed_with(error: impl std::fmt::Display) -> Error {
    tracing::debug!(%error, "the harness catalog stopped");
    catalog_closed()
}

impl CatalogsOwner {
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
        let changed = reported.probed(catalog, revision);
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
            let reported = self.catalog.reported(id);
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

    /// Owns the catalog reports for the workspace's lifetime.
    pub(super) async fn catalog(
        self: Arc<Self>,
        mut owner: CatalogsOwner,
        mut checks: mpsc::UnboundedReceiver<String>,
    ) {
        let mut active = HashSet::new();
        let mut running = FuturesUnordered::new();
        loop {
            tokio::select! {
                () = self.closing.cancelled() => return,
                Some(update) = owner.inbox.recv() => {
                    self.apply_catalog_update(&mut owner, update);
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
                            tracing::warn!(harness = %name, error = %viz_rpc::Report(&error), "refreshing an ACP harness catalog");
                            owner.failed(&name, now);
                        }
                    }
                }
            }
        }
    }

    fn apply_catalog_update(&self, owner: &mut CatalogsOwner, update: Update) {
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
                    tracing::debug!("the catalog learner stopped waiting");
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
                    tracing::debug!("the catalog probe stopped waiting");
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

    /// The harness as listed once its catalog knows `model`'s options,
    /// learning them from the harness when the catalog lacks them.
    ///
    /// The entry is read after the catalog update, so it is the same
    /// snapshot a client receives; a learned profile is also announced with
    /// the updated catalog.
    pub(crate) async fn probe_model(&self, name: &str, model: &str) -> Result<Harness, Error> {
        let (_, config) = self.harness(Some(name))?;
        let (revision, stored) = self.catalog.snapshot(name);
        let (_, updated) = acp::catalog(
            &self.harness_processes,
            config,
            self.default_cwd(),
            stored.as_ref(),
            Some(model),
        )
        .await?;
        let reported = self.catalog.probe(name, updated, revision).await?;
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
