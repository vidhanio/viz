//! Startup, refresh, and targeted probing for the harness catalog.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use futures_util::{StreamExt as _, stream};
use tokio::{sync::watch, time::Instant};
use viz_acp::{ProbeError, ThinkingProbe};
use viz_protocol::{
    HarnessCapabilities, HarnessInfo, HarnessProbeState, Knowledge, OptionChoice, ThreadSettings,
};

use super::{
    HarnessCatalog, HarnessEntry, RefreshDone, RefreshResult, ResolvedSettings, SettingsError,
    Slot, ThinkingReceiver, ThinkingSender, merge_model_defaults, merge_model_thinking,
    offered_models,
    resolve::{DiscoveryKind, Resolution, invalid, resolve_entry},
};

const PROBE_CONCURRENCY: usize = 2;

fn probe_error_state(error: ProbeError, has_ready: bool) -> (HarnessProbeState, bool) {
    match error {
        ProbeError::NeedsAuth(message) => (HarnessProbeState::NeedsAuth { message }, has_ready),
        ProbeError::Retryable(message) | ProbeError::Unavailable(message) => {
            if has_ready {
                (HarnessProbeState::Stale { message }, true)
            } else {
                (HarnessProbeState::Unavailable { message }, false)
            }
        }
    }
}

impl HarnessCatalog {
    /// Starts concurrent initial probes for every configured harness and
    /// records the completion signal observed by [`Self::wait_for_startup`].
    pub fn start_startup(&self) {
        let (done_tx, done_rx) = watch::channel(false);
        {
            let mut startup = self
                .inner
                .startup
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *startup = Some(done_rx);
        }
        let catalog = self.clone();
        self.inner.tasks.spawn(async move {
            catalog.probe_all().await;
            let _sent = done_tx.send(true);
        });
    }

    /// Waits up to `grace` for all initial probes to complete. Slow probes
    /// keep running in the background when the grace window elapses.
    pub async fn wait_for_startup(&self, grace: Duration) {
        let Some(mut done) = self
            .inner
            .startup
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        else {
            return;
        };
        let wait = async move {
            loop {
                if *done.borrow_and_update() {
                    break;
                }
                if done.changed().await.is_err() {
                    break;
                }
            }
        };
        let _timeout = tokio::time::timeout(grace, wait).await;
    }

    async fn probe_all(&self) {
        let ids: Vec<String> = self.inner.harnesses.keys().cloned().collect();
        let probes = stream::iter(ids).for_each_concurrent(PROBE_CONCURRENCY, |id| {
            let catalog = self.clone();
            async move {
                let _probed = catalog.ensure_probe(&id).await;
            }
        });
        tokio::select! {
            () = self.inner.cancel.cancelled() => {}
            () = probes => {}
        }
    }

    /// Re-probes every configured harness single-flight and returns the
    /// updated catalog snapshot.
    pub async fn refresh(&self) -> Vec<HarnessInfo> {
        let rx: RefreshDone = {
            let mut refresh = self
                .inner
                .refresh
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let existing = refresh.as_ref().cloned();
            let rx = existing.unwrap_or_else(|| {
                let (tx, rx) = watch::channel(None);
                *refresh = Some(rx.clone());
                let catalog = self.clone();
                self.inner.tasks.spawn(async move {
                    catalog.run_refresh(tx).await;
                });
                rx
            });
            drop(refresh);
            rx
        };
        let mut rx = rx;
        loop {
            let value = rx.borrow_and_update().clone();
            if let Some(infos) = value {
                return infos;
            }
            tokio::select! {
                biased;
                () = self.inner.cancel.cancelled() => return self.infos(),
                changed = rx.changed() => if changed.is_err() {
                    return self.infos();
                },
            }
        }
    }

    async fn run_refresh(&self, tx: watch::Sender<RefreshResult>) {
        self.probe_all().await;
        let infos = self.infos();
        {
            let mut refresh = self
                .inner
                .refresh
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *refresh = None;
        }
        let _sent = tx.send(Some(infos));
    }

    /// Joins an in-flight probe for `id` or starts a new one.
    pub(super) async fn ensure_probe(&self, id: &str) -> bool {
        let Some(slot) = self.inner.harnesses.get(id).cloned() else {
            return false;
        };
        let (mut rx, spawn) = {
            let mut probe = slot
                .probe
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let existing = probe.as_ref().cloned();
            let result = existing.map_or_else(
                || {
                    let (tx, rx) = watch::channel(false);
                    *probe = Some(rx.clone());
                    (rx, Some(tx))
                },
                |rx| (rx, None),
            );
            drop(probe);
            result
        };
        if let Some(tx) = spawn {
            let epoch = Self::mark_probing(&slot);
            let catalog = self.clone();
            let id = id.to_owned();
            let slot = Arc::clone(&slot);
            self.inner.tasks.spawn(async move {
                catalog.run_probe_task(id, slot, tx, epoch).await;
            });
        }
        loop {
            if *rx.borrow_and_update() {
                return true;
            }
            if rx.changed().await.is_err() {
                return true;
            }
        }
    }

