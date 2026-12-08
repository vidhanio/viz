//! ACP session config options as viz shows them, and the per-harness catalog
//! new threads start from.

use std::{collections::BTreeMap, path::Path, time::Duration};

use agent_client_protocol::v1::schema::{
    InitializeResponse, SessionConfigKind, SessionConfigOption, SessionConfigSelectOption,
    SessionConfigSelectOptions, SessionModeState,
};
use serde::{Deserialize, Serialize};
use viz_config::Secret;
use viz_protocol::{
    AgentInfo, ConfigOption, DependentChoice, DependentOption, OptionChoice, OptionKind,
    OptionRole, OptionValue,
};

use crate::{
    Client, Error, Harnesses, SessionSetup, UpdateSink, client::Disposable, error::Result,
};

/// Harness launch configuration.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HarnessConfig {
    pub name: Option<String>,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, Secret>,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// Static admission group for this harness's runs. The server validates
    /// that the group exists.
    pub quota_group: Option<String>,
    /// Per-model admission groups, overriding [`Self::quota_group`]. Keys are
    /// model ids as reported by the harness.
    #[serde(default)]
    pub quota_models: BTreeMap<String, String>,
}

/// Optional operations and content advertised by a harness.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each ACP capability is independently advertised"
)]
pub struct Capabilities {
    pub load: bool,
    pub resume: bool,
    pub fork: bool,
    pub close: bool,
    pub delete: bool,
    pub options: bool,
    pub title: bool,
    pub archive: bool,

    pub additional_directories: bool,
    pub system_prompt: bool,
    pub system_prompt_override: bool,
    pub image: bool,
    pub audio: bool,
    pub embedded_context: bool,
}

impl From<&InitializeResponse> for Capabilities {
    fn from(initialized: &InitializeResponse) -> Self {
        let agent = &initialized.agent_capabilities;
        let session = &agent.session_capabilities;
        let prompt = &agent.prompt_capabilities;
        Self {
            load: agent.load_session,
            resume: session.resume.is_some(),
            fork: session.fork.is_some(),
            close: session.close.is_some(),
            delete: session.delete.is_some(),
            options: session.options.is_some(),
            title: session.title.is_some(),
            archive: session.archive.is_some(),

            additional_directories: session.additional_directories.is_some(),
            system_prompt: session.system_prompt.is_some(),
            system_prompt_override: session
                .system_prompt
                .as_ref()
                .and_then(|prompt| prompt.mode.as_ref())
                .is_some_and(|modes| modes.override_.is_some()),
            image: prompt.image,
            audio: prompt.audio,
            embedded_context: prompt.embedded_context,
        }
    }
}

/// Converts the harness identity reported during `initialize` into protocol
/// [`AgentInfo`].
#[must_use]
pub fn agent_info(initialized: &InitializeResponse) -> Option<AgentInfo> {
    initialized.agent_info.as_ref().map(|info| AgentInfo {
        name: info.name.clone(),
        version: info.version.clone(),
        title: info.title.clone(),
    })
}

impl Capabilities {
    /// Whether the same session identity can reopen in a new process.
    #[must_use]
    pub const fn can_restore(&self) -> bool {
        self.resume || self.load
    }
}

/// Bounds each disposable catalog probe.
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// Option values by option id: what the user or config chose for a thread.
pub type Desired = BTreeMap<String, OptionValue>;

const MODEL: &str = "model";
const THOUGHT_LEVEL: &str = "thought_level";
const SPEED: &str = "speed";

/// The category of a runner's own mode selector, which viz shows but never sets
/// from config.
const MODE: &str = "mode";
pub const LEGACY_MODE: &str = "_acp_mode";

/// Exact model and thinking selections for a delegated thread, applied before
/// its first prompt.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Selection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
}

/// A model's thinking levels, learned when a session first reported that model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ModelProfile {
    model: String,
    thinking: Option<DependentOption>,
}

/// What a harness offers a new thread: one template for model-independent
/// options, whose values stay as first observed, and a profile per observed
/// model owning its model-dependent effort.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Catalog {
    options: Vec<ConfigOption>,
    profiles: Vec<ModelProfile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    agent_info: Option<AgentInfo>,
}

