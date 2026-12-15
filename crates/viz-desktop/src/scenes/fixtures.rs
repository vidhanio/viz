//! Shared protocol fixtures and the one workspace seed for desktop scenes.

use viz_client::{
    SessionEvent,
    protocol::{
        AttachmentCapabilities, Body, ConfigOption, Entry, EntryData, EntryId, EntryPage,
        Environment, EnvironmentId, EnvironmentStatus, Exit, FileOperation, FileTarget,
        GitChangePaths, GitChanges, GitChangesFile, GitFileKind, GitLineStats, GitStatus, Harness,
        HarnessIcon, Hello, Lifecycle, LiveTurn, Location, OptionChoice, OptionControl,
        PROTOCOL_VERSION, Plan, PlanContent, PlanEntry, PlanPriority, PlanStatus, Project,
        ProjectId, Prompt, PromptCause, RunEnd, Segment, Snapshot, StopReason, ThreadId,
        ThreadSnapshot, ThreadState, ThreadStatus, ThreadSummary, ThreadWorktree, ToolCall,
        ToolCallStatus, ToolContent, ToolDiff, ToolPayload, TranscriptEntry, WatchGeneration,
        WorkspaceSnapshot,
    },
};

use crate::{
    app::Desktop,
    state::{SessionId, Transcript},
};

pub const THREAD: ThreadId = ThreadId::from_u128(11);
const PROJECT: &str = "/work/workbench";
const WORKTREE: &str = "/state/worktrees/workbench/viz-trim-export-whitespace";

/// Deterministic preview clock (`2025-11-28T08:00:00Z`).
pub(super) const NOW: i64 = 1_764_316_800_000;

/// Sidebar row: id, title, parent, project, status.
type Row = (
    u64,
    &'static str,
    Option<u64>,
    Option<&'static str>,
    ThreadStatus,
);

const ROWS: &[Row] = &[
    (
        21_u64,
        "Review line endings",
        Some(11_u64),
        Some(PROJECT),
        ThreadStatus::Idle,
    ),
    (
        20,
        "Compare exports",
        Some(11),
        Some(PROJECT),
        ThreadStatus::Working,
    ),
    (
        11,
        "Export markdown notes",
        None,
        Some(PROJECT),
        ThreadStatus::Idle,
    ),
    (
        10,
        "Trim export whitespace",
        None,
        Some(PROJECT),
        ThreadStatus::Idle,
    ),
    (
        9,
        "Audit error messages",
        None,
        Some(PROJECT),
        ThreadStatus::Idle,
    ),
    (
        7,
        "Organize reference links",
        None,
        Some("/work/field-notes"),
        ThreadStatus::Failed,
    ),
    (4, "Draft release notes", None, None, ThreadStatus::Idle),
];

/// Sidebar summaries covering drafts, working, unread, failed, and a child.
pub fn list() -> Vec<ThreadSummary> {
    ROWS.iter()
        .map(|&(id, title, parent, project, status)| ThreadSummary {
            id: ThreadId::from_u128(u128::from(id)),
            title: title.into(),
            parent: parent.map(|id: u64| ThreadId::from_u128(u128::from(id))),
            parent_environment: None,
            project: project.map(str::to_owned),
            worktree: (id == 10).then(|| ThreadWorktree {
                path: WORKTREE.into(),
                head: viz_client::protocol::CheckoutHead::Git {
                    branch: Some("viz/trim-export-whitespace".into()),
                },
            }),
            harness: if id == 20 { "codex" } else { "claude" }.into(),
            harness_name: if id == 20 { "Codex" } else { "Claude Code" }.into(),
            status,
            lifecycle: Lifecycle {
                unread: id == 9,
                ..Lifecycle::default()
            },
            awaiting_question: false,
            waiting_on: 0,
            last_input_at: None,
            updated_at: NOW - 120_000,
            model: (id == 20).then(|| "GPT-5.5".into()),
            thinking: parent.is_some().then(|| "high".into()),
        })
        .collect()
}
/// Empty page for a watched thread.
pub const fn empty_page() -> EntryPage {
    EntryPage {
        entries: Vec::new(),
        before: None,
        after: None,
    }
}

/// Current application state of the selected preview thread.
pub fn thread_state() -> ThreadState {
    ThreadState {
        status: ThreadStatus::Idle,
        harness: "claude".into(),
        project: Some(PROJECT.into()),
        worktree: None,
        cwd: PROJECT.into(),
        additional_directories: Vec::new(),
        options: Vec::new(),
        commands: Vec::new(),
        attachments: AttachmentCapabilities {
            images: true,
            audio: false,
        },
        can_fork: false,
        subagents: Vec::new(),
        background: Vec::new(),
        cancellable: Vec::new(),
        live: None,
        usage: None,
        requests: Vec::new(),
        requests_next: None,
        setup_failure: None,
    }
}

