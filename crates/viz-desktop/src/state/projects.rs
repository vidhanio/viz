//! View stack and server results for project workflows.

use viz_client::protocol::{FolderEntries, HarnessSessions, Project, ThreadId};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectView {
    Folders,
    Projects,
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
            Self::Folders => "Choose project folder",
            Self::Projects => "Projects",
            Self::Harnesses => "Import harness session",
            Self::Sessions { .. } => "Saved sessions",
            Self::Environments => "Switch environment",
        }
    }

    #[must_use]
    pub const fn placeholder(&self) -> &'static str {
        match self {
            Self::Folders => "Server directory path",
            Self::Projects | Self::Harnesses | Self::Sessions { .. } | Self::Environments => {
                "Filter…"
            }
        }
    }
}

#[derive(Debug, Clone)]
pub enum ProjectReply {
    Folders(FolderEntries),
    Sessions(HarnessSessions),
    Added(Project),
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
    Browse(String),
    SubmitFolder,
    Hidden,
    Activate(String),
    Import(viz_client::protocol::ImportSession),
    Open(ThreadId),
    MoreSessions,
    Switch(String),
}
