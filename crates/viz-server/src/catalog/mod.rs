//! In-memory harness catalog: startup/lazy probing, live observations, and
//! the single validated settings admission gate.

use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use tokio::sync::{broadcast, watch};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use viz_acp::{HarnessConfig, ProcessTracker};
use viz_protocol::{
    Event, HarnessCapabilities, HarnessInfo, HarnessOption, HarnessProbeState, Knowledge,
    OptionCategory, OptionChoice, OptionKind, RpcError, SlashCommand, ThreadSettings,
};

mod probe;
mod resolve;

#[expect(
    clippy::disallowed_types,
    reason = "brief synchronous catalog state locks; never held across await"
)]
type SyncMutex<T> = std::sync::Mutex<T>;

const MODEL_IDS: &[&str] = &["model"];
const MODE_IDS: &[&str] = &["mode"];
const THINKING_IDS: &[&str] = &["thought_level", "reasoning_effort", "effort", "thinking"];

/// Timings that bound startup probing, admission waits, and late-update
/// collection.
#[derive(Debug, Clone, Copy)]
pub struct CatalogTiming {
    /// How long `Server::start` waits for initial probes before signaling
    /// readiness.
    pub boot_grace: Duration,
    /// How long an admission request waits for a probing harness.
    pub admission_wait: Duration,
    /// Maximum late-update settle window after `session/new`.
    pub probe_settle: Duration,
}

impl Default for CatalogTiming {
    fn default() -> Self {
        Self {
            boot_grace: Duration::from_secs(3),
            admission_wait: Duration::from_secs(10),
            probe_settle: Duration::from_secs(2),
        }
    }
}

/// Shared admission token carrying validated harness settings.
///
/// Fields are private and constructible only through
/// [`HarnessCatalog::resolve`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSettings {
    harness_id: String,
    settings: ThreadSettings,
}

impl ResolvedSettings {
    const fn new(harness_id: String, settings: ThreadSettings) -> Self {
        Self {
            harness_id,
            settings,
        }
    }

    /// The harness identifier these settings were validated against.
    #[must_use]
    pub fn harness_id(&self) -> &str {
        &self.harness_id
    }

    /// The effective settings (desired values merged over harness defaults).
    #[must_use]
    pub const fn settings(&self) -> &ThreadSettings {
        &self.settings
    }

    /// Consumes the token into its harness identifier and settings.
    #[must_use]
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "public token accessor kept alongside harness_id and settings"
        )
    )]
    pub fn into_parts(self) -> (String, ThreadSettings) {
        (self.harness_id, self.settings)
    }
}

/// Structured admission validation failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingsError {
    /// A field named a value the catalog does not accept.
    Invalid {
        /// Invalid setting field (for example `harness`, `model`, `thinking`,
        /// or `options.<id>`).
        field: String,
        /// Why the value was rejected.
        reason: String,
        /// Valid choices for the field, where applicable.
        offered: Vec<String>,
    },
    /// The harness is still being probed; retry shortly.
    Discovering {
        /// Harness that is still being discovered.
        harness: String,
    },
    /// A targeted capability probe did not confirm what it was asked to
    /// discover; retrying may succeed.
    Retryable {
        /// Harness whose capability probe could not confirm its result.
        harness: String,
        /// Why the probe result cannot be used.
        message: String,
    },
    /// The harness could not be started or probed.
    Unavailable {
        /// Unavailable harness identifier.
        harness: String,
        /// Why the harness is unavailable.
        message: String,
    },
    /// The harness requires the user to sign in.
    NeedsAuth {
        /// Harness requiring authentication.
        harness: String,
        /// Sign-in guidance reported by the harness.
        message: String,
    },
}

impl SettingsError {
    /// The invalid field name, when this is a validation failure.
    #[must_use]
    pub fn field(&self) -> Option<&str> {
        match self {
            Self::Invalid { field, .. } => Some(field),
            Self::Discovering { .. }
            | Self::Retryable { .. }
            | Self::Unavailable { .. }
            | Self::NeedsAuth { .. } => None,
        }
    }

    /// The rejection reason or unavailability message.
    #[must_use]
    pub fn reason(&self) -> &str {
        match self {
            Self::Invalid { reason, .. } => reason,
            Self::Discovering { .. } => "",
            Self::Retryable { message, .. }
            | Self::Unavailable { message, .. }
            | Self::NeedsAuth { message, .. } => message,
        }
    }

