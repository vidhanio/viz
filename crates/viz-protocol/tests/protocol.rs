//! Integration tests for prefixed IDs and JSON wire round-trips.

use std::collections::BTreeMap;

use proptest::prelude::*;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::json;
use uuid::Uuid;
use viz_protocol::{
    AttachmentData, AttachmentInput, AttachmentRef, BotInfo, ChildSummary, DeltaKind, Entry,
    EntryCursor, EntryData, EntryId, EntryPage, ErrorCode, Event, FileContent, FileEntry,
    FileEntryKind, GitBranch, GitTarget, GitWorktree, HarnessCapabilities, HarnessInfo,
    HarnessOption, HarnessPresence, HarnessProbeState, Hello, IdError, Knowledge, NoticeLevel,
    OptionCategory, OptionChoice, OptionKind, OptionValue, PROTOCOL_VERSION, Patch, Prompt,
    Question, QuestionAnswer, QuestionField, QuestionFieldKind, QuestionOption, Refusal, Request,
    RequestId, Response, RpcError, SearchHit, SendOutcome, SlashCommand, StreamOverlay,
    SubscriptionId, SubscriptionProvider, SubscriptionUsage, ThreadBaseline, ThreadDeleted,
    ThreadDetail, ThreadEvent, ThreadId, ThreadLiveState, ThreadRef, ThreadSettings, ThreadStatus,
    ThreadSummary, Timer, TimerId, ToolCall, ToolDiff, ToolKind, ToolStatus, TurnId, TurnOrigin,
    TurnOutcome, TurnStatus, TurnSummary, Usage, UsageStatus, UsageWindow, UsageWindowKind,
    WaitOutcome, WireMessage, WorkspaceSnapshot, WorktreeMode, methods,
};

const fn message_method(message: &WireMessage) -> &'static str {
    match message {
        WireMessage::Request { request, .. } => request.method(),
        WireMessage::Response { .. } | WireMessage::Event { .. } => "",
    }
}

fn assert_json_roundtrip<T>(value: &T)
where
    T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let encoded = serde_json::to_string(value).expect("serialize to JSON");
    let decoded: T = serde_json::from_str(&encoded).expect("deserialize from JSON");
    assert_eq!(&decoded, value, "round-trip mismatch for JSON: {encoded}");
}

fn sample_question() -> Question {
    Question::Form {
        id: RequestId::from_uuid(Uuid::from_u128(10)),
        message: "Approve deployment?".into(),
        fields: vec![
            QuestionField {
                id: "reason".into(),
                label: "Reason".into(),
                description: Some("Optional audit note".into()),
                kind: QuestionFieldKind::Text {
                    default: Some("routine".into()),
                },
                required: false,
            },
            QuestionField {
                id: "env".into(),
                label: "Environment".into(),
                description: None,
                kind: QuestionFieldKind::Select {
                    options: vec![
                        QuestionOption {
                            id: "staging".into(),
                            label: "Staging".into(),
                        },
                        QuestionOption {
                            id: "prod".into(),
                            label: "Production".into(),
                        },
                    ],
                    default: Some("staging".into()),
                },
                required: true,
            },
            QuestionField {
                id: "confirm".into(),
                label: "Confirm".into(),
                description: None,
                kind: QuestionFieldKind::Boolean {
                    default: Some(false),
                },
                required: true,
            },
        ],
    }
}

fn sample_harness() -> HarnessInfo {
    HarnessInfo {
        id: "claude".into(),
        name: "Claude Code".into(),
        default: true,
        options: vec![
            HarnessOption {
                id: "model".into(),
                name: "Model".into(),
                description: Some("Primary model".into()),
                category: Some(OptionCategory::Model),
                kind: OptionKind::Select {
                    value: "opus".into(),
                    choices: vec![OptionChoice {
                        value: "opus".into(),
                        name: "Opus".into(),
                        description: Some("Deep reasoning".into()),
                        group: Some("Flagship".into()),
                    }],
                },
            },
            HarnessOption {
                id: "fast".into(),
                name: "Fast mode".into(),
                description: None,
                category: Some(OptionCategory::Other("speed".into())),
                kind: OptionKind::Boolean { value: false },
            },
        ],
        commands: vec![SlashCommand {
            name: "compact".into(),
            description: Some("Compact conversation context".into()),
        }],
        probe_state: HarnessProbeState::Ready,
        capabilities: HarnessCapabilities {
            load_session: true,
            images: true,
            ..HarnessCapabilities::default()
        },
        model_thinking: BTreeMap::from([(
            "opus".into(),
            Knowledge::Known(vec![OptionChoice {
                value: "high".into(),
                name: "High".into(),
                description: None,
                group: None,
            }]),
        )]),
    }
}

