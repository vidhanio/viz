//! Startup, refresh, and targeted probing for the harness catalog.

use std::{sync::Arc, time::Duration};

use futures_util::{StreamExt as _, stream};
use tokio::{sync::watch, time::Instant};
use viz_acp::ProbeError;
use viz_protocol::{
    HarnessCapabilities, HarnessInfo, HarnessProbeState, Knowledge, OptionChoice, ThreadSettings,
};

use super::{
    HarnessCatalog, HarnessEntry, RefreshDone, RefreshResult, ResolvedSettings, SettingsError,
    Slot, ThinkingSender,
    resolve::{Resolution, invalid, resolve_entry, validate_thinking_knowledge},
};

const PROBE_CONCURRENCY: usize = 2;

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
            if rx.changed().await.is_err() {
                return self.infos();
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
    async fn ensure_probe(&self, id: &str) -> bool {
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
            Self::mark_probing(&slot);
            let catalog = self.clone();
            let id = id.to_owned();
            let slot = Arc::clone(&slot);
            self.inner.tasks.spawn(async move {
                catalog.run_probe_task(id, slot, tx).await;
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

    fn mark_probing(slot: &Arc<Slot>) {
        let current = slot.state.borrow().clone();
        if matches!(current.info.probe_state, HarnessProbeState::Probing) {
            return;
        }
        let mut next = current;
        next.info.probe_state = HarnessProbeState::Probing;
        let _sent = slot.state.send_replace(next);
    }

    async fn run_probe_task(&self, id: String, slot: Arc<Slot>, done: watch::Sender<bool>) {
        let config = slot.config.clone();
        let cwd = self.inner.probe_root.join(&id);
        let settle = self.inner.timing.probe_settle;
        let processes = self.inner.processes.clone();
        let cancel = self.inner.cancel.clone();
        let probe = viz_acp::probe_harness(&config, &cwd, &processes, settle);
        let result = tokio::select! {
            () = cancel.cancelled() => Err(ProbeError::Unavailable(
                "server is shutting down".to_owned(),
            )),
            result = probe => result,
        };
        if !cancel.is_cancelled() {
            self.apply_probe_result(&slot, result);
        }
        let _sent = done.send(true);
        {
            let mut probe = slot
                .probe
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *probe = None;
        }
    }

    fn apply_probe_result(
        &self,
        slot: &Arc<Slot>,
        result: Result<viz_acp::ProbeSnapshot, ProbeError>,
    ) {
        let current = slot.state.borrow().clone();
        let mut next = current.clone();
        match result {
            Ok(snapshot) => {
                next.info.capabilities = snapshot.capabilities;
                next.info.options = snapshot.options;
                next.info.commands = snapshot.commands;
                next.info.model_thinking = snapshot.model_thinking;
                next.info.probe_state = HarnessProbeState::Ready;
                next.default_model = snapshot.default_model;
                next.has_ready = true;
            }
            Err(error) => {
                let (state, retain) = match error {
                    ProbeError::NeedsAuth(message) => {
                        (HarnessProbeState::NeedsAuth { message }, current.has_ready)
                    }
                    ProbeError::Unavailable(message) => {
                        if current.has_ready {
                            (HarnessProbeState::Stale { message }, true)
                        } else {
                            (HarnessProbeState::Unavailable { message }, false)
                        }
                    }
                };
                next.info.probe_state = state;
                if !retain {
                    next.info.options.clear();
                    next.info.commands.clear();
                    next.info.capabilities = HarnessCapabilities::default();
                    next.info.model_thinking.clear();
                    next.default_model = None;
                }
            }
        }
        let changed = next != current;
        let _sent = slot.state.send_replace(next);
        if changed {
            self.emit_changed();
        }
    }

    async fn probe_model_thinking(
        &self,
        harness_id: &str,
        model: &str,
    ) -> Result<Knowledge<Vec<OptionChoice>>, ProbeError> {
        let Some(slot) = self.inner.harnesses.get(harness_id) else {
            return Err(ProbeError::Unavailable(format!(
                "unknown harness {harness_id:?}"
            )));
        };
        let config = slot.config.clone();
        let cwd = self.inner.probe_root.join(harness_id);
        let processes = self.inner.processes.clone();
        let cancel = self.inner.cancel.clone();
        let probe = viz_acp::probe_model_thinking(&config, &cwd, &processes, model);
        tokio::select! {
            () = cancel.cancelled() => Err(ProbeError::Unavailable(
                "server is shutting down".to_owned(),
            )),
            result = probe => result,
        }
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
        let entry = self.wait_ready(&harness_id, slot).await?;
        match resolve_entry(&harness_id, &defaults, &entry, desired)? {
            Resolution::Admitted(resolved) => Ok(resolved),
            Resolution::NeedsDiscovery {
                harness_id,
                model,
                effective,
            } => {
                let knowledge = self.discover_thinking(&harness_id, &model).await?;
                let thinking =
                    effective
                        .thinking
                        .as_deref()
                        .ok_or_else(|| SettingsError::Unavailable {
                            harness: harness_id.clone(),
                            message: "thinking discovery requested without a thinking level"
                                .to_owned(),
                        })?;
                validate_thinking_knowledge(&harness_id, &model, thinking, &knowledge)?;
                Ok(ResolvedSettings::new(harness_id, effective))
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
    ) -> Result<HarnessEntry, SettingsError> {
        let mut rx = slot.state.subscribe();
        let deadline = Instant::now() + self.inner.timing.admission_wait;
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
                    match tokio::time::timeout(remaining, rx.changed()).await {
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
                if let Some(knowledge) = entry.info.model_thinking.get(model)
                    && !matches!(knowledge, Knowledge::Unknown)
                {
                    return Ok(knowledge.clone());
                }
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
        let mut rx = rx;
        loop {
            let value = rx.borrow_and_update().clone();
            if let Some(result) = value {
                return match result {
                    Ok(knowledge) => Ok(knowledge),
                    Err(ProbeError::NeedsAuth(message)) => Err(SettingsError::NeedsAuth {
                        harness: harness_id.to_owned(),
                        message,
                    }),
                    Err(ProbeError::Unavailable(message)) => Err(SettingsError::Unavailable {
                        harness: harness_id.to_owned(),
                        message,
                    }),
                };
            }
            if rx.changed().await.is_err() {
                return Err(SettingsError::Unavailable {
                    harness: harness_id.to_owned(),
                    message: "targeted thinking probe ended unexpectedly".to_owned(),
                });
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
        let result = self.probe_model_thinking(&harness_id, &model).await;
        if let Ok(knowledge) = &result {
            self.apply_model_thinking(&harness_id, &model, knowledge.clone());
        }
        let _sent = tx.send(Some(result));
        let mut thinking = self
            .inner
            .thinking
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _removed = thinking.remove(&key);
    }
}
