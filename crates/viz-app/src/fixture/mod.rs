//! Deterministic, realistic multi-environment fixture builders for frontend
//! scenes and tests.
//!
//! Every identifier, timestamp, path, and transcript line is fixed so
//! `insta` snapshots and Rune headless scenes are reproducible across runs.

use std::{collections::BTreeMap, path::PathBuf, time::Duration};

use viz_client::{
    ConnectionStatus, Endpoint, EnvId, EnvState, FleetState, SocketPath, ThreadKey, ThreadView,
    Workspace,
};
use viz_protocol::{
    AttachmentRef, BotInfo, EntryId, HarnessCapabilities, HarnessInfo, HarnessOption,
    HarnessPresence, HarnessProbeState, Hello, Knowledge, OptionCategory, OptionChoice, OptionKind,
    OptionValue, PROTOCOL_VERSION, RequestId, SlashCommand, SubscriptionId, SubscriptionProvider,
    SubscriptionUsage, ThreadId, ThreadRef, ThreadSettings, ThreadStatus, ThreadSummary, Timer,
    TimerId, TurnId, UsageStatus, UsageWindow, UsageWindowKind, WorkspaceSnapshot,
};

mod transcript;

use transcript::{active_view_data, simple_view};

use crate::{context::ThreadContext, tabs::Tabs, timeline::TimelineModel, tree::WorkspaceTree};

pub(super) const BASE_TIME: i64 = 1_700_000_000_000;

/// Deterministic multi-cloud fixture bundle.
#[derive(Debug, Clone)]
pub struct Fixture {
    pub fleet: FleetState,
    pub timers: Vec<Timer>,
    pub local_env: EnvId,
    pub studio_env: EnvId,
    pub active_key: ThreadKey,
    pub studio_child_key: ThreadKey,
}

impl Fixture {
    /// Connected fixture with local and studio environments.
    #[must_use]
    pub fn new() -> Self {
        Self::build(false)
    }

    /// Fixture whose studio peer is reconnecting/offline while local stays
    /// connected.
    #[must_use]
    pub fn offline() -> Self {
        Self::build(true)
    }

    /// Loaded active thread view.
    ///
    /// # Panics
    /// Never for a fixture built by [`Fixture::new`] or [`Fixture::offline`],
    /// which always loads the active transcript.
    #[must_use]
    pub fn active_view(&self) -> &ThreadView {
        self.fleet
            .thread(&self.active_key)
            .expect("fixture active thread view is loaded")
    }

    /// Sidebar tree of the fixture fleet.
    #[must_use]
    pub fn tree(&self) -> WorkspaceTree {
        WorkspaceTree::from_fleet(&self.fleet)
    }

    /// Context panel for the active thread.
    #[must_use]
    pub fn context(&self) -> Option<ThreadContext> {
        ThreadContext::project(&self.fleet, &self.active_key, &self.timers)
    }

    /// Timeline model for the active thread.
    #[must_use]
    pub fn timeline(&self) -> TimelineModel {
        TimelineModel::from_view(self.active_view())
    }

    /// Tabs with the active local thread and the studio child open.
    #[must_use]
    pub fn tabs(&self) -> Tabs {
        let mut tabs = Tabs::new();
        let _new = tabs.open_or_focus(&self.active_key);
        let _new = tabs.open_or_focus(&self.studio_child_key);
        tabs
    }

    fn build(offline_studio: bool) -> Self {
        let local_env = EnvId::local();
        let studio_env = EnvId::parse("studio").expect("valid studio environment");
        let local_workspace = local_workspace_data();
        let studio_workspace = studio_workspace_data(&local_env);
        let local_status = connected_status("local", "fixture-local");
        let studio_status = if offline_studio {
            ConnectionStatus::Reconnecting {
                error: "studio peer unreachable".into(),
                retry_in: Some(Duration::from_secs(5)),
            }
        } else {
            connected_status("studio", "fixture-studio")
        };
        let envs = vec![
            EnvState {
                id: local_env.clone(),
                endpoint: socket_endpoint("local"),
                local: true,
                status: local_status,
                workspace_rev: local_workspace.workspace_rev(),
                workspace: local_workspace,
                canonical_environment: Some("local".into()),
            },
            EnvState {
                id: studio_env.clone(),
                endpoint: socket_endpoint("studio"),
                local: false,
                status: studio_status,
                workspace_rev: studio_workspace.workspace_rev(),
                workspace: studio_workspace,
                canonical_environment: Some("studio".into()),
            },
        ];
        let fleet = FleetState {
            envs,
            default_env: local_env.clone(),
            fleet_rev: 1,
        };
        let active_key = ThreadKey::new(local_env.clone(), thread_id(1));
        let studio_child_key = ThreadKey::new(studio_env.clone(), thread_id(4));
        Self {
            fleet,
            timers: timers_data(),
            local_env,
            studio_env,
            active_key,
            studio_child_key,
        }
    }
}