impl Catalog {
    /// The harness implementation identity captured during probing, if any.
    #[must_use]
    pub const fn agent_info(&self) -> Option<&AgentInfo> {
        self.agent_info.as_ref()
    }

    /// Updates the catalog's recorded [`AgentInfo`], returning whether it
    /// changed.
    fn merge_agent_info(catalog: &mut Option<Self>, info: Option<&AgentInfo>) -> bool {
        let Some(info) = info else {
            return false;
        };
        let entry = catalog.get_or_insert_with(|| Self {
            options: Vec::new(),
            profiles: Vec::new(),
            agent_info: None,
        });
        if entry.agent_info.as_ref() == Some(info) {
            return false;
        }
        entry.agent_info = Some(info.clone());
        true
    }

    /// The catalog after a session reports `options`, or `None` when unchanged.
    /// `opened` holds the session's first-reported values, the baseline for
    /// options the catalog has not seen.
    #[must_use]
    pub fn merge(
        previous: Option<&Self>,
        options: &[ConfigOption],
        opened: &Desired,
    ) -> Option<Self> {
        let profile = ModelProfile::from_options(
            options,
            previous.map_or(&[][..], |catalog| catalog.profiles.as_slice()),
        );
        let template: Vec<ConfigOption> = options
            .iter()
            .filter(|option| profile.is_none() || option.role() != OptionRole::Thinking)
            .map(|option| {
                let baseline = previous
                    .and_then(|catalog| catalog.options.iter().find(|known| known.id == option.id))
                    .map(|known| &known.value)
                    .filter(|value| option.accepts(value))
                    .or_else(|| opened.get(&option.id));
                match baseline {
                    Some(value) if option.value != *value && option.accepts(value) => {
                        ConfigOption {
                            value: value.clone(),
                            ..option.clone()
                        }
                    }
                    _ => option.clone(),
                }
            })
            .collect();
        let Some(previous) = previous else {
            return Some(Self {
                options: template,
                profiles: profile.into_iter().collect(),
                agent_info: None,
            });
        };
        let mut next = previous.clone();
        next.options = template;
        if let Some(profile) = profile {
            match next
                .profiles
                .iter_mut()
                .find(|known| known.model == profile.model)
            {
                Some(known) => *known = profile,
                None => next.profiles.push(profile),
            }
        }
        (next != *previous).then_some(next)
    }

    /// Merges `options` into `catalog`, returning whether it changed.
    fn merge_options(catalog: &mut Option<Self>, options: &[ConfigOption]) -> bool {
        let Some(next) = Self::merge(catalog.as_ref(), options, &Desired::new()) else {
            return false;
        };
        *catalog = Some(next);
        true
    }

    /// Whether the catalog's model option offers `model`.
    #[must_use]
    pub fn offers(&self, model: &str) -> bool {
        model_option(&self.options)
            .is_some_and(|option| option.accepts(&OptionValue::Select(model.to_owned())))
    }

    /// Whether a session has reported `model`'s thinking levels.
    #[must_use]
    pub fn has_profile(&self, model: &str) -> bool {
        self.profiles.iter().any(|profile| profile.model == model)
    }

    /// Thinking option reported for this model, if one was offered.
    #[must_use]
    pub fn thinking_for(&self, model: &str) -> Option<ConfigOption> {
        self.profiles
            .iter()
            .find(|profile| profile.model == model)?
            .thinking
            .as_ref()
            .map(thinking_config)
    }

