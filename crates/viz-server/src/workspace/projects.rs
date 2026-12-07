//! Projects: records, settings validation, checkout defaults, and bounded
//! directory presentation.

use std::{
    env,
    path::{Path, PathBuf},
};

use sqlx::SqliteConnection;
use viz_protocol::{
    DirectoryEdit, LaunchThread, OptionValue, Patch, ProjectIcon, ProjectId, ProjectSettings,
    ProjectSettingsPatch,
};

use super::{Workspace, from_json, json, now, transcript::serialized_len};
use crate::{error::Error, wire::Project, workspace::StoredId};

pub(in crate::workspace) async fn directory(path: &Path) -> Result<PathBuf, Error> {
    let path = if let Ok(rest) = path.strip_prefix("~") {
        PathBuf::from(env::var_os("HOME").ok_or_else(|| Error::invalid("HOME is not set"))?)
            .join(rest)
    } else {
        path.to_path_buf()
    };
    let canonical = tokio::fs::canonicalize(&path)
        .await
        .map_err(|source| Error::Directory {
            path: path.clone(),
            source,
        })?;
    let metadata = tokio::fs::metadata(&canonical).await?;
    if !metadata.is_dir() {
        return Err(Error::NotADirectory(path));
    }
    Ok(canonical)
}

pub(in crate::workspace) fn path_text(path: &Path) -> Result<&str, Error> {
    path.to_str()
        .ok_or_else(|| Error::invalid("working directory is not UTF-8"))
}

/// One row of `projects`.
#[derive(Debug)]
pub(in crate::workspace) struct StoredProject {
    pub(in crate::workspace) path: String,
    pub(in crate::workspace) name: String,
    pub(in crate::workspace) settings: ProjectSettings,
    id: ProjectId,
    created_at: i64,
    git: bool,
    branch: Option<String>,
}

/// The raw row shape before ids and JSON are decoded.
#[derive(Debug, sqlx::FromRow)]
struct ProjectRow {
    id: Vec<u8>,
    path: String,
    name: String,
    created_at: i64,
    settings: String,
    git: i64,
    branch: Option<String>,
}

impl ProjectRow {
    fn into_project(self) -> Result<StoredProject, Error> {
        Ok(StoredProject {
            id: ProjectId::from_stored(&self.id)?,
            path: self.path,
            name: self.name,
            created_at: self.created_at,
            settings: from_json(&self.settings)?,
            git: self.git != 0,
            branch: self.branch,
        })
    }
}

impl StoredProject {
    pub(in crate::workspace) async fn find(
        db: &mut SqliteConnection,
        path: &str,
    ) -> Result<Option<Self>, Error> {
        let __sqlx_arg87_0 = path;
        let row = sqlx::query_as!(
            ProjectRow,
            "SELECT id, path, name, created_at, settings,
                    coalesce((SELECT is_git FROM checkouts WHERE path = projects.path), 0)
                        AS \"git!: i64\",
                    (SELECT branch FROM checkouts WHERE path = projects.path) AS branch
             FROM projects WHERE path = ?1",
            __sqlx_arg87_0,
        )
        .fetch_optional(db)
        .await?;
        row.map(ProjectRow::into_project).transpose()
    }

    pub(in crate::workspace) async fn require(
        db: &mut SqliteConnection,
        path: &str,
    ) -> Result<Self, Error> {
        Self::find(db, path)
            .await?
            .ok_or_else(|| Error::NoProject(path.to_owned()))
    }

    /// Records a new project, or returns the one at `path`.
    pub(in crate::workspace) async fn insert(
        db: &mut SqliteConnection,
        path: &str,
        name: &str,
    ) -> Result<Self, Error> {
        let project = Self {
            id: ProjectId::new(),
            path: path.to_owned(),
            name: name.to_owned(),
            created_at: now(),
            settings: ProjectSettings::default(),
            git: false,
            branch: None,
        };
        let __sqlx_arg88_0 = project.id.stored();
        let __sqlx_arg88_1 = project.path.clone();
        let __sqlx_arg88_2 = project.name.clone();
        let __sqlx_arg88_3 = project.created_at;
        let __sqlx_arg88_4 = json(&project.settings)?;
        sqlx::query!(
            "INSERT INTO projects (id, path, name, created_at, settings)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            __sqlx_arg88_0,
            __sqlx_arg88_1,
            __sqlx_arg88_2,
            __sqlx_arg88_3,
            __sqlx_arg88_4,
        )
        .execute(db)
        .await?;
        Ok(project)
    }