impl Default for Fixture {
    fn default() -> Self {
        Self::new()
    }
}

/// Fleet fixture with local and connected studio environments.
#[must_use]
pub fn fleet() -> FleetState {
    Fixture::new().fleet
}

/// Fleet fixture with the studio peer offline/reconnecting.
#[must_use]
pub fn offline_fleet() -> FleetState {
    Fixture::offline().fleet
}

/// Local workspace with snapshot threads and rich loaded views.
#[must_use]
pub fn local_workspace() -> Workspace {
    local_workspace_data()
}

/// Studio workspace with a local root thread and a cross-env child.
#[must_use]
pub fn studio_workspace() -> Workspace {
    studio_workspace_data(&EnvId::local())
}

/// Rich active thread view with transcript, plan, tools, streaming overlay,
/// and pending form.
#[must_use]
pub fn active_thread_view() -> ThreadView {
    active_view_data()
}

/// Bot timers in unsorted order (earliest due first in the fixture).
#[must_use]
pub fn timers() -> Vec<Timer> {
    timers_data()
}

pub(super) fn thread_id(number: u64) -> ThreadId {
    ThreadId::parse(&format!("thr_01900000-0000-7000-8000-{number:012}"))
        .expect("valid fixture thread id")
}

pub(super) fn turn_id(number: u64) -> TurnId {
    TurnId::parse(&format!("trn_01900000-0000-7000-8000-{number:012}"))
        .expect("valid fixture turn id")
}

pub(super) fn entry_id(number: u64) -> EntryId {
    EntryId::parse(&format!("ent_01900000-0000-7000-8000-{number:012}"))
        .expect("valid fixture entry id")
}

pub(super) fn request_id(number: u64) -> RequestId {
    RequestId::parse(&format!("req_01900000-0000-7000-8000-{number:012}"))
        .expect("valid fixture request id")
}

fn timer_id(number: u64) -> TimerId {
    TimerId::parse(&format!("tmr_01900000-0000-7000-8000-{number:012}"))
        .expect("valid fixture timer id")
}

pub(super) fn subscription_id(number: u64) -> SubscriptionId {
    SubscriptionId::parse(&format!("sub_01900000-0000-7000-8000-{number:012}"))
        .expect("valid fixture subscription id")
}

fn socket_endpoint(name: &str) -> Endpoint {
    Endpoint::Unix(
        SocketPath::new(PathBuf::from(format!("/tmp/viz-fixture-{name}.sock")))
            .expect("valid fixture socket path"),
    )
}

fn connected_status(environment: &str, instance: &str) -> ConnectionStatus {
    ConnectionStatus::Connected {
        hello: Hello {
            protocol_version: PROTOCOL_VERSION,
            environment: environment.into(),
            version: "0.1.0".into(),
            server_instance_id: instance.into(),
        },
    }
}

fn option_choice(value: &str, name: &str) -> OptionChoice {
    OptionChoice {
        value: value.into(),
        name: name.into(),
        description: None,
        group: None,
    }
}

