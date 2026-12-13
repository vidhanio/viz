//! A new thread's launch settings, and where it runs from the directory viz
//! was started in.

use std::{
    borrow::Cow,
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use viz_protocol::{
    ConfigOption, DraftLaunch, Harness, LaunchThread, OptionChange, OptionValue, Placement,
    Project, Prompt, ThreadId, ThreadSummary, WorktreeTarget,
};

use crate::options::{ModelLevels, OptionRole, select_option};

/// Choices for a thread that has not been launched yet, and the rules for
/// changing them.
///
/// The model and thinking level travel as `placement.model` and
/// `placement.thinking`, never in `options`: the server applies them by role,
/// whatever the harness calls its options.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaunchSettings {
    /// The project directory new threads run in.
    pub project: Option<String>,
    /// Whether `project` must be registered before the first launch.
    pub register: bool,
    /// Explicitly chosen harness id; `None` uses the server default.
    pub harness: Option<String>,
    /// Exact model value.
    pub model: Option<String>,
    /// Exact thinking level value.
    pub thinking: Option<String>,
    pub title: Option<String>,
    /// The checkout to run in; `None` uses the project's own directory.
    pub worktree: Option<WorktreeTarget>,
    /// Whether a new worktree bases on the remote-tracking ref.
    pub remote_base: bool,
    /// Other harness options by id.
    pub options: BTreeMap<String, OptionValue>,
}

/// Explicit CLI and picker values take precedence over every saved draft.
#[derive(Debug, Default, Clone)]
pub struct LaunchOverrides(pub LaunchSettings);

impl LaunchOverrides {
    /// Keep a picker edit explicit when a later draft arrives.
    pub fn edit(&mut self, settings: &mut LaunchSettings, edit: impl Fn(&mut LaunchSettings)) {
        edit(settings);
        edit(&mut self.0);
    }

    /// Replace inherited values while retaining explicit choices.
    pub fn apply(&self, settings: &mut LaunchSettings, saved: DraftLaunch) {
        let chosen = &self.0;
        settings.harness = chosen.harness.clone().or(saved.placement.harness);
        settings.model = chosen.model.clone().or(saved.placement.model);
        settings.thinking = chosen.thinking.clone().or(saved.placement.thinking);
        settings.remote_base = if chosen.worktree.is_some() {
            chosen.remote_base
        } else {
            saved.remote_base
        };
        settings.worktree = chosen.worktree.clone().or(saved.placement.worktree);
        settings.options = saved.options;
        settings.options.extend(chosen.options.clone());
    }
}

impl LaunchSettings {
    /// Choose a checkout without retaining a previous remote base.
    pub fn set_worktree(&mut self, target: WorktreeTarget) {
        self.worktree = Some(target);
        self.remote_base = false;
    }

    /// Pin a harness and model together, optionally choosing effort in the same
    /// edit.
    pub fn choose_model(
        &mut self,
        harnesses: &[Harness],
        harness: String,
        model: Option<String>,
        effort: Option<OptionChange>,
    ) {
        if self
            .launch_harness(harnesses)
            .is_none_or(|entry| entry.id != harness)
        {
            self.thinking = None;
            self.options.clear();
        }
        self.harness = Some(harness);
        if let Some(entry) = self.launch_harness(harnesses) {
            self.set_model(&entry.options, model);
            if let Some(change) = effort {
                self.set(&entry.options, &change.option, change.value);
            }
        }
    }

    fn set_model(&mut self, catalog: &[ConfigOption], model: Option<String>) {
        self.model = model;
        if self.model.is_none()
            || self
                .thinking
                .as_deref()
                .is_some_and(|level| !self.levels(catalog).is_some_and(|levels| levels.has(level)))
        {
            self.thinking = None;
        }
    }