    pub(in crate::workspace) async fn save(&self, db: &mut SqliteConnection) -> Result<(), Error> {
        let __sqlx_arg89_0 = self.path.as_str();
        let __sqlx_arg89_1 = self.name.as_str();
        let __sqlx_arg89_2 = json(&self.settings)?;
        sqlx::query!(
            "UPDATE projects SET name = ?2, settings = ?3 WHERE path = ?1",
            __sqlx_arg89_0,
            __sqlx_arg89_1,
            __sqlx_arg89_2,
        )
        .execute(db)
        .await?;
        Ok(())
    }

    pub(in crate::workspace) async fn paths(
        db: &mut SqliteConnection,
    ) -> Result<Vec<String>, Error> {
        Ok(
            sqlx::query_scalar!("SELECT path FROM projects ORDER BY path")
                .fetch_all(db)
                .await?,
        )
    }

    pub(in crate::workspace) fn into_project(self) -> Project {
        Project {
            id: self.id,
            path: self.path,
            name: self.name,
            created_at: self.created_at,
            settings: self.settings,
            git: self.git,
            branch: self.branch,
            partial: false,
        }
    }
}

pub(in crate::workspace) async fn project_rows(
    db: &mut SqliteConnection,
) -> Result<Vec<Project>, Error> {
    let rows = sqlx::query_as!(
        ProjectRow,
        "SELECT id, path, name, created_at, settings,
                coalesce((SELECT is_git FROM checkouts WHERE path = projects.path), 0) AS git,
                (SELECT branch FROM checkouts WHERE path = projects.path) AS branch
         FROM projects ORDER BY name, path",
    )
    .fetch_all(db)
    .await?;
    rows.into_iter()
        .map(|row| Ok(row.into_project()?.into_project()))
        .collect()
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum Rejection {
    #[error("project name must not be empty")]
    EmptyName,
    #[error("invalid project icon")]
    Icon,
    #[error("invalid branch prefix")]
    BranchPrefix,
}

/// Trims a project name and rejects one that is blank.
///
/// # Errors
/// Returns [`Rejection::EmptyName`] when the name has no non-whitespace text.
pub(crate) fn validate_name(name: Option<String>) -> Result<Option<String>, Rejection> {
    name.map(|name| {
        let name = name.trim();
        if name.is_empty() {
            Err(Rejection::EmptyName)
        } else {
            Ok(name.to_owned())
        }
    })
    .transpose()
}

/// Apply a patch to persisted preferences using validated filesystem and
/// harness facts.
///
/// # Errors
/// Returns the invalid setting.
pub(crate) fn edit(
    mut settings: ProjectSettings,
    patch: ProjectSettingsPatch,
) -> Result<ProjectSettings, Rejection> {
    if let Patch::Set(prefix) = &patch.branch_prefix
        && (prefix.is_empty()
            || !prefix
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "/_-".contains(c)))
    {
        return Err(Rejection::BranchPrefix);
    }
    if let Some(icon) = patch.icon {
        settings.icon = match icon {
            ProjectIcon::Automatic => ProjectIcon::Automatic,
            ProjectIcon::Lucide { name, color }
                if !name.is_empty() && name.len() <= 80 && color.len() <= 32 =>
            {
                ProjectIcon::Lucide { name, color }
            }
            ProjectIcon::Emoji { emoji } if !emoji.trim().is_empty() && emoji.len() <= 64 => {
                ProjectIcon::Emoji { emoji }
            }
            ProjectIcon::Lucide { .. } | ProjectIcon::Emoji { .. } => {
                return Err(Rejection::Icon);
            }
        };
    }
    settings.archived = patch.archived.unwrap_or(settings.archived);
    settings.default_checkout = patch.default_checkout.unwrap_or(settings.default_checkout);
    if let Some(options) = patch.default_options {
        settings.default_options = options;
    }
    if let Some(edit) = patch.additional_directories {
        match edit {
            DirectoryEdit::Add(dir) => {
                if !settings.additional_directories.contains(&dir) {
                    settings.additional_directories.push(dir);
                }
                settings.additional_directories.sort_unstable();
                settings.additional_directories.dedup();
            }
            DirectoryEdit::Remove(dir) => settings
                .additional_directories
                .retain(|stored| stored != &dir),
            DirectoryEdit::Replace(dirs) => settings.additional_directories = dirs,
        }
    }
    settings.order = patch.order.apply(settings.order.take());
    settings.default_harness = patch.default_harness.apply(settings.default_harness.take());
    settings.default_model = patch.default_model.apply(settings.default_model.take());
    settings.base_branch = patch.base_branch.apply(settings.base_branch.take());
    settings.branch_prefix = patch.branch_prefix.apply(settings.branch_prefix.take());
    Ok(settings)
}