fn described_choice(value: &str, name: &str, description: &str) -> OptionChoice {
    OptionChoice {
        value: value.into(),
        name: name.into(),
        description: Some(description.into()),
        group: None,
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "the fixture harness catalog is one readable literal"
)]
pub(super) fn harnesses() -> Vec<HarnessInfo> {
    let claude_models = vec![
        described_choice(
            "claude-opus-4",
            "Claude Opus 4",
            "Deep reasoning for complex refactors",
        ),
        described_choice(
            "claude-sonnet-4",
            "Claude Sonnet 4",
            "Fast everyday coding model",
        ),
    ];
    let thinking_choices = vec![
        option_choice("high", "High"),
        option_choice("medium", "Medium"),
        option_choice("low", "Low"),
    ];
    vec![
        HarnessInfo {
            id: "claude".into(),
            name: "Claude Code".into(),
            default: true,
            options: vec![
                HarnessOption {
                    id: "model".into(),
                    name: "Model".into(),
                    description: None,
                    category: Some(OptionCategory::Model),
                    kind: OptionKind::Select {
                        value: "claude-opus-4".into(),
                        choices: claude_models,
                    },
                },
                HarnessOption {
                    id: "thinking".into(),
                    name: "Thinking".into(),
                    description: Some("Reasoning effort".into()),
                    category: Some(OptionCategory::ThoughtLevel),
                    kind: OptionKind::Select {
                        value: "high".into(),
                        choices: thinking_choices.clone(),
                    },
                },
            ],
            commands: vec![
                SlashCommand {
                    name: "compact".into(),
                    description: Some("Compact conversation context".into()),
                },
                SlashCommand {
                    name: "plan".into(),
                    description: Some("Draft an execution plan".into()),
                },
            ],
            probe_state: HarnessProbeState::Ready,
            capabilities: HarnessCapabilities {
                load_session: true,
                delete_session: true,
                images: true,
                active_steer: true,
            },
            model_thinking: BTreeMap::from([
                (
                    "claude-opus-4".into(),
                    Knowledge::Known(thinking_choices.clone()),
                ),
                ("claude-sonnet-4".into(), Knowledge::Known(thinking_choices)),
            ]),
        },
        HarnessInfo {
            id: "codex".into(),
            name: "Codex".into(),
            default: false,
            options: vec![HarnessOption {
                id: "model".into(),
                name: "Model".into(),
                description: None,
                category: Some(OptionCategory::Model),
                kind: OptionKind::Select {
                    value: "gpt-6.3-astra".into(),
                    choices: vec![described_choice(
                        "gpt-6.3-astra",
                        "GPT-6.3 Astra",
                        "Balanced flagship model",
                    )],
                },
            }],
            commands: vec![SlashCommand {
                name: "review".into(),
                description: Some("Review the working tree".into()),
            }],
            probe_state: HarnessProbeState::Probing,
            capabilities: HarnessCapabilities::default(),
            model_thinking: BTreeMap::from([("gpt-6.3-astra".into(), Knowledge::Unknown)]),
        },
        HarnessInfo {
            id: "opencode".into(),
            name: "OpenCode".into(),
            default: false,
            options: vec![],
            commands: vec![],
            probe_state: HarnessProbeState::Stale {
                message: "probe timed out".into(),
            },
            capabilities: HarnessCapabilities::default(),
            model_thinking: BTreeMap::from([("opencode-go".into(), Knowledge::Unsupported)]),
        },
        HarnessInfo {
            id: "dsh".into(),
            name: "DeepSeek Harness".into(),
            default: false,
            options: vec![],
            commands: vec![],
            probe_state: HarnessProbeState::Unavailable {
                message: "binary not installed".into(),
            },
            capabilities: HarnessCapabilities::default(),
            model_thinking: BTreeMap::new(),
        },
    ]
}