    /// The options a new thread starts with: `selected` model (else the
    /// configured one, else the template's), its thinking levels, and the
    /// configured defaults.
    #[must_use]
    pub fn options(&self, config: &HarnessConfig, selected: Option<&str>) -> Vec<ConfigOption> {
        let model = model_option(&self.options);
        let requested = selected
            .or(config.model.as_deref())
            .map(|value| OptionValue::Select(value.to_owned()));
        let value = match (model, requested) {
            (Some(model), Some(requested)) if model.accepts(&requested) => Some(requested),
            (model, _) => model.map(|model| model.value.clone()),
        };
        let profile = match &value {
            Some(OptionValue::Select(value)) => {
                self.profiles.iter().find(|profile| profile.model == *value)
            }
            _ => None,
        };
        let model_id = model.map(|model| model.id.as_str());
        let mut options: Vec<ConfigOption> = self
            .options
            .iter()
            .filter(|option| profile.is_none() || option.role() != OptionRole::Thinking)
            .map(|option| match &value {
                Some(value) if Some(option.id.as_str()) == model_id => ConfigOption {
                    value: value.clone(),
                    ..option.clone()
                },
                _ => option.clone(),
            })
            .collect();
        options.extend(
            profile
                .and_then(|profile| profile.thinking.as_ref())
                .map(thinking_config),
        );
        let preferred = config.defaults(&options);
        for option in &mut options {
            if option.category.as_deref() != Some(MODEL)
                && let Some(value) = preferred.get(&option.id)
            {
                option.value = value.clone();
            }
        }
        with_model_profiles(options, &self.profiles, config.effort.as_deref())
    }
}

fn thinking_config(thinking: &DependentOption) -> ConfigOption {
    ConfigOption {
        id: thinking.id.clone(),
        name: thinking.name.clone(),
        description: thinking.description.clone(),
        category: Some(THOUGHT_LEVEL.to_owned()),
        kind: OptionKind::Select,
        value: thinking.value.clone(),
        choices: thinking
            .choices
            .iter()
            .map(|choice| OptionChoice {
                value: choice.value.clone(),
                name: choice.name.clone(),
                description: choice.description.clone(),
                group: None,
                thinking: None,
            })
            .collect(),
    }
}

pub fn model_option(options: &[ConfigOption]) -> Option<&ConfigOption> {
    options
        .iter()
        .find(|option| option.role() == OptionRole::Model)
}

pub fn thinking_option(options: &[ConfigOption]) -> Option<&ConfigOption> {
    options
        .iter()
        .find(|option| option.role() == OptionRole::Thinking && option.kind == OptionKind::Select)
}

impl HarnessConfig {
    /// The configured `model` and `effort`, by the option each applies to, when
    /// that option offers it.
    #[must_use]
    pub fn defaults(&self, options: &[ConfigOption]) -> Desired {
        let mut result = Desired::new();
        for (value, role, key) in [
            (self.model.as_deref(), OptionRole::Model, "model"),
            (self.effort.as_deref(), OptionRole::Thinking, "effort"),
        ] {
            let Some(value) = value else { continue };
            let option = options
                .iter()
                .find(|option| option.role() == role)
                .or_else(|| options.iter().find(|option| option.id == key));
            let value = OptionValue::Select(value.to_owned());
            if let Some(option) = option.filter(|option| option.accepts(&value)) {
                result.insert(option.id.clone(), value);
            }
        }
        result
    }
}

/// The settings in `requested` the runner still offers, at the runner's actual
/// values, so a clamped request persists as what the runner applied.
pub fn reconcile(options: &[ConfigOption], requested: &Desired) -> Desired {
    options
        .iter()
        .filter(|option| requested.contains_key(&option.id) && option.accepts(&option.value))
        .map(|option| (option.id.clone(), option.value.clone()))
        .collect()
}

/// viz's view of the runner's options: categories inferred from well-known ids,
/// model choices grouped by provider, redundant name prefixes dropped, and a
/// legacy mode selector that duplicates thinking levels removed.
pub fn normalize(options: Vec<SessionConfigOption>) -> Vec<ConfigOption> {
    let normalized: Vec<ConfigOption> = options.into_iter().filter_map(convert).collect();
    let Some(thinking) = thinking_option(&normalized) else {
        return normalized;
    };
    let duplicate = |option: &ConfigOption| {
        option.role() == OptionRole::Mode
            && option.kind == OptionKind::Select
            && option.choices.len() == thinking.choices.len()
            && option
                .choices
                .iter()
                .all(|choice| thinking.accepts(&OptionValue::Select(choice.value.clone())))
    };
    let keep: Vec<bool> = normalized.iter().map(|option| !duplicate(option)).collect();
    normalized
        .into_iter()
        .zip(keep)
        .filter_map(|(option, keep)| keep.then_some(option))
        .collect()
}