    /// Valid choices for the invalid field, when applicable.
    #[must_use]
    pub fn offered(&self) -> &[String] {
        match self {
            Self::Invalid { offered, .. } => offered,
            Self::Discovering { .. }
            | Self::Retryable { .. }
            | Self::Unavailable { .. }
            | Self::NeedsAuth { .. } => &[],
        }
    }

    /// Whether a caller can retry this failure once the catalog changes.
    #[must_use]
    pub const fn retryable(&self) -> bool {
        matches!(self, Self::Discovering { .. } | Self::Retryable { .. })
    }
}

impl std::fmt::Display for SettingsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid {
                field,
                reason,
                offered,
            } => {
                write!(f, "invalid {field}: {reason}")?;
                if !offered.is_empty() {
                    write!(f, " (offered: {})", offered.join(", "))?;
                }
                Ok(())
            }
            Self::Discovering { harness } => write!(
                f,
                "harness {harness} is still discovering capabilities; retry shortly"
            ),
            Self::Retryable { harness, message } => {
                write!(f, "harness {harness}: {message}; retry shortly")
            }
            Self::Unavailable { harness, message } => {
                write!(f, "harness {harness} is unavailable: {message}")
            }
            Self::NeedsAuth { harness, message } => {
                write!(f, "harness {harness} needs authentication: {message}")
            }
        }
    }
}

impl From<SettingsError> for RpcError {
    fn from(error: SettingsError) -> Self {
        let message = error.to_string();
        match error {
            SettingsError::Invalid { .. } => Self::invalid_input(message),
            SettingsError::Discovering { .. }
            | SettingsError::Retryable { .. }
            | SettingsError::Unavailable { .. }
            | SettingsError::NeedsAuth { .. } => Self::unavailable(message),
        }
    }
}

impl std::error::Error for SettingsError {}

/// One harness's current catalog facts plus internal tracking.
#[derive(Debug, Clone, PartialEq, Eq)]
struct HarnessEntry {
    info: HarnessInfo,
    default_model: Option<String>,
    has_ready: bool,
    /// Monotonic version bumped by refresh results and invalidations so stale
    /// async observations cannot overwrite newer catalog state.
    epoch: u64,
}

type ProbeDone = watch::Receiver<bool>;
type RefreshResult = Option<Vec<HarnessInfo>>;
type RefreshDone = watch::Receiver<RefreshResult>;
type ThinkingFlight = Result<Knowledge<Vec<OptionChoice>>, viz_acp::ProbeError>;
type ThinkingSender = watch::Sender<Option<ThinkingFlight>>;
type ThinkingReceiver = watch::Receiver<Option<ThinkingFlight>>;
type ThinkingFlights = HashMap<(String, String), ThinkingReceiver>;

struct Slot {
    config: HarnessConfig,
    state: watch::Sender<HarnessEntry>,
    probe: SyncMutex<Option<watch::Receiver<bool>>>,
}

impl std::fmt::Debug for Slot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Slot")
            .field("state", &&*self.state.borrow())
            .field(
                "probing",
                &self.probe.lock().is_ok_and(|guard| guard.is_some()),
            )
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
struct CatalogInner {
    harnesses: BTreeMap<String, Arc<Slot>>,
    default_harness: Option<String>,
    configs: BTreeMap<String, HarnessConfig>,
    probe_root: PathBuf,
    workspace: broadcast::Sender<Event>,
    processes: ProcessTracker,
    timing: CatalogTiming,
    cancel: CancellationToken,
    tasks: TaskTracker,
    startup: SyncMutex<Option<ProbeDone>>,
    refresh: SyncMutex<Option<RefreshDone>>,
    thinking: SyncMutex<ThinkingFlights>,
}

/// In-memory harness catalog shared across RPC handlers, thread actors, and
/// startup probing.
#[derive(Debug, Clone)]
pub struct HarnessCatalog {
    inner: Arc<CatalogInner>,
}