/// Seeds two projects, the sidebar list, and the selected thread.
pub fn seed_workspace(desktop: &mut Desktop) {
    let projects = [
        ("Workbench", PROJECT, true),
        ("Field notes", "/work/field-notes", false),
    ]
    .map(|(name, path, git)| Project {
        id: ProjectId::from_u128(if git { 1 } else { 2 }),
        name: name.into(),
        path: path.into(),
        head: if git {
            viz_client::protocol::CheckoutHead::Git {
                branch: Some("main".into()),
            }
        } else {
            viz_client::protocol::CheckoutHead::Directory
        },
    })
    .into_iter()
    .collect();
    connect(
        desktop,
        projects,
        list(),
        Some((
            THREAD,
            Box::new(ThreadSnapshot {
                page: empty_page(),
                state: thread_state(),
            }),
        )),
    );
}

/// Seeds the zero-project first-launch state.
pub fn seed_empty(desktop: &mut Desktop) {
    connect(desktop, Vec::new(), Vec::new(), None);
}

fn connect(
    desktop: &mut Desktop,
    projects: Vec<Project>,
    threads: Vec<ThreadSummary>,
    thread: Option<(ThreadId, Box<ThreadSnapshot>)>,
) {
    desktop.model.disclosure.tool_clock = NOW;
    desktop.handle_session_event(connected(SessionId(1), projects, threads, thread), None);
}

pub fn connected(
    session: SessionId,
    projects: Vec<Project>,
    threads: Vec<ThreadSummary>,
    thread: Option<(ThreadId, Box<ThreadSnapshot>)>,
) -> SessionEvent {
    SessionEvent::Connected {
        session,
        hello: Hello {
            protocol: PROTOCOL_VERSION,
            version: "preview".into(),
            environment: "local".into(),
            environment_id: EnvironmentId::from_u128(1),
            host: "preview".parse().expect("scene host"),
            harnesses: Vec::new(),
            bots: Vec::new(),
        },
        same_host: true,
        environments: Some(vec![Environment {
            id: "local".into(),
            url: None,
            status: EnvironmentStatus::Local,
        }]),
        harnesses: Vec::new(),
        workspace: Snapshot {
            stream: WatchGeneration(1),
            seq: 1,
            state: WorkspaceSnapshot {
                draft_summaries: Vec::new(),
                projects,
                threads,
                delegated: Vec::new(),
            },
        },
        thread: thread.map(|(thread, state)| viz_client::ConnectedThread {
            request: viz_client::WatchId::default(),
            thread,
            state,
        }),
    }
}

/// Builds a committed transcript from ordered entry data.
pub(super) fn transcript(entries: impl IntoIterator<Item = EntryData>) -> Transcript {
    Transcript::from_entries(&history(entries), None)
}

pub(super) fn history(entries: impl IntoIterator<Item = EntryData>) -> Vec<Entry> {
    (1_u64..)
        .zip(entries)
        .map(|(id, data)| Entry {
            reactions: Vec::new(),
            rev: 0,
            id: EntryId::from_u128(u128::from(id)),
            seq: id,
            full: None,
            data,
        })
        .collect()
}

/// A user prompt entry.
pub(super) fn prompt(text: &str) -> EntryData {
    EntryData::Prompt {
        prompt: Prompt::new(text),
        cause: PromptCause::User,
    }
}

fn segment(key: &str, text: &str) -> Segment {
    Segment {
        text: text.into(),
        message: key.into(),
        started_at: None,
        ended_at: None,
    }
}

/// An assistant prose entry.
pub(super) fn response(key: &str, text: &str) -> EntryData {
    entry(key, Body::Text(segment(key, text)))
}

/// One transcript entry wrapper.
pub(super) fn entry(key: &str, body: Body) -> EntryData {
    EntryData::Transcript(TranscriptEntry {
        key: key.into(),
        order: 0,
        body,
    })
}

/// A plan card entry from `(step, status)` pairs.
pub(super) fn plan(steps: &[(&str, PlanStatus)]) -> EntryData {
    entry(
        "plan",
        Body::Plan(Plan {
            id: None,
            at: None,
            content: PlanContent::Items {
                entries: steps
                    .iter()
                    .map(|(content, status)| PlanEntry {
                        content: (*content).into(),
                        priority: PlanPriority::Medium,
                        status: *status,
                    })
                    .collect(),
            },
        }),
    )
}

/// A tool call with defaults from [`ToolCall::new`].
pub(super) fn tool(
    id: &str,
    title: &str,
    payload: ToolPayload,
    status: ToolCallStatus,
) -> ToolCall {
    let mut tool = ToolCall::new(id.into());
    tool.title = title.into();
    tool.payload = payload;
    tool.status = status;
    tool
}

/// A tool call entry.
pub(super) fn tool_entry(tool: ToolCall) -> EntryData {
    let key = tool.id.clone();
    entry(&key, Body::Tool(Box::new(tool)))
}

/// A file target, optionally with a line range.
pub(super) fn target(path: &str, lines: Option<(u32, u32)>) -> FileTarget {
    FileTarget {
        path: path.into(),
        location: Location {
            line: lines.map(|(start, _)| start),
            end_line: lines.map(|(_, end)| end),
        },
    }
}