#[expect(
    clippy::too_many_arguments,
    reason = "fixture summaries spell out their fixed metadata fields"
)]
fn base_summary(
    id: ThreadId,
    title: &str,
    repo: &str,
    harness: &str,
    status: ThreadStatus,
    updated_at: i64,
) -> ThreadSummary {
    ThreadSummary {
        id,
        title: title.into(),
        repo: repo.into(),
        cwd: repo.into(),
        worktree: None,
        harness: Some(harness.into()),
        settings: ThreadSettings {
            model: None,
            thinking: None,
            options: BTreeMap::new(),
        },
        parent: None,
        bot: None,
        archived: false,
        unread: false,
        status,
        updated_at,
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "the fixture thread list is one readable literal"
)]
pub(super) fn thread_summaries() -> Vec<ThreadSummary> {
    let active_id = thread_id(1);
    let child_id = thread_id(2);
    let grandchild_id = thread_id(3);
    let codex_id = thread_id(5);
    let idle_id = thread_id(6);
    let bot_id = thread_id(7);
    let archived_id = thread_id(8);

    let mut active = base_summary(
        active_id.clone(),
        "Refactor session resolver",
        "/home/viz/work/viz",
        "claude",
        ThreadStatus::WaitingQuestion,
        BASE_TIME + 500,
    );
    active.worktree =
        Some("/home/viz/.local/state/viz/worktrees/viz/refactor-session-resolver".into());
    active.settings = ThreadSettings {
        model: Some("claude-opus-4".into()),
        thinking: Some("high".into()),
        options: BTreeMap::from([("mode".into(), OptionValue::Select("code".into()))]),
    };

    let mut child = base_summary(
        child_id,
        "Extract parser state machine",
        "/home/viz/work/viz",
        "claude",
        ThreadStatus::Idle,
        BASE_TIME + 400,
    );
    child.parent = Some(ThreadRef {
        env: "local".into(),
        thread_id: active_id,
    });

    let mut grandchild = base_summary(
        grandchild_id,
        "Write parser tests",
        "/home/viz/work/viz",
        "claude",
        ThreadStatus::Idle,
        BASE_TIME + 350,
    );
    grandchild.parent = Some(ThreadRef {
        env: "local".into(),
        thread_id: thread_id(2),
    });

    let mut codex = base_summary(
        codex_id,
        "Fix flaky steering test",
        "/home/viz/work/viz",
        "codex",
        ThreadStatus::Working,
        BASE_TIME + 300,
    );
    codex.settings.model = Some("gpt-6.3-astra".into());

    let mut idle = base_summary(
        idle_id,
        "Document context panel",
        "/home/viz/work/notes",
        "claude",
        ThreadStatus::Idle,
        BASE_TIME + 100,
    );
    idle.unread = true;

    let mut bot = base_summary(
        bot_id,
        "Maya",
        "/home/viz/.local/state/viz/bots/maya",
        "claude",
        ThreadStatus::Idle,
        BASE_TIME + 50,
    );
    bot.bot = Some("maya".into());
    bot.unread = true;

    let mut archived = base_summary(
        archived_id,
        "Old experiment",
        "/home/viz/work/scratch",
        "claude",
        ThreadStatus::Idle,
        BASE_TIME + 10,
    );
    archived.archived = true;

    vec![active, child, grandchild, codex, idle, bot, archived]
}

fn local_snapshot() -> WorkspaceSnapshot {
    WorkspaceSnapshot {
        threads: thread_summaries(),
        pinned_repos: vec!["/home/viz/work/viz".into(), "/home/viz/work/rune".into()],
        harnesses: harnesses(),
        bots: vec![BotInfo {
            handle: "maya".into(),
            name: "Maya".into(),
            home_thread: thread_id(7),
            avatar: None,
            discord_connected: true,
        }],
        subscriptions: vec![
            SubscriptionUsage {
                provider: SubscriptionProvider::Claude,
                plan: Some("Max".into()),
                status: UsageStatus::Available,
                windows: vec![
                    UsageWindow {
                        kind: UsageWindowKind::Session,
                        label: "5h".into(),
                        used_percent: 42.0,
                        window_mins: Some(300),
                        resets_at: Some(BASE_TIME + 3_600_000),
                    },
                    UsageWindow {
                        kind: UsageWindowKind::Weekly,
                        label: "weekly".into(),
                        used_percent: 18.5,
                        window_mins: Some(10_080),
                        resets_at: Some(BASE_TIME + 86_400_000),
                    },
                ],
                checked_at: Some(BASE_TIME),
            },
            SubscriptionUsage {
                provider: SubscriptionProvider::OpenAi,
                plan: Some("Plus".into()),
                status: UsageStatus::Stale {
                    message: "probe timed out".into(),
                },
                windows: vec![UsageWindow {
                    kind: UsageWindowKind::Weekly,
                    label: "weekly".into(),
                    used_percent: 63.0,
                    window_mins: Some(10_080),
                    resets_at: None,
                }],
                checked_at: Some(BASE_TIME - 600_000),
            },
        ],
    }
}

