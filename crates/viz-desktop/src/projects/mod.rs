//! Project workflows presented inside the command palette.

mod actions;
mod settings;
pub use actions::page;
use rune::{El, Icon, col, row, text};
use rune_kit::ButtonVariant;
use viz_client::protocol::{EnvironmentStatus, FolderIssue, ImportSession};

use crate::{
    app::Desktop,
    state::{
        Model,
        filter::FuzzyRanker,
        projects::{
            Destination, ProjectAction as Action, ProjectPage, ProjectReply, ProjectView as View,
        },
    },
    theme::{S4, S8, S16, Size, Theme},
    ui,
};

pub struct OptionRow {
    title: String,
    subtitle: Option<String>,
    section: Option<&'static str>,
    glyph: &'static Icon,
    action: Option<Action>,
    badges: Vec<&'static str>,
    color: Option<usize>,
    notice: bool,
}

impl OptionRow {
    fn new(title: impl Into<String>, glyph: &'static Icon, action: Action) -> Self {
        Self {
            title: title.into(),
            subtitle: None,
            section: None,
            glyph,
            action: Some(action),
            badges: Vec::new(),
            color: None,
            notice: false,
        }
    }

    const fn section(mut self, label: &'static str) -> Self {
        self.section = Some(label);
        self
    }

    pub const fn section_label(&self) -> Option<&'static str> {
        self.section
    }

    const fn color(mut self, color: usize) -> Self {
        self.color = Some(color);
        self
    }

    fn detail(mut self, value: impl Into<String>) -> Self {
        self.subtitle = Some(value.into());
        self
    }

    fn badges(mut self, tags: Vec<&'static str>) -> Self {
        self.badges = tags;
        self
    }

    fn disabled(mut self, disabled: bool) -> Self {
        if disabled {
            self.action = None;
        }
        self
    }

    pub fn action(&self) -> Option<Action> {
        self.action.clone()
    }

    pub fn build(self, index: usize, active: bool, theme: &Theme) -> El {
        let mut item = ui::list_row(option_key(index), self.title)
            .leading_icon(self.glyph)
            .focus_ring_for("palette-query")
            .highlighted(active)
            .disabled(self.action.is_none() && !self.notice);
        if let Some(color) = self.color {
            item = item.leading(ui::project_icon(
                "",
                Some(self.glyph),
                24.0,
                Some(color),
                theme,
            ));
        }
        if let Some(subtitle) = self.subtitle {
            item = item.subtitle(subtitle);
        }
        if !self.badges.is_empty() {
            item = item.trailing(
                row().gap(S4).children(
                    self.badges
                        .into_iter()
                        .map(|tag| rune_kit::Badge::new(tag).build(&theme.kit)),
                ),
            );
        }
        if let Some(action) = self.action {
            item = item.on_press_tx(move |desktop: &mut Desktop, tx| {
                desktop.project_action(action.clone(), tx);
            });
        }
        let item = item.build(theme).preserve_focus_on_press(true);
        if self.notice {
            item.role("status")
        } else {
            item
        }
    }
}

pub fn option_key(index: usize) -> String {
    format!("project-option-{index}")
}

const fn push(view: View) -> Action {
    Action::Push(view, String::new())
}

pub fn options(model: &Model, page: &ProjectPage) -> Vec<OptionRow> {
    let mut options = match &page.view {
        View::Folders(_) => folder_options(page),
        View::Projects => model
            .cache
            .projects()
            .map(|project| {
                OptionRow::new(
                    &project.name,
                    &ui::FOLDER,
                    push(View::Settings(project.path.clone())),
                )
                .detail(&project.path)
            })
            .collect(),
        View::Environments => model
            .connection
            .environments
            .iter()
            .map(|env| {
                OptionRow::new(&env.id, &ui::FOLDER_TREE, Action::Switch(env.id.clone()))
                    .detail(match env.status {
                        EnvironmentStatus::Local => "Local",
                        EnvironmentStatus::Reachable => "Connected peer",
                        EnvironmentStatus::Unreachable => "Offline",
                    })
                    .disabled(env.status == EnvironmentStatus::Unreachable)
            })
            .collect(),
        View::Harnesses => model
            .harnesses()
            .iter()
            .map(|harness| {
                OptionRow::new(
                    &harness.name,
                    ui::harness_icon(&harness.id),
                    push(View::Sessions {
                        harness: harness.id.clone(),
                        project: model.project().map(|project| project.path.clone()),
                    }),
                )
            })
            .collect(),
        View::Sessions { harness, project } => session_options(page, harness, project.as_deref()),
        View::Settings(project) => model
            .cache
            .project(project)
            .map_or_else(Vec::new, settings::options),
        View::Icon(project) => settings::icons(project),
        View::Color { project, glyph } => settings::colors(project, glyph),
        View::Edit { .. } | View::Remove(_) => Vec::new(),
    };
    if !matches!(page.view, View::Folders(_)) {
        options = rank(options, &page.query);
    }
    options
}