fn option_category(
    id: &str,
    category: Option<crate::schema::SessionConfigOptionCategory>,
) -> Option<String> {
    category
        .and_then(|category| serde_json::to_value(category).ok())
        .and_then(|value| value.as_str().map(str::to_owned))
        .or_else(|| {
            [MODEL, THOUGHT_LEVEL, "thinking", SPEED, MODE]
                .contains(&id)
                .then(|| id.to_owned())
        })
        .map(|category| match OptionRole::of(Some(&category)) {
            OptionRole::Model => MODEL.to_owned(),
            OptionRole::Thinking => THOUGHT_LEVEL.to_owned(),
            OptionRole::Speed => SPEED.to_owned(),
            OptionRole::Mode => MODE.to_owned(),
            OptionRole::Other => category,
        })
}

fn convert(option: SessionConfigOption) -> Option<ConfigOption> {
    let id = option.id.0.to_string();
    let category = option_category(&id, option.category);
    let (kind, value, choices) = match option.kind {
        SessionConfigKind::Select(select) => {
            let display = |item: SessionConfigSelectOption, group: Option<&str>| {
                choice(item, group, category.as_deref(), &option.name)
            };
            let choices = match select.options {
                SessionConfigSelectOptions::Ungrouped(items) => {
                    items.into_iter().map(|item| display(item, None)).collect()
                }
                SessionConfigSelectOptions::Grouped(groups) => groups
                    .into_iter()
                    .flat_map(|group| {
                        let name = group.name;
                        group
                            .options
                            .into_iter()
                            .map(move |item| (item, name.clone()))
                    })
                    .map(|(item, group)| display(item, Some(&group)))
                    .collect(),
                _ => Vec::new(),
            };
            (
                OptionKind::Select,
                OptionValue::Select(select.current_value.0.to_string()),
                choices,
            )
        }
        SessionConfigKind::Boolean(boolean) => (
            OptionKind::Boolean,
            OptionValue::Boolean(boolean.current_value),
            Vec::new(),
        ),
        _ => return None,
    };
    Some(ConfigOption {
        id,
        name: option.name,
        description: option.description,
        category,
        kind,
        value,
        choices,
    })
}

fn choice(
    item: SessionConfigSelectOption,
    group: Option<&str>,
    category: Option<&str>,
    option: &str,
) -> OptionChoice {
    let value = item.value.0.to_string();
    let mut name = item.name;
    let mut label = group.map(str::to_owned);
    match category {
        Some(MODEL) => {
            label = label.or_else(|| {
                value
                    .split_once('/')
                    .map(|(provider, _)| provider.to_owned())
            });
            if let Some(label) = &label {
                let prefix = format!("{}/", label.to_lowercase());
                let end = label.len() + 1;
                if name
                    .get(..end)
                    .is_some_and(|head| head.to_lowercase() == prefix)
                {
                    name = name[end..].to_owned();
                }
            }
        }
        Some(THOUGHT_LEVEL) => {
            if let Some(rest) = name
                .strip_prefix(option)
                .and_then(|rest| rest.strip_prefix(": "))
            {
                name = rest.to_owned();
            }
        }
        _ => {}
    }
    OptionChoice {
        value,
        name,
        description: item.description,
        group: label,
        thinking: None,
    }
}

impl ModelProfile {
    /// The current model's thinking levels; a value learned on first
    /// observation is kept unless the runner no longer allows it.
    fn from_options(options: &[ConfigOption], previous: &[Self]) -> Option<Self> {
        let OptionValue::Select(model) = &model_option(options)?.value else {
            return None;
        };
        let Some(option) = thinking_option(options) else {
            return Some(Self {
                model: model.clone(),
                thinking: None,
            });
        };
        let prior = previous
            .iter()
            .find(|profile| profile.model == *model)
            .and_then(|profile| profile.thinking.as_ref())
            .map(|thinking| &thinking.value)
            .filter(|value| option.accepts(value));
        Some(Self {
            model: model.clone(),
            thinking: Some(DependentOption {
                id: option.id.clone(),
                name: option.name.clone(),
                description: option.description.clone(),
                value: prior.unwrap_or(&option.value).clone(),
                choices: option
                    .choices
                    .iter()
                    .map(|choice| DependentChoice {
                        value: choice.value.clone(),
                        name: choice.name.clone(),
                        description: choice.description.clone(),
                    })
                    .collect(),
            }),
        })
    }
}