    fn mark_probing(slot: &Arc<Slot>) -> u64 {
        let mut epoch = 0;
        slot.state.send_modify(|entry| {
            if !entry.has_ready && !matches!(entry.info.probe_state, HarnessProbeState::Probing) {
                entry.info.probe_state = HarnessProbeState::Probing;
            }
            epoch = entry.epoch;
        });
        epoch
    }

    async fn run_probe_task(
        &self,
        id: String,
        slot: Arc<Slot>,
        done: watch::Sender<bool>,
        epoch: u64,
    ) {
        let config = slot.config.clone();
        let cwd = self.inner.probe_root.join(&id);
        let settle = self.inner.timing.probe_settle;
        let processes = self.inner.processes.clone();
        let cancel = self.inner.cancel.clone();
        let result = viz_acp::probe_harness(&config, &cwd, &processes, settle, &cancel).await;
        if !cancel.is_cancelled() {
            self.apply_probe_result(&slot, result, epoch);
        }
        {
            let mut probe = slot
                .probe
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *probe = None;
        }
        let _sent = done.send(true);
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one probe result update atomically refreshes fresh facts and purges stale ones"
    )]
    fn apply_probe_result(
        &self,
        slot: &Arc<Slot>,
        result: Result<viz_acp::ProbeSnapshot, ProbeError>,
        epoch: u64,
    ) {
        let mut changed = false;
        slot.state.send_modify(|entry| {
            if entry.epoch != epoch {
                return;
            }
            let before = entry.clone();
            match result {
                Ok(snapshot) => {
                    let offered = offered_models(&snapshot.options);
                    let default_model = snapshot.default_model.clone();
                    let previous = std::mem::take(&mut entry.info.model_thinking);
                    let previous: BTreeMap<_, _> = previous
                        .into_iter()
                        .filter(|(model, _)| default_model.as_deref() == Some(model.as_str()))
                        .collect();
                    entry.info.model_thinking =
                        merge_model_thinking(&previous, snapshot.model_thinking, &offered);
                    let mut fresh_defaults = BTreeMap::new();
                    if let (Some(model), Some(thinking)) =
                        (&snapshot.default_model, &snapshot.default_thinking)
                    {
                        let _previous = fresh_defaults.insert(model.clone(), thinking.clone());
                    }
                    let previous_defaults = std::mem::take(&mut entry.model_default_thinking);
                    let previous_defaults: BTreeMap<_, _> = previous_defaults
                        .into_iter()
                        .filter(|(model, _)| default_model.as_deref() == Some(model.as_str()))
                        .collect();
                    entry.model_default_thinking =
                        merge_model_defaults(&previous_defaults, fresh_defaults, &offered);
                    entry.model_default_probed.clear();
                    super::prune_model_default_thinking(entry);
                    entry.info.capabilities = snapshot.capabilities;
                    entry.info.options = snapshot.options;
                    entry.info.commands = snapshot.commands;
                    entry.info.probe_state = HarnessProbeState::Ready;
                    entry.default_model = snapshot.default_model;
                    entry.has_ready = true;
                }
                Err(error) => {
                    let (state, retain) = probe_error_state(error, entry.has_ready);
                    entry.info.probe_state = state;
                    if retain {
                        super::prune_model_default_thinking(entry);
                        super::purge_non_default_model_thinking(entry);
                    } else {
                        entry.info.options.clear();
                        entry.info.commands.clear();
                        entry.info.capabilities = HarnessCapabilities::default();
                        entry.info.model_thinking.clear();
                        entry.model_default_thinking.clear();
                        entry.model_default_probed.clear();
                        entry.default_model = None;
                    }
                }
            }
            entry.epoch = entry.epoch.saturating_add(1);
            changed = *entry != before;
        });
        if changed {
            self.emit_changed();
        }
    }

    async fn probe_model_thinking(
        &self,
        harness_id: &str,
        model: &str,
    ) -> Result<ThinkingProbe, ProbeError> {
        let Some(slot) = self.inner.harnesses.get(harness_id) else {
            return Err(ProbeError::Unavailable(format!(
                "unknown harness {harness_id:?}"
            )));
        };
        let config = slot.config.clone();
        let cwd = self.inner.probe_root.join(harness_id);
        let processes = self.inner.processes.clone();
        let cancel = self.inner.cancel.clone();
        let settle = self.inner.timing.probe_settle;
        viz_acp::probe_model_thinking(&config, &cwd, &processes, model, settle, &cancel).await
    }
}

