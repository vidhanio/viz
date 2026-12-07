//! View stack and server results for project workflows.

use viz_client::protocol::{
    FolderEntries, HarnessSessions, Project, ProjectSettingsPatch, ThreadId,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Destination {
    Add,
    Additional(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Field {
    Name,
    Harness,
    Model,
    Options,
    Base,
    Prefix,
    Emoji,
}

impl Field {
    #[must_use]
    pub const fn label(&self) -> &'static str {
        match self {
            Self::Name => "Display name",
            Self::Harness => "Default harness ID",
            Self::Model => "Default model ID",
            Self::Options => "Default options (JSON)",
            Self::Base => "Default base branch",
            Self::Prefix => "Branch prefix",
            Self::Emoji => "Emoji",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectView {
    Folders(Destination),
    Projects,
    Settings(String),
    Edit {
        project: String,
        field: Field,
    },
    Icon(String),
    Color {
        project: String,
        glyph: String,
    },
    Remove(String),
    Harnesses,
    Sessions {
        harness: String,
        project: Option<String>,
    },
    Environments,
}

impl ProjectView {
    #[must_use]
    pub const fn title(&self) -> &'static str {
        match self {
            Self::Folders(Destination::Additional(_)) => "Choose additional directory",
            Self::Folders(Destination::Add) => "Choose project folder",
            Self::Projects => "Projects",
            Self::Settings(_) => "Project settings",
            Self::Edit { field, .. } => field.label(),
            Self::Icon(_) => "Choose project icon",
            Self::Color { .. } => "Choose icon color",
            Self::Remove(_) => "Remove project",
            Self::Harnesses => "Import harness session",
            Self::Sessions { .. } => "Saved sessions",
            Self::Environments => "Switch environment",
        }
    }

    #[must_use]
    pub const fn placeholder(&self) -> &'static str {
        match self {
            Self::Folders(_) => "Server directory path",
            Self::Edit { field, .. } => field.label(),
            Self::Projects
            | Self::Settings(_)
            | Self::Icon(_)
            | Self::Color { .. }
            | Self::Remove(_)
            | Self::Harnesses
            | Self::Sessions { .. }
            | Self::Environments => "Filter…",
        }
    }
}

#[derive(Debug, Clone)]
pub enum ProjectReply {
    Folders(FolderEntries),
    Sessions(HarnessSessions),
    Added(Project),
    Updated(Project),
    Removed,
    Imported(ThreadId),
}

#[derive(Debug, Clone, Copy, Default)]
pub enum PagePhase {
    #[default]
    Idle,
    Debouncing(f64),
    Request {
        ticket: super::Ticket,
        write: bool,
    },
}

#[derive(Debug, Clone)]
pub struct ProjectPage {
    pub view: ProjectView,
    pub query: String,
    pub data: Option<ProjectReply>,
    pub error: Option<String>,
    pub phase: PagePhase,
    pub show_hidden: bool,
    pub active: Option<usize>,
}

impl ProjectPage {
    #[must_use]
    pub const fn pending(&self) -> bool {
        matches!(
            self.phase,
            PagePhase::Debouncing(_) | PagePhase::Request { .. }
        )
    }

    #[must_use]
    pub const fn write_pending(&self) -> bool {
        matches!(self.phase, PagePhase::Request { write: true, .. })
    }

    #[must_use]
    pub const fn new(view: ProjectView, query: String) -> Self {
        Self {
            view,
            query,
            data: None,
            error: None,
            phase: PagePhase::Idle,
            show_hidden: false,
            active: None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ProjectPages {
    pub stack: Vec<ProjectPage>,
    pub revision: u64,
    pub request: Option<super::Ticket>,
    pub backwards: bool,
    pub clock: f64,
}

#[derive(Debug, Clone)]
pub enum ProjectAction {
    Push(ProjectView, String),
    PickFolder(Destination),
    Browse(String),
    SubmitFolder,
    Hidden,
    Submit,
    Save(String, Box<ProjectSettingsPatch>),
    Import(viz_client::protocol::ImportSession),
    Open(ThreadId),
    MoreSessions,
    Switch(String),
}