/// Model choices annotated with their thinking levels, at the configured effort
/// where a model offers it.
fn with_model_profiles(
    options: Vec<ConfigOption>,
    profiles: &[ModelProfile],
    configured_effort: Option<&str>,
) -> Vec<ConfigOption> {
    if profiles.is_empty() {
        return options;
    }
    options
        .into_iter()
        .map(|mut option| {
            if option.category.as_deref() != Some(MODEL) {
                return option;
            }
            for choice in &mut option.choices {
                let thinking = profiles
                    .iter()
                    .find(|profile| profile.model == choice.value)
                    .and_then(|profile| profile.thinking.as_ref());
                let Some(thinking) = thinking else { continue };
                let mut thinking = thinking.clone();
                if let Some(effort) = configured_effort
                    && thinking.choices.iter().any(|choice| choice.value == effort)
                {
                    thinking.value = OptionValue::Select(effort.to_owned());
                }
                choice.thinking = Some(thinking);
            }
            option
        })
        .collect()
}

/// V1 agents may supply modes separately from config options. Some expose the
/// same choices as an option with a different category, such as pi's effort.
pub fn with_legacy_modes(
    mut options: Vec<ConfigOption>,
    modes: Option<&SessionModeState>,
) -> Vec<ConfigOption> {
    let Some(modes) = modes else { return options };
    if modes.available_modes.is_empty()
        || options.iter().any(|option| {
            option.role() == OptionRole::Mode
                || (option.choices.len() == modes.available_modes.len()
                    && modes.available_modes.iter().all(|mode| {
                        option
                            .choices
                            .iter()
                            .any(|choice| choice.value == mode.id.0.as_ref())
                    }))
        })
    {
        return options;
    }
    options.push(ConfigOption {
        id: LEGACY_MODE.to_owned(),
        name: "Mode".to_owned(),
        description: None,
        category: Some(MODE.to_owned()),
        kind: OptionKind::Select,
        value: OptionValue::Select(modes.current_mode_id.0.to_string()),
        choices: modes
            .available_modes
            .iter()
            .map(|mode| OptionChoice {
                value: mode.id.0.to_string(),
                name: mode.name.clone(),
                description: mode.description.clone(),
                group: None,
                thinking: None,
            })
            .collect(),
    });
    options
}

impl Harnesses {
    /// Gets the options for new sessions and returns any catalog change to
    /// persist.
    ///
    /// A disposable process fills a missing catalog or model profile. If a
    /// model probe fails after discovering the base catalog, the base catalog
    /// is returned.
    ///
    /// # Errors
    ///
    /// When `model` is not offered, or probing fails or times out.
    pub async fn catalog(
        &self,
        config: &HarnessConfig,
        cwd: &Path,
        stored: Option<&Catalog>,
        model: Option<&str>,
    ) -> Result<(Vec<ConfigOption>, Option<Catalog>)> {
        let mut catalog = stored.cloned();
        let mut changed = false;
        if catalog.is_none() {
            changed |= self.probe(config, cwd, None, &mut catalog).await?;
        }
        let Some(current) = &catalog else {
            return Ok((Vec::new(), None));
        };
        let requested = model.or(config.model.as_deref());
        let offered = requested.filter(|requested| current.offers(requested));
        match offered {
            Some(requested) if !current.has_profile(requested) => {
                match self.probe(config, cwd, Some(requested), &mut catalog).await {
                    Ok(probed) => changed |= probed,
                    Err(error) if changed => {
                        tracing::warn!(
                            model = requested,
                            error = &error as &dyn std::error::Error,
                            "ACP model probe failed"
                        );
                    }
                    Err(error) => return Err(error),
                }
            }
            None if model.is_some() => return Err(Error::Unavailable("model".to_owned())),
            Some(_) | None => {}
        }
        let catalog =
            catalog.ok_or_else(|| Error::Unavailable("ACP options catalog".to_owned()))?;
        let options = catalog.options(config, model);
        Ok((options, changed.then_some(catalog)))
    }

