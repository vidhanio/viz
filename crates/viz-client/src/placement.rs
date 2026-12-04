//! A new thread's launch settings, and where it runs from the directory viz
//! was started in.

use std::{
    borrow::Cow,
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use viz_protocol::{
    ConfigOption, DraftLaunch, Harness, LaunchThread, OptionValue, Placement, Project, Prompt,
    ThreadId, ThreadSummary, WorktreeTarget,
};

use crate::options::{ModelLevels, OptionRole, select_option};

/// Choices for a thread that has not been launched yet, and the rules for
/// changing them.
///
/// The model and thinking level travel as `placement.model` and
/// `placement.thinking`, never in `options`: the server applies them by role,
/// whatever the harness calls its options, and fills in project defaults only
/// for what is omitted. Putting a chosen model in `options` instead would let a
/// project's default model win over it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaunchSettings {
    /// The project directory new threads run in.
    pub project: Option<String>,
    /// Whether `project` must be registered before the first launch.
    pub register: bool,
    /// Explicitly chosen harness id; `None` uses the project or server default.
    pub harness: Option<String>,
    /// Exact model value.
    pub model: Option<String>,
    /// Exact thinking level value.
    pub thinking: Option<String>,
    pub title: Option<String>,
    /// The checkout to run in; `None` uses the workspace default.
    pub worktree: Option<WorktreeTarget>,
    /// Whether a new worktree bases on the remote-tracking ref.
    pub remote_base: bool,
    /// Other harness options by id.
    pub options: BTreeMap<String, OptionValue>,
}

impl LaunchSettings {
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
    pub fn launch_harness<'a>(
        &self,
        project: Option<&Project>,
        harnesses: &'a [Harness],
    ) -> Option<&'a Harness> {
        launch_harness(self.harness.as_deref(), project, harnesses)
    }

    /// Chooses the project; the checkout reverts to the project's default.
    pub fn set_project(&mut self, project: Option<String>, register: bool) {
        self.project = project;
        self.register = register;
        self.worktree = None;
        self.remote_base = false;
    }

    /// Chooses `harness`, pinning it even when it is the default: a chosen
    /// model belongs to it. Models and options reset when the harness this
    /// launches with changes.
    pub fn set_harness(
        &mut self,
        harness: String,
        project: Option<&Project>,
        harnesses: &[Harness],
    ) {
        let current = self
            .launch_harness(project, harnesses)
            .map(|h| h.id.as_str());
        if current != Some(harness.as_str()) {
            self.model = None;
            self.thinking = None;
            self.options.clear();
        }
        self.harness = Some(harness);
    }

    /// The value `option` of the launching harness's `catalog` starts with:
    /// the choice made here, else the catalog's.
    #[must_use]
    pub fn value<'a>(&'a self, option: &'a ConfigOption) -> Cow<'a, OptionValue> {
        let chosen = match option.role() {
            OptionRole::Model => self.model.as_ref(),
            OptionRole::Thinking => self.thinking.as_ref(),
            OptionRole::Mode | OptionRole::Other => None,
        };
        chosen.map_or_else(
            || Cow::Borrowed(self.options.get(&option.id).unwrap_or(&option.value)),
            |value| Cow::Owned(OptionValue::Select(value.clone())),
        )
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
            Some(chosen) if !matches!(&model.value, OptionValue::Select(value) if value == chosen) => {
                model
                    .choices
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
                    .flat_map(|option| &option.choices)
                    .filter_map(|choice| choice.thinking.as_ref())
                    .any(|levels| levels.id == id)
                    .then_some(OptionRole::Thinking)
            })
            .unwrap_or(OptionRole::Other);
        match (role, value) {
            (OptionRole::Model, OptionValue::Select(model)) => {
                self.model = Some(model);
                if self
                    .thinking
                    .as_deref()
                    .is_some_and(|level| !self.levels(catalog).is_some_and(|l| l.has(level)))
                {
                    self.thinking = None;
                }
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
        let current = matches!(&model.value, OptionValue::Select(value) if value == chosen);
        let known = model
            .choices
            .iter()
            .any(|choice| choice.value == chosen && choice.thinking.is_some());
        (!current && !known).then_some(chosen)
    }
}

/// The harness a new thread launches with, as the server chooses it.
///
/// The explicit choice wins, then the project's default, then the server's
/// default (the only harness when just one is configured). `None` when none
/// applies: the server refuses that launch, so the user must choose.
#[must_use]
pub fn launch_harness<'a>(
    chosen: Option<&str>,
    project: Option<&Project>,
    harnesses: &'a [Harness],
) -> Option<&'a Harness> {
    chosen
        .or_else(|| project?.settings.default_harness.as_deref())
        .map_or_else(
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
pub fn resolve(
    projects: &[Project],
    cwd: &Path,
    explicit: Option<&str>,
    same_host: bool,
) -> (Option<String>, bool) {
    if let Some(explicit) = explicit {
        if let Some(project) = projects.iter().find(|project| {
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
        .iter()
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
pub fn latest(threads: &[ThreadSummary], project: Option<&str>) -> Option<ThreadId> {
    threads
        .iter()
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
mod tests {
    use viz_protocol::{DependentChoice, DependentOption, OptionChoice, OptionKind};

    use super::*;

    fn select(id: &str, category: &str, value: &str, choices: Vec<OptionChoice>) -> ConfigOption {
        ConfigOption {
            id: id.into(),
            name: id.into(),
            description: None,
            category: Some(category.into()),
            kind: OptionKind::Select,
            value: OptionValue::Select(value.into()),
            choices,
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
                value: OptionValue::Select(levels[0].into()),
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

    /// A chosen model and level must travel by role: in `options` the server
    /// would apply a project's default model over them.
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
        let harness = Harness {
            id: "claude".into(),
            name: "Claude".into(),
            default: true,
            icon: viz_protocol::HarnessIcon::Claude,
            options: catalog,
            commands: Vec::new(),
        };
        assert_eq!(launch.unseen_levels(&harness), Some("haiku"));
    }
}