fn sample_subscription() -> SubscriptionUsage {
    SubscriptionUsage {
        provider: SubscriptionProvider::Claude,
        plan: Some("max".into()),
        status: UsageStatus::Stale {
            message: "HTTP 429".into(),
        },
        windows: vec![
            UsageWindow {
                kind: UsageWindowKind::Session,
                label: "5h".into(),
                used_percent: 42.5,
                window_mins: Some(300),
                resets_at: Some(1_700_000_000_000),
            },
            UsageWindow {
                kind: UsageWindowKind::Weekly,
                label: "weekly".into(),
                used_percent: 12.0,
                window_mins: Some(10_080),
                resets_at: None,
            },
        ],
        checked_at: Some(1_700_000_000_000),
    }
}

fn sample_thread_summary() -> ThreadSummary {
    ThreadSummary {
        id: ThreadId::from_uuid(Uuid::from_u128(1)),
        title: "Refactor protocol".into(),
        repo: "/home/dev/viz".into(),
        cwd: "/home/dev/viz".into(),
        worktree: Some("/state/worktrees/viz/wave-1a".into()),
        harness: Some("claude".into()),
        settings: ThreadSettings {
            model: Some("opus".into()),
            thinking: Some("high".into()),
            options: BTreeMap::from([("fast".into(), OptionValue::Boolean(true))]),
        },
        parent: Some(ThreadRef {
            env: "local".into(),
            thread_id: ThreadId::from_uuid(Uuid::from_u128(2)),
        }),
        bot: None,
        archived: false,
        unread: true,
        status: ThreadStatus::Working,
        updated_at: 1_700_000_000_000,
    }
}

fn sample_turn_summary() -> TurnSummary {
    TurnSummary {
        id: TurnId::from_uuid(Uuid::from_u128(3)),
        thread_id: ThreadId::from_uuid(Uuid::from_u128(1)),
        seq: 7,
        status: TurnStatus::Completed,
        prompt: Prompt {
            text: "Simplify wire types".into(),
            attachments: vec![AttachmentRef {
                digest: "sha256:abc".into(),
                name: "spec.md".into(),
                mime: "text/markdown".into(),
                size: 128,
            }],
        },
        origin: TurnOrigin::User,
        error: None,
        usage: Some(Usage {
            context_used: Some(12_000),
            context_size: Some(200_000),
            input_tokens: Some(4_000),
            output_tokens: Some(1_500),
            cached_read_tokens: Some(3_000),
            cost_usd: Some(0.125),
        }),
        created_at: 1_700_000_000_000,
        ended_at: Some(1_700_000_005_000),
    }
}

fn sample_running_turn() -> TurnSummary {
    let mut turn = sample_turn_summary();
    turn.id = TurnId::from_uuid(Uuid::from_u128(8));
    turn.status = TurnStatus::Running;
    turn.ended_at = None;
    turn
}

fn sample_entry(data: EntryData) -> Entry {
    Entry {
        seq: 42,
        id: EntryId::from_uuid(Uuid::from_u128(4)),
        thread_id: ThreadId::from_uuid(Uuid::from_u128(1)),
        turn_id: Some(TurnId::from_uuid(Uuid::from_u128(3))),
        data,
        created_at: 1_700_000_001_000,
    }
}