impl HarnessCatalog {
    /// Creates a catalog for `configs` with initial `Unprobed` entries.
    #[must_use]
    #[expect(
        clippy::too_many_arguments,
        reason = "the catalog wires configuration, state paths, events, processes, tasks, and timings"
    )]
    pub fn new(
        configs: BTreeMap<String, HarnessConfig>,
        default_harness: Option<String>,
        probe_root: PathBuf,
        workspace: broadcast::Sender<Event>,
        processes: ProcessTracker,
        cancel: CancellationToken,
        tasks: TaskTracker,
        timing: CatalogTiming,
    ) -> Self {
        let mut harnesses = BTreeMap::new();
        for (id, config) in &configs {
            let name = config.name.clone().unwrap_or_else(|| id.clone());
            let info = HarnessInfo {
                id: id.clone(),
                name,
                default: default_harness.as_deref() == Some(id.as_str()),
                options: Vec::new(),
                commands: Vec::new(),
                probe_state: HarnessProbeState::Unprobed,
                capabilities: HarnessCapabilities::default(),
                model_thinking: BTreeMap::new(),
            };
            let entry = HarnessEntry {
                info,
                default_model: None,
                has_ready: false,
                epoch: 0,
            };
            let (state, _) = watch::channel(entry);
            harnesses.insert(
                id.clone(),
                Arc::new(Slot {
                    config: config.clone(),
                    state,
                    probe: SyncMutex::new(None),
                }),
            );
        }
        Self {
            inner: Arc::new(CatalogInner {
                harnesses,
                default_harness,
                configs,
                probe_root,
                workspace,
                processes,
                timing,
                cancel,
                tasks,
                startup: SyncMutex::new(None),
                refresh: SyncMutex::new(None),
                thinking: SyncMutex::new(HashMap::new()),
            }),
        }
    }

    /// Current catalog snapshot in configuration order.
    #[must_use]
    pub fn infos(&self) -> Vec<HarnessInfo> {
        self.inner
            .harnesses
            .values()
            .map(|slot| slot.state.borrow().info.clone())
            .collect()
    }

    /// Caches settings observed from a live session. Options observed from a
    /// single warm session never replace the global catalog options wholesale;
    /// they only merge that model's thinking knowledge and commands, and seed
    /// options when the catalog has none yet. Only an observed options update
    /// may promote a probing harness to `Ready`.
    pub fn observe_live(
        &self,
        harness_id: &str,
        options: Option<&[HarnessOption]>,
        commands: Option<&[SlashCommand]>,
    ) {
        let Some(slot) = self.inner.harnesses.get(harness_id) else {
            return;
        };
        let mut changed = false;
        slot.state.send_modify(|entry| {
            changed = observe_live_entry(entry, options, commands);
        });
        if changed {
            self.emit_changed();
        }
    }

    /// Marks a harness entry stale after a loud live reconciliation failure.
    pub fn invalidate_live(&self, harness_id: &str, message: String) {
        let Some(slot) = self.inner.harnesses.get(harness_id) else {
            return;
        };
        let mut changed = false;
        slot.state.send_modify(|entry| {
            entry.epoch = entry.epoch.saturating_add(1);
            let next = HarnessProbeState::Stale { message };
            changed = entry.info.probe_state != next;
            entry.info.probe_state = next;
        });
        if changed {
            self.emit_changed();
        }
    }

    fn apply_model_thinking(
        &self,
        harness_id: &str,
        model: &str,
        knowledge: Knowledge<Vec<OptionChoice>>,
        epoch: u64,
    ) {
        let Some(slot) = self.inner.harnesses.get(harness_id) else {
            return;
        };
        let mut changed = false;
        slot.state.send_modify(|entry| {
            if entry.epoch != epoch {
                return;
            }
            if entry.info.model_thinking.get(model) != Some(&knowledge) {
                let _previous = entry
                    .info
                    .model_thinking
                    .insert(model.to_owned(), knowledge);
                changed = true;
            }
        });
        if changed {
            self.emit_changed();
        }
    }

    fn emit_changed(&self) {
        let harnesses = self.infos();
        if self
            .inner
            .workspace
            .send(Event::HarnessesChanged { harnesses })
            .is_err()
        {
            tracing::trace!("harness catalog event dropped: no subscribers");
        }
    }
}

fn model_option(options: &[HarnessOption]) -> Option<&HarnessOption> {
    category_or_id(options, &OptionCategory::Model, MODEL_IDS)
}

fn thinking_option(options: &[HarnessOption]) -> Option<&HarnessOption> {
    category_or_id(options, &OptionCategory::ThoughtLevel, THINKING_IDS)
}