    /// Settings a saved launch draft describes.
    #[must_use]
    pub fn from_draft(launch: DraftLaunch) -> Self {
        let Placement {
            project,
            worktree,
            harness,
            model,
            thinking,
        } = launch.placement;
        Self {
            project,
            harness,
            model,
            thinking,
            worktree,
            remote_base: launch.remote_base,
            options: launch.options,
            ..Self::default()
        }
    }

    /// Where the thread runs and with which harness and model.
    #[must_use]
    pub fn placement(&self) -> Placement {
        Placement {
            project: self.project.clone(),
            worktree: self.worktree.clone(),
            harness: self.harness.clone(),
            model: self.model.clone(),
            thinking: self.thinking.clone(),
        }
    }

    /// The settings a launch draft saves.
    #[must_use]
    pub fn draft(&self) -> DraftLaunch {
        DraftLaunch {
            placement: self.placement(),
            remote_base: self.remote_base,
            options: self.options.clone(),
        }
    }

    /// The checkout this launches in.
    #[must_use]
    pub fn checkout(&self) -> WorktreeTarget {
        self.placement().checkout()
    }

    /// The `thread.launch` request for `prompt`.
    #[must_use]
    pub fn launch(&self, prompt: Option<Prompt>) -> LaunchThread {
        LaunchThread {
            title: self.title.clone(),
            prompt,
            placement: self.placement(),
            options: self.options.clone(),
            ..LaunchThread::default()
        }
    }

    /// The harness this launches with; see [`launch_harness`].
    #[must_use]
    pub fn launch_harness<'a>(&self, harnesses: &'a [Harness]) -> Option<&'a Harness> {
        launch_harness(self.harness.as_deref(), harnesses)
    }

    /// Chooses the project; the checkout reverts to its own directory.
    pub fn set_project(&mut self, project: Option<String>, register: bool) {
        self.project = project;
        self.register = register;
        self.worktree = None;
        self.remote_base = false;
    }

    /// The value `option` of the launching harness's `catalog` starts with:
    /// the choice made here, else the catalog's.
    #[must_use]
    pub fn value<'a>(&'a self, option: &'a ConfigOption) -> Cow<'a, OptionValue> {
        let chosen = match option.role() {
            OptionRole::Model => self.model.as_ref(),
            OptionRole::Thinking => self.thinking.as_ref(),
            OptionRole::Mode | OptionRole::Speed | OptionRole::Other => None,
        };
        match (chosen, self.options.get(&option.id)) {
            (Some(value), _) => Cow::Owned(OptionValue::Select(value.clone())),
            (None, Some(value)) => Cow::Borrowed(value),
            (None, None) => Cow::Owned(option.value()),
        }
    }

    /// The thinking levels of the model this launches with. `None` when a
    /// chosen model's levels have not been reported yet; see
    /// [`Self::unseen_levels`].
    #[must_use]
    pub fn levels<'a>(&self, catalog: &'a [ConfigOption]) -> Option<ModelLevels<'a>> {
        let current = select_option(catalog, OptionRole::Thinking).map(ModelLevels::Current);
        let Some(model) = select_option(catalog, OptionRole::Model) else {
            return current;
        };
        match &self.model {
            Some(chosen) if !matches!(&model.value(), OptionValue::Select(value) if value == chosen) => {
                model
                    .choices()
                    .iter()
                    .find(|choice| choice.value == *chosen)
                    .and_then(|choice| choice.thinking.as_ref())
                    .map(ModelLevels::Model)
            }
            _ => current,
        }
    }

    /// The selected thinking level within `levels`.
    #[must_use]
    pub fn thinking_in<'a>(&'a self, levels: ModelLevels<'a>) -> Option<&'a str> {
        levels.value(self.thinking.as_deref())
    }

    /// Sets option `id` of the launching harness's `catalog`. A new model
    /// keeps the thinking level only when it offers that level.
    pub fn set(&mut self, catalog: &[ConfigOption], id: &str, value: OptionValue) {
        let role = catalog
            .iter()
            .find(|option| option.id == id)
            .map(ConfigOption::role)
            .or_else(|| {
                catalog
                    .iter()
                    .flat_map(ConfigOption::choices)
                    .filter_map(|choice| choice.thinking.as_ref())
                    .any(|levels| levels.id == id)
                    .then_some(OptionRole::Thinking)
            })
            .unwrap_or(OptionRole::Other);
        match (role, value) {
            (OptionRole::Model, OptionValue::Select(model)) => {
                self.set_model(catalog, Some(model));
            }
            (OptionRole::Thinking, OptionValue::Select(level)) => self.thinking = Some(level),
            (_, value) => {
                self.options.insert(id.to_owned(), value);
            }
        }
    }

    /// The chosen model whose thinking levels `harness` has not reported, so
    /// a client should fetch `harness.options` for it.
    #[must_use]
    pub fn unseen_levels(&self, harness: &Harness) -> Option<&str> {
        let chosen = self.model.as_deref()?;
        let model = select_option(&harness.options, OptionRole::Model)?;
        let current = matches!(&model.value(), OptionValue::Select(value) if value == chosen);
        let known = model
            .choices()
            .iter()
            .any(|choice| choice.value == chosen && choice.thinking.is_some());
        (!current && !known).then_some(chosen)
    }
}

