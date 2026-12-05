//! Bounded project records for directory baselines and journal pages.
//!
//! A project name and its settings are user-provided strings. The directory
//! carries a projection so one large project cannot make a workspace baseline
//! or replay page exceed the transport frame. Directory edits patch one path
//! at a time, so a projection never replaces the full settings list.

use viz_protocol::{OptionValue, Project, ProjectIcon, ProjectSettings};

use super::store::serialized_len;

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