#[test]
fn prefixed_ids_validate_and_roundtrip() {
    let thread = ThreadId::new();
    let turn = TurnId::new();
    let entry = EntryId::new();
    let request = RequestId::new();
    let timer = TimerId::new();

    assert!(thread.as_str().starts_with("thr_"));
    assert!(turn.as_str().starts_with("trn_"));
    assert!(entry.as_str().starts_with("ent_"));
    assert!(request.as_str().starts_with("req_"));
    assert!(timer.as_str().starts_with("tmr_"));

    assert_eq!(ThreadId::parse(thread.as_str()), Ok(thread.clone()));
    assert_eq!(TurnId::parse(turn.as_str()), Ok(turn.clone()));
    assert_eq!(EntryId::parse(entry.as_str()), Ok(entry.clone()));
    assert_eq!(RequestId::parse(request.as_str()), Ok(request.clone()));
    assert_eq!(TimerId::parse(timer.as_str()), Ok(timer.clone()));

    assert_json_roundtrip(&thread);
    assert_json_roundtrip(&turn);
    assert_json_roundtrip(&entry);
    assert_json_roundtrip(&request);
    assert_json_roundtrip(&timer);

    // Wrong prefix must be rejected.
    assert!(matches!(
        ThreadId::parse(turn.as_str()),
        Err(IdError::InvalidPrefix {
            expected: "thr_",
            ..
        })
    ));

    // Uppercase and non-hyphenated UUIDs must be rejected for canonical
    // stability.
    let upper = format!(
        "thr_{}",
        Uuid::now_v7().hyphenated().to_string().to_uppercase()
    );
    assert!(matches!(
        ThreadId::parse(&upper),
        Err(IdError::InvalidUuid { .. })
    ));
    let simple = format!("thr_{}", Uuid::now_v7().simple());
    assert!(matches!(
        ThreadId::parse(&simple),
        Err(IdError::InvalidUuid { .. })
    ));

    // Invalid JSON string fails strict deserialization.
    let error = serde_json::from_str::<ThreadId>("\"not_an_id\"")
        .expect_err("non-prefixed id must be rejected during deserialization");
    assert!(error.to_string().contains("expected prefix"));
}

fn sample_tool_call() -> ToolCall {
    ToolCall {
        title: "Run tests".into(),
        kind: ToolKind::Bash,
        status: ToolStatus::Completed,
        command: Some("cargo nextest run".into()),
        path: Some("crates/viz-protocol".into()),
        output: Some("ok".into()),
        diff: Some(ToolDiff {
            path: "src/lib.rs".into(),
            old_text: "old".into(),
            new_text: "new".into(),
        }),
        truncated: false,
    }
}

#[test]
fn entry_data_variants_roundtrip() {
    let variants = vec![
        EntryData::Prompt {
            text: "Hello".into(),
            attachments: vec![AttachmentRef {
                digest: "d1".into(),
                name: "a.png".into(),
                mime: "image/png".into(),
                size: 42,
            }],
            origin: TurnOrigin::Discord,
        },
        EntryData::Text {
            text: "All done.".into(),
        },
        EntryData::Thought {
            text: "Checking invariants".into(),
        },
        EntryData::Tool(sample_tool_call()),
        EntryData::Error {
            message: "harness crashed".into(),
        },
        EntryData::Compaction {
            summary: "Compacted 40 messages".into(),
        },
        EntryData::TaskResult {
            child: ThreadRef {
                env: "peer".into(),
                thread_id: ThreadId::from_uuid(Uuid::from_u128(9)),
            },
            title: "Subagent".into(),
            status: TurnOutcome::Completed,
            summary: "Port finished".into(),
        },
    ];

    for data in variants {
        assert_json_roundtrip(&sample_entry(data));
    }
}