impl HarnessCatalog {
    /// Resolves and validates `desired` settings for `harness` (or the
    /// configured default), returning a token for the effective settings.
    ///
    /// # Errors
    ///
    /// Returns [`SettingsError::Invalid`] for values the harness does not
    /// offer, [`SettingsError::Discovering`] when a probing harness did not
    /// settle within the bounded admission wait, or `Unavailable` /
    /// `NeedsAuth` when the harness cannot run.
    pub async fn resolve(
        &self,
        harness: Option<&str>,
        desired: &ThreadSettings,
    ) -> Result<ResolvedSettings, SettingsError> {
        let harness_id = self.select_harness(harness)?;
        let deadline = Instant::now() + self.inner.timing.admission_wait;
        self.resolve_selected(harness_id, desired, deadline).await
    }

    /// Resolves and validates `desired` settings within an absolute
    /// `deadline`, used by startup paths such as bot home admission.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::resolve`], plus
    /// [`SettingsError::Discovering`] when the deadline expires.
    pub async fn resolve_before(
        &self,
        harness: Option<&str>,
        desired: &ThreadSettings,
        deadline: Instant,
    ) -> Result<ResolvedSettings, SettingsError> {
        let harness_id = self.select_harness(harness)?;
        self.resolve_selected(harness_id, desired, deadline).await
    }

    async fn resolve_selected(
        &self,
        harness_id: String,
        desired: &ThreadSettings,
        deadline: Instant,
    ) -> Result<ResolvedSettings, SettingsError> {
        let slot = self.inner.harnesses.get(&harness_id).ok_or_else(|| {
            invalid(
                "harness",
                format!("unknown harness {harness_id:?}"),
                Vec::new(),
            )
        })?;
        let defaults = self
            .inner
            .configs
            .get(&harness_id)
            .map(|config| config.settings.clone())
            .unwrap_or_default();
        let entry = self.wait_ready(&harness_id, slot, deadline).await?;
        match resolve_entry(&harness_id, &defaults, &entry, desired)? {
            Resolution::Admitted(resolved) => Ok(resolved),
            Resolution::NeedsDiscovery {
                harness_id,
                model,
                discovery,
            } => {
                let _knowledge = self
                    .discover_thinking(&harness_id, &model, deadline, discovery)
                    .await?;
                let current = self.wait_ready(&harness_id, slot, deadline).await?;
                match resolve_entry(&harness_id, &defaults, &current, desired)? {
                    Resolution::Admitted(resolved) => Ok(resolved),
                    Resolution::NeedsDiscovery { harness_id, .. } => {
                        Err(SettingsError::Retryable {
                            harness: harness_id,
                            message: "harness catalog changed during thinking discovery; retry"
                                .to_owned(),
                        })
                    }
                }
            }
        }
    }

    pub fn select_harness(&self, harness: Option<&str>) -> Result<String, SettingsError> {
        let offered = self.inner.harnesses.keys().cloned().collect::<Vec<_>>();
        let selected = harness
            .map(str::to_owned)
            .or_else(|| self.inner.default_harness.clone());
        let Some(id) = selected else {
            return Err(invalid(
                "harness",
                "no harness selected and no default harness is configured",
                offered,
            ));
        };
        if !self.inner.harnesses.contains_key(&id) {
            return Err(invalid(
                "harness",
                format!("unknown harness {id:?}"),
                offered,
            ));
        }
        Ok(id)
    }