/// Filters `options` by `query`, best match first within each section.
///
/// Sections keep the order they first appear in. Ranking across sections
/// interleaved them, so a filtered Settings page drew the same section
/// header several times, once per run of rows.
fn rank(options: Vec<OptionRow>, query: &str) -> Vec<OptionRow> {
    let ranker = FuzzyRanker::new(query, false);
    let mut sections: Vec<Option<&'static str>> = Vec::new();
    let mut scored: Vec<_> = options
        .into_iter()
        .filter_map(|item| {
            let score = ranker.best(
                [Some(item.title.as_str()), item.subtitle.as_deref()]
                    .into_iter()
                    .flatten(),
            )?;
            let section = sections
                .iter()
                .position(|known| *known == item.section)
                .unwrap_or_else(|| {
                    sections.push(item.section);
                    sections.len() - 1
                });
            Some((section, score, item))
        })
        .collect();
    scored.sort_by_key(|(section, score, _)| (*section, std::cmp::Reverse(*score)));
    scored.into_iter().map(|(_, _, item)| item).collect()
}

fn folder_options(page: &ProjectPage) -> Vec<OptionRow> {
    let Some(ProjectReply::Folders(data)) = &page.data else {
        return Vec::new();
    };
    data.entries
        .iter()
        .map(|entry| {
            let item = OptionRow::new(&entry.name, &ui::FOLDER, Action::Browse(entry.path.clone()))
                .badges(folder_badges(entry.git, entry.project));
            if let Some(issue) = entry.issue {
                let mut item = item.detail(issue_label(issue)).disabled(true);
                item.notice = true;
                item
            } else {
                item
            }
        })
        .collect()
}

#[expect(
    clippy::fn_params_excessive_bools,
    reason = "git and project are independent folder facts, not one combined mode"
)]
fn folder_badges(git: bool, project: bool) -> Vec<&'static str> {
    [(git, "Git"), (project, "Project")]
        .into_iter()
        .filter_map(|(show, label)| show.then_some(label))
        .collect()
}

const fn issue_label(issue: FolderIssue) -> &'static str {
    match issue {
        FolderIssue::PermissionDenied => "Permission denied",
        FolderIssue::NotFound => "Folder does not exist",
        FolderIssue::NotDirectory => "Path is not a directory",
        FolderIssue::Unavailable => "Folder is unavailable",
    }
}

fn session_options(page: &ProjectPage, harness: &str, project: Option<&str>) -> Vec<OptionRow> {
    let Some(ProjectReply::Sessions(result)) = &page.data else {
        return Vec::new();
    };
    result
        .sessions
        .iter()
        .map(|session| {
            let action = session.thread.map_or_else(
                || {
                    Action::Import(ImportSession {
                        harness: harness.into(),
                        session: session.id.clone(),
                        project: project.map(str::to_owned),
                        title: session.title.clone(),
                    })
                },
                Action::Open,
            );
            let detail = session.updated_at.as_ref().map_or_else(
                || session.cwd.clone(),
                |time| format!("{}  ·  {time}", session.cwd),
            );
            OptionRow::new(
                session.title.as_deref().unwrap_or(&session.id),
                ui::harness_icon(harness),
                action,
            )
            .detail(detail)
            .badges(if session.thread.is_some() {
                vec!["Imported"]
            } else {
                Vec::new()
            })
        })
        .collect()
}

pub const fn submit(page: &ProjectPage) -> Option<(&'static str, Action, ButtonVariant)> {
    Some(match &page.view {
        View::Folders(destination) if matches!(&page.data, Some(ProjectReply::Folders(data)) if data.issue.is_none()) =>
        {
            let (label, variant) = match destination {
                Destination::Add if matches!(&page.data, Some(ProjectReply::Folders(data)) if data.project) => {
                    ("Open project", ButtonVariant::Outline)
                }
                Destination::Add => ("Add project", ButtonVariant::Submit),
                Destination::Additional(_) => ("Use folder", ButtonVariant::Submit),
            };
            (label, Action::SubmitFolder, variant)
        }
        View::Edit { .. } => ("Save", Action::Submit, ButtonVariant::Submit),
        View::Remove(_) => ("Remove project", Action::Submit, ButtonVariant::Danger),
        View::Folders(_)
        | View::Projects
        | View::Settings(_)
        | View::Icon(_)
        | View::Color { .. }
        | View::Harnesses
        | View::Sessions { .. }
        | View::Environments => return None,
    })
}