    /// Checks the harness with a disposable process and returns its catalog
    /// with the base options as reported now, keeping known model profiles.
    ///
    /// # Errors
    /// When the harness fails to start, open a session, or answer in time.
    pub async fn refresh(
        &self,
        config: &HarnessConfig,
        cwd: &Path,
        stored: Option<&Catalog>,
    ) -> Result<Catalog> {
        let mut catalog = stored.cloned();
        self.probe(config, cwd, None, &mut catalog).await?;
        catalog.ok_or_else(|| Error::Unavailable("ACP options catalog".to_owned()))
    }

    /// Learns `catalog` from a disposable process. Without a `model`, an agent
    /// with `session/options` reports the defaults without creating a session.
    /// Otherwise, since ACP cannot fetch settings for an inactive model, this
    /// asks a prompt-free session after selecting `model`, then deletes it.
    /// Returns whether `catalog` changed.
    async fn probe(
        &self,
        config: &HarnessConfig,
        cwd: &Path,
        model: Option<&str>,
        catalog: &mut Option<Catalog>,
    ) -> Result<bool> {
        let (send, reported) = tokio::sync::watch::channel(None);
        let sink = UpdateSink::Options(send);
        Disposable {
            harnesses: self,
            config,
            cwd,
            timeout: PROBE_TIMEOUT,
            updates: sink,
        }
        .run(async |agent| {
            let mut changed = Catalog::merge_agent_info(catalog, agent.agent_info());
            if model.is_none()
                && let Some(options) = agent.session_options(cwd).await?
            {
                changed |= Catalog::merge_options(
                    catalog,
                    &with_legacy_modes(
                        normalize(options.config_options.unwrap_or_default()),
                        options.modes.as_ref(),
                    ),
                );
                return Ok(changed);
            }
            let response = agent.new_session(&SessionSetup::new(cwd)).await?;
            let session = response.session_id.0.to_string();
            let options = response.config_options.map_or_else(
                || reported.borrow().clone().map_or_else(Vec::new, normalize),
                normalize,
            );
            let options = with_legacy_modes(options, response.modes.as_ref());
            let result = agent.select_model(&session, options, model, catalog).await;
            if agent.capabilities().delete
                && let Err(error) = agent.delete_session(&session).await
                && !error.is_method_missing()
            {
                tracing::warn!("ACP {} catalog cleanup: {error:#}", agent.label());
            }
            result.map(|options_changed| changed || options_changed)
        })
        .await
    }
}

/// Free-function form of [`Harnesses::catalog`] for callers that hold the
/// harness set separately.
///
/// # Errors
///
/// As [`Harnesses::catalog`].
pub async fn catalog(
    harnesses: &Harnesses,
    config: &HarnessConfig,
    cwd: &Path,
    stored: Option<&Catalog>,
    model: Option<&str>,
) -> Result<(Vec<ConfigOption>, Option<Catalog>)> {
    harnesses.catalog(config, cwd, stored, model).await
}

/// Free-function form of [`Harnesses::refresh`] for callers that hold the
/// harness set separately.
///
/// # Errors
///
/// As [`Harnesses::refresh`].
pub async fn refresh(
    harnesses: &Harnesses,
    config: &HarnessConfig,
    cwd: &Path,
    stored: Option<&Catalog>,
) -> Result<Catalog> {
    harnesses.refresh(config, cwd, stored).await
}

impl Client {
    /// Merges the probe session's `options` into `catalog`, then those after
    /// selecting `model`, if given.
    async fn select_model(
        &self,
        session: &str,
        options: Vec<ConfigOption>,
        model: Option<&str>,
        catalog: &mut Option<Catalog>,
    ) -> Result<bool> {
        let mut changed = Catalog::merge_options(catalog, &options);
        let Some(model) = model else {
            return Ok(changed);
        };
        let wanted = OptionValue::Select(model.to_owned());
        let setting = model_option(&options);
        if setting.is_some_and(|setting| setting.value == wanted) {
            return Ok(changed);
        }
        let id = setting
            .filter(|setting| setting.accepts(&wanted))
            .map(|setting| setting.id.clone())
            .ok_or_else(|| Error::Unavailable("model".to_owned()))?;
        let selected = self.set_option(session, &id, &wanted).await?;
        changed |= Catalog::merge_options(catalog, &normalize(selected.config_options));
        Ok(changed)
    }
}
