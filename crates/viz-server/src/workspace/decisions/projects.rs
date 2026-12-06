//! Pure project editing and launch preferences.

use viz_protocol::{
    DirectoryEdit, LaunchThread, Patch, ProjectIcon, ProjectSettings, ProjectSettingsPatch,
};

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
pub(crate) fn launch_defaults(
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