fn category_or_id<'a>(
    options: &'a [HarnessOption],
    category: &OptionCategory,
    ids: &[&str],
) -> Option<&'a HarnessOption> {
    options
        .iter()
        .find(|option| option.category.as_ref() == Some(category))
        .or_else(|| {
            options
                .iter()
                .find(|option| option.category.is_none() && ids.contains(&option.id.as_str()))
        })
}

fn is_reserved_option_id(id: &str) -> bool {
    MODEL_IDS.contains(&id) || THINKING_IDS.contains(&id) || MODE_IDS.contains(&id)
}

fn is_reserved_option(option: &HarnessOption) -> bool {
    matches!(
        option.category,
        Some(OptionCategory::Model | OptionCategory::ThoughtLevel | OptionCategory::Mode)
    ) || is_reserved_option_id(&option.id)
}

fn offered_models(options: &[HarnessOption]) -> Vec<String> {
    model_option(options).map_or_else(Vec::new, |option| match &option.kind {
        OptionKind::Select { choices, .. } => {
            choices.iter().map(|choice| choice.value.clone()).collect()
        }
        OptionKind::Boolean { .. } => Vec::new(),
    })
}

fn merge_model_thinking(
    previous: &BTreeMap<String, Knowledge<Vec<OptionChoice>>>,
    fresh: BTreeMap<String, Knowledge<Vec<OptionChoice>>>,
    offered: &[String],
) -> BTreeMap<String, Knowledge<Vec<OptionChoice>>> {
    let mut merged = BTreeMap::new();
    for (model, knowledge) in previous {
        if offered.iter().any(|value| value == model) {
            let _previous = merged.insert(model.clone(), knowledge.clone());
        }
    }
    merged.extend(fresh);
    merged
}

fn observe_live_entry(
    entry: &mut HarnessEntry,
    options: Option<&[HarnessOption]>,
    commands: Option<&[SlashCommand]>,
) -> bool {
    let before = entry.clone();
    if let Some(options) = options {
        if let Some(model) = default_model_from_options(options) {
            if entry.default_model.is_none() {
                entry.default_model = Some(model.clone());
            }
            let knowledge = thinking_from_options(options);
            let _previous = entry.info.model_thinking.insert(model, knowledge);
        }
        if entry.info.options.is_empty()
            || matches!(entry.info.probe_state, HarnessProbeState::Unprobed)
        {
            entry.info.options = options.to_vec();
        }
        if matches!(
            entry.info.probe_state,
            HarnessProbeState::Probing | HarnessProbeState::Unprobed
        ) {
            entry.info.probe_state = HarnessProbeState::Ready;
            entry.has_ready = true;
        }
    }
    if let Some(commands) = commands {
        entry.info.commands = commands.to_vec();
    }
    *entry != before
}

fn default_model_from_options(options: &[HarnessOption]) -> Option<String> {
    let option = model_option(options)?;
    match &option.kind {
        OptionKind::Select { value, .. } => Some(value.clone()),
        OptionKind::Boolean { .. } => None,
    }
}