/// Apply project defaults to the runner fields the caller omitted, and return
/// the project's default model. The checkout is resolved where it is placed,
/// by `ProjectSettings::checkout`.
///
/// The default model is not an exact `placement.model`: that would override a
/// model the caller chose by option id in `options`, and fail the launch when
/// the harness no longer offers it. It applies like the harness's configured
/// defaults instead, below every explicit choice.
pub(in crate::workspace) fn launch_defaults(
    args: &mut LaunchThread,
    settings: ProjectSettings,
) -> Option<String> {
    if args.placement.harness.is_none() {
        args.placement.harness = settings.default_harness;
    }
    for (key, value) in settings.default_options {
        args.options.entry(key).or_insert(value);
    }
    settings.default_model
}

/// Space a project may occupy in a directory page. Directory pages use the
/// first-page budget, but one item is always admitted, so leave ample room for
/// the surrounding page and transport envelope.
const PROJECT_WIRE_BYTES: usize = 64 * 1024;
const NAME_BYTES: usize = 8 * 1024;
const SETTING_BYTES: usize = 256;
const OPTIONS: usize = 16;
const DIRECTORIES: usize = 8;

/// Projects a record for the directory, marking shortened values as partial.
pub(in crate::workspace) fn preview(mut project: Project) -> Project {
    if serialized_len(&project) <= PROJECT_WIRE_BYTES {
        return project;
    }

    project.partial = true;
    truncate(&mut project.name, NAME_BYTES);
    truncate_setting(&mut project.settings.default_harness);
    truncate_setting(&mut project.settings.default_model);
    truncate_setting(&mut project.settings.base_branch);
    truncate_setting(&mut project.settings.branch_prefix);
    match &mut project.settings.icon {
        ProjectIcon::Automatic => {}
        ProjectIcon::Lucide { name, color } => {
            truncate(name, SETTING_BYTES);
            truncate(color, SETTING_BYTES);
        }
        ProjectIcon::Emoji { emoji } => truncate(emoji, SETTING_BYTES),
    }
    project.settings.default_options = std::mem::take(&mut project.settings.default_options)
        .into_iter()
        .take(OPTIONS)
        .map(|(mut key, mut value)| {
            truncate(&mut key, SETTING_BYTES);
            if let OptionValue::Select(choice) = &mut value {
                truncate(choice, SETTING_BYTES);
            }
            (key, value)
        })
        .collect();
    project
        .settings
        .additional_directories
        .truncate(DIRECTORIES);
    for directory in &mut project.settings.additional_directories {
        truncate(directory, SETTING_BYTES);
    }

    if serialized_len(&project) > PROJECT_WIRE_BYTES {
        project.settings = ProjectSettings::default();
        truncate(&mut project.name, 1024);
    }
    debug_assert!(serialized_len(&project) <= PROJECT_WIRE_BYTES);
    project
}