#[test]
fn tool_call_serializes_distinct_kind_fields() {
    let tool_entry = EntryData::Tool(ToolCall {
        title: "Edit".into(),
        kind: ToolKind::Edit,
        status: ToolStatus::Running,
        command: None,
        path: Some("Cargo.toml".into()),
        output: None,
        diff: None,
        truncated: false,
    });
    let value = serde_json::to_value(&tool_entry).expect("tool entry to JSON value");
    assert_eq!(value["kind"], json!("tool"));
    assert_eq!(value["tool_kind"], json!("edit"));
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one exhaustive table round-trips every request, response, and event variant"
)]
fn all_requests_responses_and_events_roundtrip() {
    let thread_id = ThreadId::from_uuid(Uuid::from_u128(1));
    let child_id = ThreadId::from_uuid(Uuid::from_u128(2));
    let child_ref = ThreadRef {
        env: "peer".into(),
        thread_id: child_id.clone(),
    };
    let parent_ref = ThreadRef {
        env: "local".into(),
        thread_id: thread_id.clone(),
    };
    let turn_id = TurnId::from_uuid(Uuid::from_u128(3));
    let entry_id = EntryId::from_uuid(Uuid::from_u128(4));
    let request_id = RequestId::from_uuid(Uuid::from_u128(5));
    let timer_id = TimerId::from_uuid(Uuid::from_u128(6));

    let mut options = BTreeMap::new();
    options.insert("model".into(), OptionValue::Select("opus".into()));
    options.insert("fast".into(), OptionValue::Boolean(true));

    let mut answer_fields = BTreeMap::new();
    answer_fields.insert("confirm".into(), json!(true));

    let requests = vec![
        (
            Request::Hello(methods::Hello {
                protocol_version: PROTOCOL_VERSION,
            }),
            "hello",
        ),
        (
            Request::WorkspaceSnapshot(methods::WorkspaceSnapshot),
            "workspace.snapshot",
        ),
        (
            Request::SubscriptionsRefresh(methods::SubscriptionsRefresh),
            "subscriptions.refresh",
        ),
        (
            Request::HarnessesRefresh(methods::HarnessesRefresh),
            "harnesses.refresh",
        ),
        (
            Request::HarnessesThinking(methods::HarnessesThinking {
                harness: "claude".into(),
                model: "opus".into(),
            }),
            "harnesses.thinking",
        ),
        (
            Request::ThreadLaunch(methods::ThreadLaunch {
                thread_id: None,
                turn_id: None,
                cwd: "/repo".into(),
                parent: Some(parent_ref),
                title: Some("Wave 1A".into()),
                worktree_branch: Some("wave-1a".into()),
                harness: Some("claude".into()),
                settings: ThreadSettings {
                    model: Some("opus".into()),
                    thinking: None,
                    options: options.clone(),
                },
                prompt: Some("Start".into()),
                attachments: vec![AttachmentInput {
                    name: "note.txt".into(),
                    mime: "text/plain".into(),
                    data_base64: "aGk=".into(),
                }],
            }),
            "thread.launch",
        ),
        (
            Request::ThreadGet(methods::ThreadGet {
                id: thread_id.clone(),
            }),
            "thread.get",
        ),
        (
            Request::ThreadEntries(methods::ThreadEntries {
                id: thread_id.clone(),
                cursor: EntryCursor::Before { seq: 10 },
                limit: Some(50),
            }),
            "thread.entries",
        ),
        (
            Request::ThreadSend(methods::ThreadSend {
                id: thread_id.clone(),
                text: "Continue".into(),
                attachments: Vec::new(),
                turn_id: Some(turn_id.clone()),
            }),
            "thread.send",
        ),
        (
            Request::ThreadStop(methods::ThreadStop {
                id: thread_id.clone(),
            }),
            "thread.stop",
        ),
        (
            Request::ThreadUpdate(methods::ThreadUpdate {
                id: thread_id.clone(),
                title: Some("Renamed".into()),
                archived: Some(false),
                unread: Some(false),
                harness: Patch::Unchanged,
                settings: Some(ThreadSettings {
                    model: Some("sonnet".into()),
                    thinking: Some("low".into()),
                    options: options.clone(),
                }),
            }),
            "thread.update",
        ),
        (
            Request::ThreadMove(methods::ThreadMove {
                id: thread_id.clone(),
                cwd: "/other".into(),
            }),
            "thread.move",
        ),
        (
            Request::ThreadFork(methods::ThreadFork {
                id: thread_id.clone(),
                up_to_seq: Some(4),
                title: Some("Fork".into()),
                worktree_branch: Some("fork/work".into()),
            }),
            "thread.fork",
        ),
        (
            Request::ThreadDelete(methods::ThreadDelete {
                id: thread_id.clone(),
            }),
            "thread.delete",
        ),
        (
            Request::ThreadWait(methods::ThreadWait {
                id: thread_id.clone(),
                timeout_ms: Some(30_000),
            }),
            "thread.wait",
        ),
        (
            Request::ThreadWaitTurn(methods::ThreadWaitTurn {
                id: thread_id.clone(),
                turn_id: turn_id.clone(),
                timeout_ms: Some(30_000),
            }),
            "thread.wait_turn",
        ),
        (
            Request::ThreadSubscribe(methods::ThreadSubscribe {
                id: thread_id.clone(),
            }),
            "thread.subscribe",
        ),
        (
            Request::ThreadUnsubscribe(methods::ThreadUnsubscribe {
                id: thread_id.clone(),
            }),
            "thread.unsubscribe",
        ),
        (
            Request::QuestionAnswer(methods::QuestionAnswer {
                thread_id: thread_id.clone(),
                request_id: request_id.clone(),
                answer: QuestionAnswer::Accept {
                    fields: answer_fields,
                },
            }),
            "question.answer",
        ),
        (
            Request::AgentSpawn(methods::AgentSpawn {
                parent_id: thread_id.clone(),
                prompt: "Audit".into(),
                title: Some("Auditor".into()),
                env: Some("peer".into()),
                worktree: WorktreeMode::Isolated,
                harness: Some("codex".into()),
                settings: ThreadSettings {
                    thinking: Some("high".into()),
                    ..ThreadSettings::default()
                },
                dedup_key: Some("audit-1".into()),
            }),
            "agent.spawn",
        ),
        (
            Request::AgentList(methods::AgentList {
                parent_id: thread_id.clone(),
            }),
            "agent.list",
        ),
        (
            Request::AgentShow(methods::AgentShow {
                child: child_ref.clone(),
            }),
            "agent.show",
        ),
        (
            Request::AgentSend(methods::AgentSend {
                child: child_ref.clone(),
                text: "Follow up".into(),
                attachments: Vec::new(),
            }),
            "agent.send",
        ),
        (
            Request::AgentWait(methods::AgentWait {
                child: child_ref.clone(),
                timeout_ms: None,
            }),
            "agent.wait",
        ),
        (
            Request::AgentAnswer(methods::AgentAnswer {
                child: child_ref.clone(),
                request_id,
                answer: QuestionAnswer::Decline,
            }),
            "agent.answer",
        ),
        (
            Request::AgentCancel(methods::AgentCancel { child: child_ref }),
            "agent.cancel",
        ),
        (
            Request::GitBranches(methods::GitBranches {
                target: GitTarget::Path {
                    path: "/repo".into(),
                },
            }),
            "git.branches",
        ),
        (
            Request::GitWorktrees(methods::GitWorktrees {
                target: GitTarget::Path {
                    path: "/repo".into(),
                },
            }),
            "git.worktrees",
        ),
        (
            Request::FileRead(methods::FileRead {
                root: "/repo".into(),
                path: "PLAN.md".into(),
                max_bytes: Some(8192),
            }),
            "file.read",
        ),
        (
            Request::FileBrowse(methods::FileBrowse {
                root: "/repo".into(),
                path: Some("crates".into()),
            }),
            "file.browse",
        ),
        (
            Request::AttachmentGet(methods::AttachmentGet {
                thread_id: thread_id.clone(),
                digest: "sha256:abc".into(),
            }),
            "attachment.get",
        ),
        (
            Request::Search(methods::Search {
                query: "tailnet".into(),
                thread_id: Some(thread_id.clone()),
                limit: Some(10),
            }),
            "search",
        ),
        (
            Request::BotRemind(methods::BotRemind {
                bot: "maya".into(),
                due_at: 1_700_000_100_000,
                recurrence: Some("0 9 * * *".into()),
                prompt: "Morning review".into(),
                reply_to: Some("dm-123".into()),
            }),
            "bot.remind",
        ),
        (
            Request::BotReminders(methods::BotReminders {
                bot: Some("maya".into()),
            }),
            "bot.reminders",
        ),
        (
            Request::BotCancelReminder(methods::BotCancelReminder {
                id: timer_id.clone(),
            }),
            "bot.cancel_reminder",
        ),
    ];

    for (index, (request, method)) in requests.into_iter().enumerate() {
        let message = WireMessage::Request {
            id: index as u64 + 1,
            request,
        };
        assert_json_roundtrip(&message);
        let value = serde_json::to_value(&message).expect("request to JSON value");
        assert_eq!(
            value["request"]["method"],
            json!(method),
            "request method wire name"
        );
        assert_eq!(message_method(&message), method);
    }

    let bot = BotInfo {
        handle: "maya".into(),
        name: "Maya".into(),
        home_thread: thread_id.clone(),
        avatar: Some("maya.png".into()),
        discord_connected: true,
    };
    let child = ChildSummary {
        parent: ThreadRef {
            env: "local".into(),
            thread_id: thread_id.clone(),
        },
        child: ThreadRef {
            env: "peer".into(),
            thread_id: child_id,
        },
        title: "Auditor".into(),
        status: ThreadStatus::WaitingQuestion,
        pending_question: Some(sample_question()),
        last_answer: None,
        error: None,
    };
    let timer = Timer {
        id: timer_id,
        bot: "maya".into(),
        due_at: 1_700_000_100_000,
        recurrence: None,
        prompt: "Ping".into(),
        reply_to: None,
    };

    let responses = vec![
        Response::Ok,
        Response::Hello(Hello {
            protocol_version: PROTOCOL_VERSION,
            environment: "local".into(),
            version: "0.5.0".into(),
            server_instance_id: "0193e5b2-7c1a-7000-8000-000000000001".into(),
        }),
        Response::WorkspaceSnapshot(WorkspaceSnapshot {
            threads: vec![sample_thread_summary()],
            pinned_repos: vec!["/repo".into()],
            harnesses: vec![sample_harness()],
            bots: vec![bot],
            subscriptions: vec![sample_subscription()],
        }),
        Response::Subscriptions {
            subscriptions: vec![sample_subscription()],
        },
        Response::Thread(Box::new(ThreadDetail {
            summary: sample_thread_summary(),
            available_options: sample_harness().options,
            commands: sample_harness().commands,
            pending_question: Some(sample_question()),
            running_turn: Some(sample_running_turn()),
            presence: HarnessPresence::Ready,
        })),
        Response::ThreadDeleted(ThreadDeleted::Removed {
            path: "/state/worktrees/viz/wave-1a".into(),
        }),
        Response::Entries(EntryPage {
            entries: vec![sample_entry(EntryData::Text {
                text: "Done".into(),
            })],
            turns: vec![sample_turn_summary()],
            has_more: false,
        }),
        Response::ThreadSubscribed(ThreadBaseline {
            subscription_id: SubscriptionId::from_uuid(Uuid::from_u128(77)),
            revision: 12,
            detail: Box::new(ThreadDetail {
                summary: sample_thread_summary(),
                available_options: sample_harness().options,
                commands: sample_harness().commands,
                pending_question: None,
                running_turn: Some(sample_running_turn()),
                presence: HarnessPresence::Opening,
            }),
            entries: vec![sample_entry(EntryData::Text {
                text: "Done".into(),
            })],
            turns: vec![sample_turn_summary()],
            overlay: Some(StreamOverlay {
                entry_id: entry_id.clone(),
                kind: DeltaKind::Text,
                text: "Partial".into(),
            }),
            has_more: true,
        }),
        Response::Harnesses {
            harnesses: vec![sample_harness()],
        },
        Response::Send(SendOutcome::Started(sample_turn_summary())),
        Response::Send(SendOutcome::Steering { turn_id }),
        Response::Wait {
            outcome: WaitOutcome::Completed {
                status: TurnOutcome::Completed,
                answer: Some("Ready".into()),
                error: None,
            },
        },
        Response::Wait {
            outcome: WaitOutcome::WaitingQuestion {
                question: sample_question(),
            },
        },
        Response::Wait {
            outcome: WaitOutcome::Timeout,
        },
        Response::Wait {
            outcome: WaitOutcome::Discarded { error: None },
        },
        Response::Wait {
            outcome: WaitOutcome::Discarded {
                error: Some("settings failed".to_owned()),
            },
        },
        Response::Child(child.clone()),
        Response::Children {
            children: vec![child],
        },
        Response::GitBranches {
            branches: vec![
                GitBranch {
                    name: "main".into(),
                    remote: false,
                    current: true,
                },
                GitBranch {
                    name: "origin/main".into(),
                    remote: true,
                    current: false,
                },
            ],
        },
        Response::GitWorktrees {
            worktrees: vec![GitWorktree {
                path: "/repo".into(),
                branch: Some("main".into()),
                main: true,
                bare: false,
            }],
        },
        Response::FileContent(FileContent {
            path: "PLAN.md".into(),
            content: "# Plan\n".into(),
            truncated: false,
        }),
        Response::Files {
            entries: vec![FileEntry {
                name: "PLAN.md".into(),
                path: "PLAN.md".into(),
                kind: FileEntryKind::File,
                size: 1024,
            }],
        },
        Response::Attachment(AttachmentData {
            digest: "sha256:abc".into(),
            name: "a.txt".into(),
            mime: "text/plain".into(),
            size: 2,
            data_base64: "aGk=".into(),
        }),
        Response::SearchHits {
            hits: vec![SearchHit {
                thread_id: thread_id.clone(),
                entry_id: entry_id.clone(),
                entry_seq: 42,
                thread_title: "Refactor protocol".into(),
                snippet: "...tailnet...".into(),
                created_at: 1_700_000_001_000,
            }],
        },
        Response::Timer(timer.clone()),
        Response::Timers {
            timers: vec![timer],
        },
    ];

    for (index, response) in responses.into_iter().enumerate() {
        assert_json_roundtrip(&WireMessage::Response {
            id: index as u64 + 1,
            result: Ok(response),
        });
    }

    for code in [
        ErrorCode::NotFound,
        ErrorCode::InvalidInput,
        ErrorCode::Conflict,
        ErrorCode::Unavailable,
        ErrorCode::Internal,
        ErrorCode::Timeout,
    ] {
        assert_json_roundtrip(&WireMessage::Response {
            id: 99,
            result: Err(RpcError::new(code, format!("failed: {code}"))),
        });
    }

    let subscription_id = SubscriptionId::from_uuid(Uuid::from_u128(77));
    let thread_event = |revision, change| Event::Thread {
        subscription_id: subscription_id.clone(),
        revision,
        thread_id: thread_id.clone(),
        change,
    };
    let events = vec![
        Event::ThreadSummaryUpserted(sample_thread_summary()),
        Event::ThreadRemoved {
            id: thread_id.clone(),
        },
        Event::HarnessesChanged {
            harnesses: vec![sample_harness()],
        },
        Event::WorkspaceInvalidated,
        thread_event(
            1,
            ThreadEvent::EntryUpserted {
                entry: sample_entry(EntryData::Thought {
                    text: "Thinking".into(),
                }),
            },
        ),
        thread_event(
            2,
            ThreadEvent::TurnUpserted {
                turn: sample_turn_summary(),
            },
        ),
        thread_event(
            3,
            ThreadEvent::StreamDelta {
                entry_id,
                kind: DeltaKind::Text,
                chunk: "Hello ".into(),
            },
        ),
        thread_event(
            4,
            ThreadEvent::Live {
                state: ThreadLiveState::WaitingQuestion {
                    question: sample_question(),
                },
                presence: HarnessPresence::Ready,
                available_options: Some(sample_harness().options),
                commands: Some(sample_harness().commands),
            },
        ),
        thread_event(
            5,
            ThreadEvent::Notice {
                level: NoticeLevel::Error,
                message: "Harness crashed".into(),
            },
        ),
        Event::SubscriptionsChanged {
            subscriptions: vec![sample_subscription()],
        },
    ];

    for event in events {
        assert_json_roundtrip(&WireMessage::Event { event });
    }
}