fn thinking_from_options(options: &[HarnessOption]) -> Knowledge<Vec<OptionChoice>> {
    match thinking_option(options).map(|option| &option.kind) {
        Some(OptionKind::Select { choices, .. }) => Knowledge::Known(choices.clone()),
        Some(OptionKind::Boolean { .. }) | None => Knowledge::Unsupported,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options() -> Vec<HarnessOption> {
        vec![
            HarnessOption {
                id: "model".into(),
                name: "Model".into(),
                description: None,
                category: Some(OptionCategory::Model),
                kind: OptionKind::Select {
                    value: "echo".into(),
                    choices: vec![OptionChoice {
                        value: "deep".into(),
                        name: "Deep".into(),
                        description: None,
                        group: None,
                    }],
                },
            },
            HarnessOption {
                id: "effort".into(),
                name: "Effort".into(),
                description: None,
                category: Some(OptionCategory::ThoughtLevel),
                kind: OptionKind::Select {
                    value: "high".into(),
                    choices: vec![OptionChoice {
                        value: "low".into(),
                        name: "Low".into(),
                        description: None,
                        group: None,
                    }],
                },
            },
        ]
    }

    #[test]
    fn model_and_thinking_options_prefer_categories_and_fall_back_to_ids() {
        let options = options();
        assert_eq!(
            model_option(&options).map(|option| option.id.as_str()),
            Some("model")
        );
        assert_eq!(
            thinking_option(&options).map(|option| option.id.as_str()),
            Some("effort")
        );
        let fallback = vec![
            HarnessOption {
                id: "model".into(),
                name: "Model".into(),
                description: None,
                category: None,
                kind: OptionKind::Select {
                    value: "echo".into(),
                    choices: Vec::new(),
                },
            },
            HarnessOption {
                id: "thought_level".into(),
                name: "Thinking".into(),
                description: None,
                category: None,
                kind: OptionKind::Select {
                    value: "low".into(),
                    choices: Vec::new(),
                },
            },
        ];
        assert_eq!(
            model_option(&fallback).map(|option| option.id.as_str()),
            Some("model")
        );
        assert_eq!(
            thinking_option(&fallback).map(|option| option.id.as_str()),
            Some("thought_level")
        );
        assert_eq!(
            default_model_from_options(&fallback).as_deref(),
            Some("echo")
        );
        assert_eq!(
            thinking_from_options(&fallback),
            Knowledge::Known(Vec::new())
        );
        assert_eq!(
            thinking_from_options(&[fallback[0].clone()]),
            Knowledge::Unsupported
        );
    }

    fn make_entry(state: HarnessProbeState) -> HarnessEntry {
        HarnessEntry {
            info: HarnessInfo {
                id: "echo".to_owned(),
                name: "Echo".to_owned(),
                default: true,
                options: Vec::new(),
                commands: Vec::new(),
                probe_state: state,
                capabilities: HarnessCapabilities::default(),
                model_thinking: BTreeMap::new(),
            },
            default_model: None,
            has_ready: false,
            epoch: 0,
        }
    }

    #[test]
    fn commands_only_live_observation_never_promotes_a_probing_harness() {
        let mut entry = make_entry(HarnessProbeState::Probing);
        let commands = vec![SlashCommand {
            name: "compact".to_owned(),
            description: None,
        }];
        assert!(observe_live_entry(&mut entry, None, Some(&commands)));
        assert_eq!(entry.info.probe_state, HarnessProbeState::Probing);
        assert_eq!(entry.info.options, Vec::new());
        assert_eq!(entry.info.commands, commands);
    }

    #[test]
    fn live_options_merge_model_thinking_without_replacing_global_options() {
        let mut entry = make_entry(HarnessProbeState::Probing);
        let global = options();
        entry.info.options = global.clone();
        entry.default_model = Some("echo".to_owned());
        let mut live = options();
        for option in &mut live {
            if option.id == "model" {
                option.kind = OptionKind::Select {
                    value: "deep".to_owned(),
                    choices: vec![OptionChoice {
                        value: "echo".to_owned(),
                        name: "Echo".to_owned(),
                        description: None,
                        group: None,
                    }],
                };
            }
        }
        assert!(observe_live_entry(&mut entry, Some(&live), None));
        assert_eq!(entry.info.probe_state, HarnessProbeState::Ready);
        assert_eq!(entry.info.options, global, "global options stay intact");
        assert_eq!(entry.default_model.as_deref(), Some("echo"));
        assert!(matches!(
            entry.info.model_thinking.get("deep"),
            Some(Knowledge::Known(_))
        ));

        let mut fresh = make_entry(HarnessProbeState::Unprobed);
        assert!(observe_live_entry(&mut fresh, Some(&live), None));
        assert_eq!(fresh.info.options, live, "empty options are seeded");
        assert_eq!(fresh.info.probe_state, HarnessProbeState::Ready);
    }

    #[test]
    fn refresh_merge_preserves_offered_models_and_drops_removed_ones() {
        let choice = |value: &str| OptionChoice {
            value: value.to_owned(),
            name: value.to_owned(),
            description: None,
            group: None,
        };
        let previous = BTreeMap::from([
            ("echo".to_owned(), Knowledge::Unsupported),
            (
                "deep".to_owned(),
                Knowledge::Known(vec![choice("low"), choice("high")]),
            ),
            ("gone".to_owned(), Knowledge::Unsupported),
        ]);
        let fresh = BTreeMap::from([("echo".to_owned(), Knowledge::Unsupported)]);
        let merged =
            merge_model_thinking(&previous, fresh, &["echo".to_owned(), "deep".to_owned()]);
        assert_eq!(merged.get("echo"), Some(&Knowledge::Unsupported));
        assert!(matches!(merged.get("deep"), Some(Knowledge::Known(_))));
        assert!(!merged.contains_key("gone"));
    }
}