fn button(
    label: &str,
    variant: ButtonVariant,
    action: Action,
    disabled: bool,
    theme: &Theme,
) -> El {
    rune_kit::Button::new(label)
        .variant(variant)
        .control_size(Size::Compact.kit())
        .disabled(disabled)
        .on_press_tx(move |desktop: &mut Desktop, tx| {
            desktop.project_action(action.clone(), tx);
        })
        .build(&theme.overlay)
}

fn status(message: &str, theme: &Theme) -> El {
    text(message)
        .font(theme.small)
        .color(theme.muted)
        .wrap()
        .role("status")
}

pub fn context(desktop: &Desktop, page: &ProjectPage, count: usize, theme: &Theme) -> El {
    let mut body = col().gap(S8).px(S16);
    if let Some(error) = &page.error {
        body = body.child(
            text(error)
                .key("error")
                .font(theme.small)
                .color(theme.danger)
                .wrap()
                .role("alert"),
        );
    }
    // Keyed so the view's own content below keeps its identity while the
    // error and pending lines come and go.
    if page.pending() {
        body = body.child(status("Working…", theme).key("pending"));
    }
    match (&page.view, &page.data) {
        (View::Folders(_), Some(ProjectReply::Folders(data))) => {
            body = folders_context(body, data, page, count, theme);
        }
        (View::Settings(project) | View::Icon(project), _) => {
            if let Some(project) = desktop.model.cache.project(project) {
                body = body.child(settings::preview(project, theme));
            }
        }
        (View::Remove(project), _) => {
            body = body.child(status(
                &format!("Remove {project} from viz? The folder remains on disk."),
                theme,
            ));
        }
        (View::Sessions { .. }, Some(ProjectReply::Sessions(result))) if !result.supported => {
            body = body.child(status("This harness cannot list saved sessions.", theme));
        }
        (View::Sessions { .. }, Some(ProjectReply::Sessions(result)))
            if result.sessions.is_empty() =>
        {
            body = body.child(status("No saved sessions", theme));
        }
        (
            View::Edit {
                field: crate::state::projects::Field::Options,
                ..
            },
            _,
        ) => {
            body = body.child(status(
                concat!(
                    "Use a JSON object with option IDs and string or boolean values. ",
                    "Clear the field to use harness defaults."
                ),
                theme,
            ));
        }
        _ => {}
    }
    body
}

fn folders_context(
    mut body: El,
    data: &viz_client::protocol::FolderEntries,
    page: &ProjectPage,
    count: usize,
    theme: &Theme,
) -> El {
    let mut location = row().gap(S8).center_y().child(
        text(&data.path)
            .font(theme.mono_small)
            .color(theme.muted)
            .truncate()
            .grow(1.0)
            .min_w(0.0),
    );
    for tag in folder_badges(data.git, data.project) {
        location = location.child(rune_kit::Badge::new(tag).build(&theme.kit));
    }
    body = body.child(location);
    let mut tools = row().gap(S4);
    for (label, path) in [("Home", &data.home), ("Up", &data.parent)] {
        if let Some(path) = path {
            tools = tools.child(button(
                label,
                ButtonVariant::Outline,
                Action::Browse(path.clone()),
                page.pending(),
                theme,
            ));
        }
    }
    tools = tools.child(button(
        if page.show_hidden {
            "Hide hidden"
        } else {
            "Show hidden"
        },
        ButtonVariant::Outline,
        Action::Hidden,
        page.pending(),
        theme,
    ));
    body = body.child(tools);
    if let Some(issue) = data.issue {
        body = body.child(status(issue_label(issue), theme));
    } else if count == 0 {
        body = body.child(status("No matching directories", theme));
    }
    body
}

pub fn footer(page: &ProjectPage, theme: &Theme) -> Option<El> {
    if let Some((label, action, variant)) = submit(page) {
        return Some(button(label, variant, action, page.pending(), theme));
    }
    if matches!(&page.data, Some(ProjectReply::Sessions(result)) if result.next.is_some()) {
        return Some(button(
            "Load more",
            ButtonVariant::Outline,
            Action::MoreSessions,
            page.pending(),
            theme,
        ));
    }
    None
}