#[test]
fn question_answers_roundtrip() {
    for answer in [
        QuestionAnswer::Accept {
            fields: BTreeMap::from([("name".into(), json!("viz"))]),
        },
        QuestionAnswer::Decline,
        QuestionAnswer::Cancel,
    ] {
        assert_json_roundtrip(&answer);
    }
    let value = serde_json::to_value(sample_question()).expect("serialize question");
    assert_eq!(value["kind"], json!("form"));
}

#[test]
fn thread_settings_take_unset_fields_from_defaults() {
    let defaults = ThreadSettings {
        model: Some("default-model".into()),
        thinking: Some("medium".into()),
        options: BTreeMap::from([
            ("fast".into(), OptionValue::Boolean(false)),
            ("style".into(), OptionValue::Select("terse".into())),
        ]),
    };
    let thread = ThreadSettings {
        thinking: Some("high".into()),
        options: BTreeMap::from([("fast".into(), OptionValue::Boolean(true))]),
        ..ThreadSettings::default()
    };
    assert_eq!(
        thread.or(&defaults),
        ThreadSettings {
            model: Some("default-model".into()),
            thinking: Some("high".into()),
            options: BTreeMap::from([
                ("fast".into(), OptionValue::Boolean(true)),
                ("style".into(), OptionValue::Select("terse".into())),
            ]),
        }
    );
    let empty: ThreadSettings = serde_json::from_value(json!({})).expect("empty settings");
    assert_eq!(empty, ThreadSettings::default());
    serde_json::from_value::<ThreadSettings>(json!({ "access": "full_access" }))
        .expect_err("removed access field is rejected");
    serde_json::from_value::<ThreadSettings>(json!({ "effort": "high" }))
        .expect_err("unknown fields are rejected");
}