/// The harness a new thread launches with, as the server chooses it.
///
/// The explicit choice wins, then the server's default (the only harness when
/// just one is configured). `None` when none applies: the server refuses that
/// launch, so the user must choose.
#[must_use]
pub fn launch_harness<'a>(chosen: Option<&str>, harnesses: &'a [Harness]) -> Option<&'a Harness> {
    chosen.map_or_else(
        || harnesses.iter().find(|harness| harness.default),
        |id| harnesses.iter().find(|harness| harness.id == id),
    )
}

/// Chooses the project for new threads and whether it must be registered.
///
/// An explicit project is matched by path, name, or id. Otherwise, when the
/// server shares this machine, the innermost registered project containing
/// `cwd` is used; failing that, the enclosing Git checkout (or `cwd` itself)
/// is registered on the first launch, so `cd repo && viz` works like any
/// local coding agent. The home and root directories are never registered;
/// threads started there get the server's private scratch folder. A remote
/// server's paths are unrelated to `cwd`, so only an explicit project applies.
#[must_use]
pub fn resolve<'a>(
    projects: impl IntoIterator<Item = &'a Project>,
    cwd: &Path,
    explicit: Option<&str>,
    same_host: bool,
) -> (Option<String>, bool) {
    let mut projects = projects.into_iter();
    if let Some(explicit) = explicit {
        if let Some(project) = projects.find(|project| {
            project.path == explicit
                || project.name == explicit
                || project.id.to_string() == explicit
        }) {
            return (Some(project.path.clone()), false);
        }
        let path = same_host
            .then(|| std::fs::canonicalize(explicit).ok())
            .flatten()
            .map_or_else(|| explicit.to_owned(), |path| path.display().to_string());
        return (Some(path), true);
    }
    if !same_host {
        return (None, false);
    }
    let cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    if let Some(project) = projects
        .filter(|project| cwd.starts_with(&project.path))
        .max_by_key(|project| project.path.len())
    {
        return (Some(project.path.clone()), false);
    }
    let root = git_root(&cwd).unwrap_or(cwd);
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .map(|home| std::fs::canonicalize(&home).unwrap_or(home));
    if root.parent().is_none() || home.is_some_and(|home| home == root) {
        return (None, false);
    }
    (Some(root.display().to_string()), true)
}

/// The most recently updated top-level thread in `project`.
#[must_use]
pub fn latest<'a>(
    threads: impl IntoIterator<Item = &'a ThreadSummary>,
    project: Option<&str>,
) -> Option<ThreadId> {
    threads
        .into_iter()
        .filter(|thread| {
            thread.parent.is_none()
                && !thread.lifecycle.archived
                && thread.project.as_deref() == project
        })
        .max_by_key(|thread| thread.updated_at)
        .map(|thread| thread.id)
}