fn truncate_setting(value: &mut Option<String>) {
    if let Some(value) = value {
        truncate(value, SETTING_BYTES);
    }
}

fn truncate(value: &mut String, max: usize) {
    if value.len() <= max {
        return;
    }
    let mut end = max;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value.truncate(end);
}

#[cfg(test)]
mod tests {
    use viz_protocol::{ProjectId, ProjectSettings};

    use super::*;

    fn project(name: String) -> Project {
        Project {
            id: ProjectId::new(),
            settings: ProjectSettings::default(),
            name,
            path: "/work/project".into(),
            created_at: 1,
            git: true,
            branch: Some("main".into()),
            partial: false,
        }
    }

    #[test]
    fn a_large_project_is_projected_for_the_directory() {
        let full = project("p".repeat(2 * 1024 * 1024));
        let projected = preview(full.clone());
        assert!(projected.partial);
        assert!(projected.name.len() <= NAME_BYTES);
        assert!(serialized_len(&projected) <= PROJECT_WIRE_BYTES);
        assert_eq!(projected.id, full.id);
        assert_eq!(projected.path, full.path);

        let small = project("Workbench".into());
        assert_eq!(preview(small.clone()), small);
    }
}

impl Workspace {
    pub(super) async fn create_project(
        &self,
        path: &str,
        name: Option<String>,
    ) -> Result<Project, Error> {
        let name = validate_name(name)?;
        let canonical = directory(Path::new(path)).await?;
        let path = path_text(&canonical)?.to_owned();
        let name = name.unwrap_or_else(|| {
            canonical
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(&path)
                .to_owned()
        });
        let project = self
            .db
            .write(async move |tx| {
                let project = if let Some(mut project) = StoredProject::find(tx, &path).await? {
                    project.settings = edit(
                        project.settings,
                        ProjectSettingsPatch {
                            archived: Some(false),
                            ..ProjectSettingsPatch::default()
                        },
                    )?;
                    project.save(tx).await?;
                    project
                } else {
                    StoredProject::insert(tx, &path, &name).await?
                };
                Ok(project.path)
            })
            .await?;
        self.read_project(&project).await
    }

    pub(super) async fn update_project(
        &self,
        path: &str,
        name: Option<String>,
        mut changes: ProjectSettingsPatch,
    ) -> Result<(), Error> {
        let name = validate_name(name)?;
        if let Patch::Set(harness) = &changes.default_harness {
            self.harness(Some(harness))?;
        }
        if let Some(edit) = &mut changes.additional_directories {
            match edit {
                DirectoryEdit::Add(dir) => *dir = resolve_directory(path, dir).await?,
                DirectoryEdit::Replace(dirs) => {
                    for dir in &mut *dirs {
                        *dir = resolve_directory(path, dir).await?;
                    }
                    dirs.sort_unstable();
                    dirs.dedup();
                }
                DirectoryEdit::Remove(_) => {}
            }
        }
        let path = path.to_owned();
        self.db
            .write(async move |tx| {
                let mut project = StoredProject::require(tx, &path).await?;
                project.settings = edit(project.settings, changes)?;
                if let Some(name) = name {
                    project.name = name;
                }
                project.save(tx).await?;
                Ok(())
            })
            .await
    }

    pub(super) async fn remove_project(&self, project: &str) -> Result<(), Error> {
        let project = project.to_owned();
        self.db
            .write(async move |tx| {
                StoredProject::require(tx, &project).await?;
                sqlx::query("DELETE FROM projects WHERE path = ?1")
                    .bind(&project)
                    .execute(&mut **tx)
                    .await?;
                Ok(())
            })
            .await
    }
}

/// Resolves an added or replaced additional directory against the project
/// checkout. Removals use the stored text unchanged.
async fn resolve_directory(project: &str, additional: &str) -> Result<String, Error> {
    let candidate = Path::new(additional);
    let absolute = if candidate.starts_with("~") {
        candidate.to_owned()
    } else {
        Path::new(project).join(candidate)
    };
    let resolved = directory(&absolute).await?;
    Ok(path_text(&resolved)?.to_owned())
}