/// A completed run end entry.
pub(super) const fn run_end() -> EntryData {
    EntryData::Run(RunEnd {
        usage: None,
        stop_reason: Some(StopReason::EndTurn),
        error: None,
        failure: None,
        answer: None,
        checkpoint: None,
    })
}

/// An edit tool call carrying a file diff.
pub(super) fn diff_tool(id: &str, path: &str, old: &str, new: &str) -> ToolCall {
    let mut call = tool(
        id,
        "Edit",
        ToolPayload::Edit {
            operation: FileOperation::Edit,
            targets: vec![target(path, None)],
        },
        ToolCallStatus::Completed,
    );
    call.display_output = Some("Updated 1 file.".into());
    call.content = vec![ToolContent::Diff(ToolDiff::new(
        path.into(),
        Some(old.into()),
        new.into(),
    ))];
    call
}

/// A completed command call with exit code and output.
pub(super) fn command_tool(id: &str, command: &str, output: &str, code: i64) -> ToolCall {
    let mut call = tool(
        id,
        "Run tests",
        ToolPayload::Execute {
            command: Some(command.into()),
            timeout_ms: None,
        },
        ToolCallStatus::Completed,
    );
    call.display_output = Some(output.into());
    call.exit = Some(Exit {
        code: Some(code),
        signal: None,
    });
    call
}

/// A read call entry.
pub(super) fn read_tool(id: &str, path: &str) -> ToolCall {
    tool(
        id,
        "Read",
        ToolPayload::Read {
            targets: vec![target(path, None)],
        },
        ToolCallStatus::Completed,
    )
}

/// One harness descriptor.
pub(super) fn harness(
    id: &str,
    name: &str,
    default: bool,
    icon: HarnessIcon,
    options: Vec<ConfigOption>,
) -> Harness {
    Harness {
        id: id.into(),
        name: name.into(),
        default,
        icon,
        options,
        commands: Vec::new(),
        agent_info: None,
    }
}

/// A select option for harness or model pickers.
pub(super) fn select_option(
    id: &str,
    name: &str,
    category: &str,
    current: &str,
    choices: &[(&str, &str)],
) -> ConfigOption {
    ConfigOption {
        id: id.into(),
        name: name.into(),
        description: None,
        category: Some(category.into()),
        control: OptionControl::Select {
            value: current.into(),
            choices: choices
                .iter()
                .map(|(value, name)| OptionChoice {
                    value: (*value).into(),
                    name: (*name).into(),
                    description: None,
                    group: None,
                    thinking: None,
                })
                .collect(),
        },
    }
}

/// A model select option for the picker.
pub(super) fn model_option(current: &str, models: &[(&str, &str)]) -> ConfigOption {
    select_option("model", "Model", "model", current, models)
}

/// A representative dirty checkout for the source-control inspector.
pub(super) fn git_status() -> GitStatus {
    GitStatus {
        checkout: PROJECT.into(),
        branch: Some("viz/trim-export-whitespace".into()),
        changes: GitChanges {
            stats: GitLineStats {
                added: 18,
                removed: 6,
            },
            incomplete: false,
            staged: vec![GitChangesFile {
                paths: GitChangePaths::Moved {
                    old: "src/export.rs".into(),
                    new: "src/export/report.rs".into(),
                },
                kind: GitFileKind::Renamed,
                incomplete: false,
                stats: Some(GitLineStats {
                    added: 12,
                    removed: 4,
                }),
            }],
            unstaged: vec![
                GitChangesFile {
                    paths: GitChangePaths::Same("src/export/report.rs".into()),
                    kind: GitFileKind::Modified,
                    incomplete: false,
                    stats: Some(GitLineStats {
                        added: 6,
                        removed: 2,
                    }),
                },
                GitChangesFile {
                    paths: GitChangePaths::Added("docs/export-notes.md".into()),
                    kind: GitFileKind::Untracked,
                    incomplete: false,
                    stats: Some(GitLineStats {
                        added: 0,
                        removed: 0,
                    }),
                },
            ],
        },
    }
}

/// A running live turn with one command already started.
pub(super) fn live_turn(start: i64) -> LiveTurn {
    let mut command = tool(
        "run-live",
        "Run build",
        ToolPayload::Execute {
            command: Some("cargo clippy --workspace --all-targets".into()),
            timeout_ms: Some(60_000),
        },
        ToolCallStatus::InProgress,
    );
    command.started_at = Some(start + 2_000);
    command.display_output =
        Some("   Compiling viz-protocol v0.1.0\n   Compiling viz-client v0.1.0\n    Checking viz-desktop v0.1.0".into());
    LiveTurn {
        turn: EntryId::from_u128(1).to_string(),
        entries: vec![
            TranscriptEntry {
                key: "1:1".into(),
                order: 1,
                body: Body::Thought(segment(
                    "1:1",
                    "Checking the workspace while the export tests run.",
                )),
            },
            TranscriptEntry {
                key: "1:2".into(),
                order: 2,
                body: Body::Tool(Box::new(command)),
            },
            TranscriptEntry {
                key: "1:3".into(),
                order: 3,
                body: Body::Text(segment(
                    "1:3",
                    "Clippy is still checking the desktop crate.",
                )),
            },
        ],
    }
}