#[test]
fn refusals_and_turn_status_helpers() {
    for refusal in [
        Refusal::Unidentified,
        Refusal::SameNode,
        Refusal::Tagged,
        Refusal::OtherUser,
    ] {
        assert_json_roundtrip(&refusal);
        assert_ne!(refusal.to_string(), "");
    }

    assert!(!TurnStatus::Running.is_terminal());
    assert!(TurnStatus::Completed.is_terminal());
    assert!(TurnStatus::Failed.is_terminal());
    assert!(TurnStatus::Cancelled.is_terminal());
    assert!(TurnStatus::Interrupted.is_terminal());
    assert_eq!(
        TurnStatus::Interrupted.outcome(),
        Some(TurnOutcome::Interrupted)
    );
    let waiting = ThreadLiveState::WaitingQuestion {
        question: sample_question(),
    };
    assert_eq!(waiting.status(), ThreadStatus::WaitingQuestion);
    assert_eq!(ThreadLiveState::Steering.status(), ThreadStatus::Steering);
}

#[test]
fn entry_cursors_and_settings_patches_roundtrip() {
    for cursor in [
        EntryCursor::Latest,
        EntryCursor::Before { seq: 10 },
        EntryCursor::After { seq: 10 },
    ] {
        assert_json_roundtrip(&Request::ThreadEntries(methods::ThreadEntries {
            id: ThreadId::from_uuid(Uuid::from_u128(1)),
            cursor,
            limit: Some(50),
        }));
    }
    for patch in [
        Patch::<String>::Unchanged,
        Patch::Clear,
        Patch::Set("claude".into()),
    ] {
        assert_json_roundtrip(&patch);
    }
}