fn local_workspace_data() -> Workspace {
    let snapshot = local_snapshot();
    let mut workspace = Workspace::from_snapshot(snapshot);
    let summaries: BTreeMap<ThreadId, ThreadSummary> = thread_summaries()
        .into_iter()
        .map(|summary| (summary.id.clone(), summary))
        .collect();
    workspace.insert_view(thread_id(1), active_view_data());
    for (number, presence) in [
        (2_u64, HarnessPresence::Closed),
        (3, HarnessPresence::Closed),
        (5, HarnessPresence::Opening),
        (6, HarnessPresence::Closed),
        (7, HarnessPresence::Closed),
        (8, HarnessPresence::Closed),
    ] {
        let id = thread_id(number);
        let summary = summaries
            .get(&id)
            .cloned()
            .expect("fixture thread summary exists");
        workspace.insert_view(
            id,
            simple_view(100 + number, &summary, presence, vec![], vec![], None, None),
        );
    }
    workspace
}

fn studio_workspace_data(local_env: &EnvId) -> Workspace {
    let active_id = thread_id(1);
    let studio_child_id = thread_id(4);
    let studio_root_id = thread_id(9);
    let mut child = base_summary(
        studio_child_id.clone(),
        "Peer review resolver",
        "/srv/studio/infra",
        "opencode",
        ThreadStatus::Working,
        BASE_TIME + 450,
    );
    child.parent = Some(ThreadRef {
        env: local_env.as_str().into(),
        thread_id: active_id,
    });
    let root = base_summary(
        studio_root_id.clone(),
        "Studio deployment",
        "/srv/studio/infra",
        "opencode",
        ThreadStatus::Idle,
        BASE_TIME + 200,
    );
    let snapshot = WorkspaceSnapshot {
        threads: vec![child.clone(), root.clone()],
        pinned_repos: vec!["/srv/studio/infra".into()],
        harnesses: harnesses(),
        bots: Vec::new(),
        subscriptions: Vec::new(),
    };
    let mut workspace = Workspace::from_snapshot(snapshot);
    workspace.insert_view(
        studio_child_id,
        simple_view(
            200,
            &child,
            HarnessPresence::Opening,
            vec![],
            vec![],
            None,
            None,
        ),
    );
    workspace.insert_view(
        studio_root_id,
        simple_view(
            201,
            &root,
            HarnessPresence::Closed,
            vec![],
            vec![],
            None,
            None,
        ),
    );
    workspace
}

fn timers_data() -> Vec<Timer> {
    vec![
        Timer {
            id: timer_id(2),
            bot: "maya".into(),
            due_at: BASE_TIME + 7_200_000,
            recurrence: Some("0 9 * * *".into()),
            prompt: "Review the overnight inbox".into(),
            reply_to: None,
        },
        Timer {
            id: timer_id(1),
            bot: "maya".into(),
            due_at: BASE_TIME + 3_600_000,
            recurrence: None,
            prompt: "Check the deployment".into(),
            reply_to: Some("123456789".into()),
        },
    ]
}

/// Deterministic active thread key on the local environment.
#[must_use]
pub fn active_key() -> ThreadKey {
    ThreadKey::new(EnvId::local(), thread_id(1))
}

/// Deterministic cross-environment studio child key.
///
/// # Panics
/// Never: the fixed fixture environment name is valid.
#[must_use]
pub fn studio_child_key() -> ThreadKey {
    ThreadKey::new(
        EnvId::parse("studio").expect("valid studio environment"),
        thread_id(4),
    )
}

/// Deterministic studio environment id.
///
/// # Panics
/// Never: the fixed fixture environment name is valid.
#[must_use]
pub fn studio_env() -> EnvId {
    EnvId::parse("studio").expect("valid studio environment")
}

/// Deterministic attachment reference used by fixture builders that extend
/// the active prompt.
#[must_use]
pub fn sample_attachment() -> AttachmentRef {
    AttachmentRef {
        digest: "blake3-fixture-attachment".into(),
        name: "resolver-notes.txt".into(),
        mime: "text/plain".into(),
        size: 128,
    }
}