fn git_root(path: &Path) -> Option<PathBuf> {
    path.ancestors()
        .find(|dir| dir.join(".git").exists())
        .map(Path::to_path_buf)
}

#[cfg(test)]
pub(crate) mod tests {
    use viz_protocol::{DependentChoice, DependentOption, OptionChoice, OptionControl};

    use super::*;

    fn select(id: &str, category: &str, value: &str, choices: Vec<OptionChoice>) -> ConfigOption {
        ConfigOption {
            id: id.into(),
            name: id.into(),
            description: None,
            category: Some(category.into()),
            control: OptionControl::Select {
                value: value.into(),
                choices,
            },
        }
    }

    fn choice(value: &str, levels: Option<&[&str]>) -> OptionChoice {
        OptionChoice {
            value: value.into(),
            name: value.into(),
            description: None,
            group: None,
            thinking: levels.map(|levels| DependentOption {
                id: "effort".into(),
                name: "Effort".into(),
                description: None,
                value: levels[0].into(),
                choices: levels
                    .iter()
                    .map(|level| DependentChoice {
                        value: (*level).into(),
                        name: (*level).into(),
                        description: None,
                    })
                    .collect(),
            }),
        }
    }

    /// `sonnet` is current with `low`/`high` effort; `opus` reports
    /// `high`/`max`; `haiku` has not reported its levels.
    fn catalog() -> Vec<ConfigOption> {
        vec![
            select(
                "model",
                "model",
                "sonnet",
                vec![
                    choice("sonnet", None),
                    choice("opus", Some(&["high", "max"])),
                    choice("haiku", None),
                ],
            ),
            select(
                "effort",
                "thought_level",
                "low",
                vec![choice("low", None), choice("high", None)],
            ),
            select("speed", "speed", "standard", vec![choice("standard", None)]),
        ]
    }

    pub fn harness(name: String) -> Harness {
        Harness {
            id: "claude".into(),
            name,
            default: true,
            icon: viz_protocol::HarnessIcon::Claude,
            options: catalog(),
            commands: Vec::new(),
            agent_info: None,
        }
    }

    /// A chosen model and level must travel by role, which the server applies
    /// whatever the harness calls those options.
    #[test]
    fn model_and_thinking_launch_by_role() {
        let catalog = catalog();
        let mut launch = LaunchSettings::default();
        launch.set(&catalog, "model", OptionValue::Select("opus".into()));
        launch.set(&catalog, "effort", OptionValue::Select("max".into()));
        launch.set(&catalog, "speed", OptionValue::Select("standard".into()));
        let request = launch.launch(None);
        assert_eq!(request.placement.model.as_deref(), Some("opus"));
        assert_eq!(request.placement.thinking.as_deref(), Some("max"));
        assert_eq!(request.options.keys().collect::<Vec<_>>(), ["speed"]);
        assert_eq!(LaunchSettings::from_draft(launch.draft()), launch);
    }

    #[test]
    fn a_new_model_keeps_only_a_level_it_offers() {
        let catalog = catalog();
        let mut launch = LaunchSettings::default();
        launch.set(&catalog, "effort", OptionValue::Select("high".into()));
        launch.set(&catalog, "model", OptionValue::Select("opus".into()));
        assert_eq!(launch.thinking.as_deref(), Some("high"));
        launch.set(&catalog, "effort", OptionValue::Select("max".into()));
        launch.set(&catalog, "model", OptionValue::Select("sonnet".into()));
        assert_eq!(launch.thinking, None);
        launch.set(&catalog, "model", OptionValue::Select("haiku".into()));
        assert!(launch.levels(&catalog).is_none());
        let harness = harness("Claude".into());
        assert_eq!(launch.unseen_levels(&harness), Some("haiku"));
    }
}