#[test]
fn title_only_thread_update_defaults_settings_to_unchanged() {
    let id = ThreadId::from_uuid(Uuid::from_u128(1));
    let request: Request = serde_json::from_value(json!({
        "method": "thread.update",
        "id": id,
        "title": "Renamed",
    }))
    .expect("title-only update parses");
    let Request::ThreadUpdate(methods::ThreadUpdate {
        title,
        harness,
        settings,
        ..
    }) = request
    else {
        panic!("expected thread.update request");
    };
    assert_eq!(title.as_deref(), Some("Renamed"));
    assert_eq!(harness, Patch::Unchanged);
    assert!(settings.is_none());
}

proptest! {
    #[test]
    fn all_prefixed_ids_roundtrip_any_uuid(bits in any::<u128>()) {
        let uuid = Uuid::from_u128(bits);

        let thread = ThreadId::from_uuid(uuid);
        prop_assert_eq!(ThreadId::parse(thread.as_str()), Ok(thread.clone()));
        assert_json_roundtrip(&thread);

        let turn = TurnId::from_uuid(uuid);
        prop_assert_eq!(TurnId::parse(turn.as_str()), Ok(turn.clone()));
        assert_json_roundtrip(&turn);

        let entry = EntryId::from_uuid(uuid);
        prop_assert_eq!(EntryId::parse(entry.as_str()), Ok(entry.clone()));
        assert_json_roundtrip(&entry);

        let request = RequestId::from_uuid(uuid);
        prop_assert_eq!(RequestId::parse(request.as_str()), Ok(request.clone()));
        assert_json_roundtrip(&request);

        let timer = TimerId::from_uuid(uuid);
        prop_assert_eq!(TimerId::parse(timer.as_str()), Ok(timer.clone()));
        assert_json_roundtrip(&timer);

        let subscription = SubscriptionId::from_uuid(uuid);
        prop_assert!(subscription.as_str().starts_with("sub_"));
        prop_assert_eq!(SubscriptionId::parse(subscription.as_str()), Ok(subscription.clone()));
        assert_json_roundtrip(&subscription);
    }

    #[test]
    fn wire_stream_delta_roundtrips_arbitrary_text(
        thread_bits in any::<u128>(),
        entry_bits in any::<u128>(),
        revision in any::<u64>(),
        chunk in ".*",
    ) {
        let message = WireMessage::Event {
            event: Event::Thread {
                subscription_id: SubscriptionId::from_uuid(Uuid::from_u128(thread_bits ^ 1)),
                revision,
                thread_id: ThreadId::from_uuid(Uuid::from_u128(thread_bits)),
                change: ThreadEvent::StreamDelta {
                    entry_id: EntryId::from_uuid(Uuid::from_u128(entry_bits)),
                    kind: DeltaKind::Thought,
                    chunk,
                },
            },
        };
        let encoded = serde_json::to_string(&message).expect("encode");
        let decoded: WireMessage = serde_json::from_str(&encoded).expect("decode");
        prop_assert_eq!(decoded, message);
    }
}

#[test]
fn subscription_wire_names_match_provider_brand_ids() {
    for (provider, id) in [
        (SubscriptionProvider::Claude, "claude"),
        (SubscriptionProvider::OpenAi, "openai"),
        (SubscriptionProvider::OpenCode, "opencode"),
        (SubscriptionProvider::Antigravity, "antigravity"),
    ] {
        assert_eq!(provider.id(), id);
        assert_eq!(
            serde_json::to_value(provider).expect("serialize provider"),
            json!(id)
        );
    }
    assert_eq!(
        serde_json::to_value(UsageStatus::Unsupported { message: None }).expect("status"),
        json!({"state": "unsupported", "message": null})
    );
    assert_eq!(
        serde_json::to_value(UsageStatus::Stale {
            message: "offline".into()
        })
        .expect("status"),
        json!({"state": "stale", "message": "offline"})
    );
}