    async fn wait_ready(
        &self,
        harness_id: &str,
        slot: &Arc<Slot>,
        deadline: Instant,
    ) -> Result<HarnessEntry, SettingsError> {
        let mut rx = slot.state.subscribe();
        loop {
            let entry = rx.borrow_and_update().clone();
            match &entry.info.probe_state {
                HarnessProbeState::Ready | HarnessProbeState::Stale { .. } => return Ok(entry),
                HarnessProbeState::NeedsAuth { message } => {
                    return Err(SettingsError::NeedsAuth {
                        harness: harness_id.to_owned(),
                        message: message.clone(),
                    });
                }
                HarnessProbeState::Unavailable { message } => {
                    return Err(SettingsError::Unavailable {
                        harness: harness_id.to_owned(),
                        message: message.clone(),
                    });
                }
                HarnessProbeState::Probing | HarnessProbeState::Unprobed => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(SettingsError::Discovering {
                            harness: harness_id.to_owned(),
                        });
                    }
                    match tokio::select! {
                        biased;
                        () = self.inner.cancel.cancelled() => return Err(shutting_down(harness_id)),
                        result = tokio::time::timeout(remaining, rx.changed()) => result,
                    } {
                        Ok(Ok(())) => {}
                        Ok(Err(_)) => {
                            return Err(SettingsError::Unavailable {
                                harness: harness_id.to_owned(),
                                message: "catalog state closed".to_owned(),
                            });
                        }
                        Err(_) => {
                            return Err(SettingsError::Discovering {
                                harness: harness_id.to_owned(),
                            });
                        }
                    }
                }
            }
        }
    }

    async fn discover_thinking(
        &self,
        harness_id: &str,
        model: &str,
        deadline: Instant,
        discovery: DiscoveryKind,
    ) -> Result<Knowledge<Vec<OptionChoice>>, SettingsError> {
        let key = (harness_id.to_owned(), model.to_owned());
        let rx = {
            let mut thinking = self
                .inner
                .thinking
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(slot) = self.inner.harnesses.get(harness_id) {
                let entry = slot.state.borrow();
                let has_default = entry.valid_default_thinking(model).is_some();
                if let Some(knowledge) = entry.info.model_thinking.get(model)
                    && !matches!(knowledge, Knowledge::Unknown)
                    && (discovery == DiscoveryKind::ThinkingChoices || has_default)
                {
                    return Ok(knowledge.clone());
                }
            }
            if deadline <= Instant::now() {
                return Err(SettingsError::Discovering {
                    harness: harness_id.to_owned(),
                });
            }
            let existing = thinking.get(&key).cloned();
            let rx = existing.unwrap_or_else(|| {
                let (tx, rx) = watch::channel(None);
                thinking.insert(key.clone(), rx.clone());
                let catalog = self.clone();
                let harness_id = harness_id.to_owned();
                let model = model.to_owned();
                self.inner.tasks.spawn(async move {
                    catalog.run_thinking_probe(tx, harness_id, model, key).await;
                });
                rx
            });
            drop(thinking);
            rx
        };
        self.wait_thinking_flight(harness_id, rx, deadline).await
    }

    async fn wait_thinking_flight(
        &self,
        harness_id: &str,
        mut rx: ThinkingReceiver,
        deadline: Instant,
    ) -> Result<Knowledge<Vec<OptionChoice>>, SettingsError> {
        loop {
            let value = rx.borrow_and_update().clone();
            if let Some(result) = value {
                return match result {
                    Ok(probe) => Ok(probe.knowledge),
                    Err(ProbeError::NeedsAuth(message)) => Err(SettingsError::NeedsAuth {
                        harness: harness_id.to_owned(),
                        message,
                    }),
                    Err(ProbeError::Retryable(message)) => Err(SettingsError::Retryable {
                        harness: harness_id.to_owned(),
                        message,
                    }),
                    Err(ProbeError::Unavailable(message)) => Err(SettingsError::Unavailable {
                        harness: harness_id.to_owned(),
                        message,
                    }),
                };
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(SettingsError::Discovering {
                    harness: harness_id.to_owned(),
                });
            }
            match tokio::select! {
                biased;
                () = self.inner.cancel.cancelled() => return Err(shutting_down(harness_id)),
                result = tokio::time::timeout(remaining, rx.changed()) => result,
            } {
                Ok(Ok(())) => {}
                Ok(Err(_)) => {
                    return Err(SettingsError::Unavailable {
                        harness: harness_id.to_owned(),
                        message: "targeted thinking probe ended unexpectedly".to_owned(),
                    });
                }
                Err(_) => {
                    return Err(SettingsError::Discovering {
                        harness: harness_id.to_owned(),
                    });
                }
            }
        }
    }

    async fn run_thinking_probe(
        &self,
        tx: ThinkingSender,
        harness_id: String,
        model: String,
        key: (String, String),
    ) {
        let epoch = self
            .inner
            .harnesses
            .get(&harness_id)
            .map_or(0, |slot| slot.state.borrow().epoch);
        let result = self.probe_model_thinking(&harness_id, &model).await;
        if let Ok(probe) = &result {
            self.apply_model_thinking(&harness_id, &model, probe, epoch);
        }
        {
            let mut thinking = self
                .inner
                .thinking
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let _removed = thinking.remove(&key);
        }
        let _sent = tx.send(Some(result));
    }
}

fn shutting_down(harness_id: &str) -> SettingsError {
    SettingsError::Unavailable {
        harness: harness_id.to_owned(),
        message: "harness catalog is shutting down".to_owned(),
    }
}
