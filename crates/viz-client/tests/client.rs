//! Focused lifecycle, event, paging, reconnect, and RPC concurrency tests for
//! the workspace connection task, driven by an in-process `viz-rpc` server.

mod support;

use std::time::Duration;

use support::{
    ServerData, TestServer, fast_options, sample_detail, sample_entry, sample_harness,
    sample_snapshot, sample_thread, sample_turn, wait_for,
};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{UnixListener, UnixStream},
    sync::{mpsc, watch},
};
use viz_client::{
    ConnectionStatus, Endpoint, PromptSubmission, SocketPath, WorkspaceClient,
    protocol::{
        DeltaKind, Entry, EntryData, EntryId, Event, HarnessPresence, Hello, NoticeLevel,
        PROTOCOL_VERSION, Question, Request, Response, RpcError, SendOutcome, SlashCommand,
        SubscriptionProvider, SubscriptionUsage, ThreadEvent, ThreadId, ThreadLiveState,
        ThreadStatus, TurnId, TurnStatus, Usage, UsageStatus, UsageWindow, UsageWindowKind,
        WaitOutcome, WireMessage, methods,
    },
};

fn text_entry(seq: i64, thread: &ThreadId, turn: &TurnId, text: &str) -> Entry {
    sample_entry(
        seq,
        EntryId::new(),
        thread.clone(),
        Some(turn.clone()),
        EntryData::Text { text: text.into() },
    )
}

fn drain_requests(receiver: &mut mpsc::UnboundedReceiver<Request>) -> Vec<Request> {
    let mut requests = Vec::new();
    while let Ok(request) = receiver.try_recv() {
        requests.push(request);
    }
    requests
}

async fn wait_request(
    receiver: &mut mpsc::UnboundedReceiver<Request>,
    matches: impl Fn(&Request) -> bool,
) {
    let _request = wait_request_matching(receiver, matches).await;
}

async fn wait_request_matching(
    receiver: &mut mpsc::UnboundedReceiver<Request>,
    matches: impl Fn(&Request) -> bool,
) -> Request {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let request = tokio::time::timeout_at(deadline, receiver.recv())
            .await
            .expect("request before timeout")
            .expect("server log open");
        if matches(&request) {
            return request;
        }
    }
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario verifies the single subscribe baseline request and loaded view"
)]
async fn open_thread_installs_subscribe_baseline() {
    let thread_id = ThreadId::new();
    let turn_id = TurnId::new();
    let turn = sample_turn(
        &thread_id,
        turn_id.clone(),
        1,
        TurnStatus::Completed,
        "hello",
    );
    let entries = vec![
        sample_entry(
            1,
            EntryId::new(),
            thread_id.clone(),
            Some(turn_id.clone()),
            EntryData::Prompt {
                text: "hello".into(),
                attachments: Vec::new(),
                origin: viz_client::protocol::TurnOrigin::User,
            },
        ),
        text_entry(2, &thread_id, &turn_id, "world"),
    ];
    let thread = sample_thread(thread_id.clone(), "First");
    let mut data = ServerData::new(thread);
    data.set_page(&thread_id, entries.clone(), vec![turn.clone()]);
    let (log_tx, mut log_rx) = mpsc::unbounded_channel();
    data.log = Some(log_tx);
    let server = TestServer::start(data);
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    client
        .open_thread(thread_id.clone())
        .await
        .expect("open thread");
    let state = wait_for(&client, |state| {
        state.workspace.thread(&thread_id).is_some()
    })
    .await;
    let view = state.workspace.thread(&thread_id).expect("view");
    assert_eq!(view.detail().summary.title, "First");
    assert_eq!(view.entries(), entries.as_slice());
    assert_eq!(view.turns().len(), 1);
    assert!(!view.has_more_older());
    assert!(
        view.entries()
            .iter()
            .all(|entry| entry.turn_id.as_ref() == Some(&turn_id))
    );
    let requests = drain_requests(&mut log_rx);
    assert!(requests.iter().any(|request| matches!(
        request,
        Request::ThreadSubscribe(methods::ThreadSubscribe { id }) if id == &thread_id
    )));
    assert!(
        !requests
            .iter()
            .any(|request| matches!(request, Request::ThreadGet(methods::ThreadGet { .. })))
    );
    assert!(!requests.iter().any(|request| matches!(
        request,
        Request::ThreadEntries(methods::ThreadEntries { .. })
    )));
}

#[tokio::test]
async fn events_after_subscribe_apply_to_baseline() {
    let thread_id = ThreadId::new();
    let turn_id = TurnId::new();
    let turn = sample_turn(&thread_id, turn_id.clone(), 1, TurnStatus::Running, "hello");
    let first = text_entry(1, &thread_id, &turn_id, "first");
    let second = text_entry(2, &thread_id, &turn_id, "second");
    let thread = sample_thread(thread_id.clone(), "Thread");
    let mut data = ServerData::new(thread);
    data.set_page(&thread_id, vec![first], vec![turn]);
    data.subscribe_events.insert(
        thread_id.clone(),
        vec![ThreadEvent::EntryUpserted {
            entry: second.clone(),
        }],
    );
    let server = TestServer::start(data);
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    client
        .open_thread(thread_id.clone())
        .await
        .expect("open thread");
    let state = wait_for(&client, |state| {
        state
            .workspace
            .thread(&thread_id)
            .is_some_and(|view| view.entries().len() == 2)
    })
    .await;
    let view = state.workspace.thread(&thread_id).expect("view");
    assert_eq!(view.entries()[1].id, second.id);
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario checks overlay updates and transcript pointer stability"
)]
async fn stream_delta_updates_overlay_without_cloning_transcript() {
    let thread_id = ThreadId::new();
    let turn_id = TurnId::new();
    let thread = sample_thread(thread_id.clone(), "Streaming");
    let mut data = ServerData::new(thread);
    data.set_page(
        &thread_id,
        vec![text_entry(1, &thread_id, &turn_id, "before")],
        vec![sample_turn(
            &thread_id,
            turn_id,
            1,
            TurnStatus::Running,
            "before",
        )],
    );
    let mut server = TestServer::start(data);
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    let control = server.next_connection().await;
    client
        .open_thread(thread_id.clone())
        .await
        .expect("open thread");
    let state = wait_for(&client, |state| {
        state.workspace.thread(&thread_id).is_some()
    })
    .await;
    let before = state
        .workspace
        .thread(&thread_id)
        .expect("view")
        .entries()
        .as_ptr();
    let live_id = EntryId::new();
    control
        .push_thread(
            &thread_id,
            ThreadEvent::StreamDelta {
                entry_id: live_id.clone(),
                kind: DeltaKind::Text,
                chunk: "hi".into(),
            },
        )
        .await;
    let state = wait_for(&client, |state| {
        state
            .workspace
            .thread(&thread_id)
            .and_then(|view| view.overlay().get(&live_id))
            .is_some()
    })
    .await;
    let view = state.workspace.thread(&thread_id).expect("view");
    assert_eq!(view.entries().as_ptr(), before);
    assert_eq!(
        view.overlay()
            .get(&live_id)
            .map(|entry| entry.text(DeltaKind::Text)),
        Some("hi")
    );
    let durable = sample_entry(
        2,
        live_id.clone(),
        thread_id.clone(),
        None,
        EntryData::Text {
            text: "hi durable".into(),
        },
    );
    control
        .push_thread(&thread_id, ThreadEvent::EntryUpserted { entry: durable })
        .await;
    let state = wait_for(&client, |state| {
        state
            .workspace
            .thread(&thread_id)
            .is_some_and(|view| view.entries().len() == 2 && view.overlay().is_empty())
    })
    .await;
    assert_eq!(
        state
            .workspace
            .thread(&thread_id)
            .map(|view| view.entries().len()),
        Some(2)
    );
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario covers stale upsert filtering, paging, and overlay clearing"
)]
async fn upsert_below_loaded_range_clears_overlay_but_keeps_cursor() {
    let thread_id = ThreadId::new();
    let turn_id = TurnId::new();
    let turn = sample_turn(
        &thread_id,
        turn_id.clone(),
        1,
        TurnStatus::Completed,
        "paged",
    );
    let entries: Vec<Entry> = (1..=4)
        .map(|seq| text_entry(seq, &thread_id, &turn_id, &format!("entry {seq}")))
        .collect();
    let old_id = entries[0].id.clone();
    let thread = sample_thread(thread_id.clone(), "Paged");
    let mut data = ServerData::new(thread);
    data.page_size = 2;
    data.set_page(&thread_id, entries.clone(), vec![turn]);
    let mut server = TestServer::start(data.clone());
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    let control = server.next_connection().await;
    client
        .open_thread(thread_id.clone())
        .await
        .expect("open thread");
    let state = wait_for(&client, |state| {
        state.workspace.thread(&thread_id).is_some()
    })
    .await;
    {
        let view = state.workspace.thread(&thread_id).expect("view");
        assert_eq!(
            view.entries()
                .iter()
                .map(|entry| entry.seq)
                .collect::<Vec<_>>(),
            vec![3, 4]
        );
        assert!(view.has_more_older());
    }
    control
        .push_thread(
            &thread_id,
            ThreadEvent::StreamDelta {
                entry_id: old_id.clone(),
                kind: DeltaKind::Text,
                chunk: "old".into(),
            },
        )
        .await;
    wait_for(&client, |state| {
        state
            .workspace
            .thread(&thread_id)
            .is_some_and(|view| view.overlay().get(&old_id).is_some())
    })
    .await;
    let mut superseded = entries[0].clone();
    superseded.data = EntryData::Text {
        text: "ignored stale upsert".into(),
    };
    control
        .push_thread(&thread_id, ThreadEvent::EntryUpserted { entry: superseded })
        .await;
    let state = wait_for(&client, |state| {
        state
            .workspace
            .thread(&thread_id)
            .is_some_and(|view| view.overlay().is_empty())
    })
    .await;
    {
        let view = state.workspace.thread(&thread_id).expect("view");
        assert_eq!(
            view.entries()
                .iter()
                .map(|entry| entry.seq)
                .collect::<Vec<_>>(),
            vec![3, 4]
        );
        assert!(view.has_more_older());
    }
    let mut updated = data.clone();
    updated.thread_mut(&thread_id).entries[0].data = EntryData::Text {
        text: "durable entry 1".into(),
    };
    server.update(updated);
    let more = client
        .load_older(thread_id.clone())
        .await
        .expect("load older page");
    assert!(!more);
    let state = wait_for(&client, |state| {
        state
            .workspace
            .thread(&thread_id)
            .is_some_and(|view| view.entries().len() == 4)
    })
    .await;
    let view = state.workspace.thread(&thread_id).expect("view");
    assert_eq!(
        view.entries()
            .iter()
            .map(|entry| entry.seq)
            .collect::<Vec<_>>(),
        vec![1, 2, 3, 4]
    );
    assert_eq!(
        view.entries()[0].data,
        EntryData::Text {
            text: "durable entry 1".into()
        }
    );
    assert!(!view.has_more_older());
}

#[tokio::test]
async fn close_thread_unloads_view_and_unsubscribes() {
    let thread_id = ThreadId::new();
    let thread = sample_thread(thread_id.clone(), "Closable");
    let mut data = ServerData::new(thread);
    let (log_tx, mut log_rx) = mpsc::unbounded_channel();
    data.log = Some(log_tx);
    let server = TestServer::start(data);
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    client
        .open_thread(thread_id.clone())
        .await
        .expect("open thread");
    wait_for(&client, |state| {
        state.workspace.thread(&thread_id).is_some()
    })
    .await;
    client
        .close_thread(thread_id.clone())
        .await
        .expect("close thread");
    let state = wait_for(&client, |state| {
        state.workspace.thread(&thread_id).is_none()
    })
    .await;
    assert!(state.workspace.thread_summary(&thread_id).is_some());
    let requests = drain_requests(&mut log_rx);
    assert!(requests.iter().any(|request| matches!(
        request,
        Request::ThreadUnsubscribe(methods::ThreadUnsubscribe { id }) if id == &thread_id
    )));
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario covers live state, terminal turn upsert, usage, overlay clearing, and notices"
)]
async fn thread_live_and_turn_upsert_report_completion() {
    let thread_id = ThreadId::new();
    let turn_id = TurnId::new();
    let running = sample_turn(&thread_id, turn_id.clone(), 1, TurnStatus::Running, "hello");
    let thread = sample_thread(thread_id.clone(), "Turns");
    let mut detail = sample_detail(thread.clone());
    detail.running_turn = Some(running.clone());
    let mut data = ServerData::new(thread);
    data.thread_mut(&thread_id).detail = detail;
    data.set_page(
        &thread_id,
        vec![text_entry(1, &thread_id, &turn_id, "hello")],
        vec![running.clone()],
    );
    let mut server = TestServer::start(data);
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    let control = server.next_connection().await;
    let mut notices = client.subscribe_notices();
    client
        .open_thread(thread_id.clone())
        .await
        .expect("open thread");
    let state = wait_for(&client, |state| {
        state.workspace.thread(&thread_id).is_some()
    })
    .await;
    assert_eq!(
        state
            .workspace
            .thread(&thread_id)
            .and_then(|view| view.detail().running_turn.as_ref())
            .map(|turn| &turn.id),
        Some(&turn_id)
    );
    let live_id = EntryId::new();
    control
        .push_thread(
            &thread_id,
            ThreadEvent::StreamDelta {
                entry_id: live_id,
                kind: DeltaKind::Text,
                chunk: "partial".into(),
            },
        )
        .await;
    control
        .push_thread(
            &thread_id,
            ThreadEvent::Live {
                state: ThreadLiveState::Idle,
                presence: HarnessPresence::Ready,
                available_options: None,
                commands: None,
            },
        )
        .await;
    let state = wait_for(&client, |state| {
        state.workspace.thread(&thread_id).is_some_and(|view| {
            view.detail().summary.status == ThreadStatus::Idle && view.overlay().is_empty()
        })
    })
    .await;
    {
        let view = state.workspace.thread(&thread_id).expect("view");
        assert_eq!(
            view.detail().running_turn.as_ref().map(|turn| &turn.id),
            Some(&turn_id)
        );
        assert_eq!(
            view.turns()
                .iter()
                .find(|turn| turn.id == turn_id)
                .map(|turn| turn.status),
            Some(TurnStatus::Running)
        );
    }
    let usage = Usage {
        input_tokens: Some(12),
        output_tokens: Some(7),
        context_used: Some(120),
        context_size: Some(1000),
        cached_read_tokens: Some(3),
        cost_usd: Some(0.02),
    };
    let mut completed = running;
    completed.status = TurnStatus::Completed;
    completed.usage = Some(usage.clone());
    completed.ended_at = Some(1_700_000_001_000);
    control
        .push_thread(
            &thread_id,
            ThreadEvent::TurnUpserted {
                turn: completed.clone(),
            },
        )
        .await;
    let state = wait_for(&client, |state| {
        state.workspace.thread(&thread_id).is_some_and(|view| {
            view.turns()
                .iter()
                .any(|turn| turn.id == turn_id && turn.status == TurnStatus::Completed)
        })
    })
    .await;
    let view = state.workspace.thread(&thread_id).expect("view");
    let summary = view
        .turns()
        .iter()
        .find(|turn| turn.id == turn_id)
        .expect("turn summary");
    assert_eq!(summary.usage, Some(usage.clone()));
    assert_eq!(summary.ended_at, Some(1_700_000_001_000));
    assert!(view.detail().running_turn.is_none());
    assert!(view.overlay().is_empty());
    assert_eq!(summary.status, TurnStatus::Completed);
    assert_eq!(summary.usage.as_ref(), Some(&usage));
    control
        .push_thread(
            &thread_id,
            ThreadEvent::Notice {
                level: NoticeLevel::Warning,
                message: "heads up".into(),
            },
        )
        .await;
    let notice = tokio::time::timeout(Duration::from_secs(2), notices.recv())
        .await
        .expect("notice before timeout")
        .expect("notice channel open");
    assert_eq!(notice.level, NoticeLevel::Warning);
    assert_eq!(notice.message, "heads up");
    assert_eq!(notice.thread_id, Some(thread_id));
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario covers live question, options, commands, and idle reset"
)]
async fn thread_live_applies_question_options_and_commands() {
    let thread_id = ThreadId::new();
    let thread = sample_thread(thread_id.clone(), "Live");
    let data = ServerData::new(thread);
    let mut server = TestServer::start(data);
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    let control = server.next_connection().await;
    client
        .open_thread(thread_id.clone())
        .await
        .expect("open thread");
    wait_for(&client, |state| {
        state.workspace.thread(&thread_id).is_some()
    })
    .await;
    let question = Question::Form {
        id: viz_client::protocol::RequestId::new(),
        message: "Approve?".into(),
        fields: Vec::new(),
    };
    let options = sample_harness().options;
    let commands = vec![SlashCommand {
        name: "plan".into(),
        description: Some("Plan work".into()),
    }];
    control
        .push_thread(
            &thread_id,
            ThreadEvent::Live {
                state: ThreadLiveState::WaitingQuestion {
                    question: question.clone(),
                },
                presence: HarnessPresence::Ready,
                available_options: Some(options.clone()),
                commands: Some(commands.clone()),
            },
        )
        .await;
    let state = wait_for(&client, |state| {
        state
            .workspace
            .thread(&thread_id)
            .is_some_and(|view| view.detail().pending_question.as_ref() == Some(&question))
    })
    .await;
    {
        let view = state.workspace.thread(&thread_id).expect("view");
        assert_eq!(view.detail().available_options, options);
        assert_eq!(view.detail().commands, commands);
        assert_eq!(view.detail().summary.status, ThreadStatus::WaitingQuestion);
    }
    assert_eq!(
        state
            .workspace
            .thread_summary(&thread_id)
            .map(|summary| summary.status),
        Some(ThreadStatus::Idle),
        "thread live events never overwrite the sidebar summary"
    );
    control
        .push_thread(
            &thread_id,
            ThreadEvent::Live {
                state: ThreadLiveState::Steering,
                presence: HarnessPresence::Ready,
                available_options: None,
                commands: None,
            },
        )
        .await;
    let state = wait_for(&client, |state| {
        state.workspace.thread(&thread_id).is_some_and(|view| {
            view.detail().summary.status == ThreadStatus::Steering
                && view.detail().pending_question.is_none()
        })
    })
    .await;
    {
        let view = state.workspace.thread(&thread_id).expect("view");
        assert_eq!(view.detail().summary.status, ThreadStatus::Steering);
        assert_eq!(view.detail().available_options, options);
        assert_eq!(view.detail().commands, commands);
    }
    control
        .push_thread(
            &thread_id,
            ThreadEvent::Live {
                state: ThreadLiveState::Idle,
                presence: HarnessPresence::Ready,
                available_options: None,
                commands: None,
            },
        )
        .await;
    let state = wait_for(&client, |state| {
        state.workspace.thread(&thread_id).is_some_and(|view| {
            view.detail().pending_question.is_none()
                && view.detail().summary.status == ThreadStatus::Idle
        })
    })
    .await;
    assert_eq!(
        state
            .workspace
            .thread_summary(&thread_id)
            .map(|summary| summary.status),
        Some(ThreadStatus::Idle)
    );
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario covers out-of-order summary/live events and closing the view"
)]
async fn stale_live_event_does_not_overwrite_summary_after_close() {
    let thread_id = ThreadId::new();
    let mut thread = sample_thread(thread_id.clone(), "Working");
    thread.status = ThreadStatus::Working;
    let mut data = ServerData::new(thread);
    data.thread_mut(&thread_id).detail.summary.status = ThreadStatus::Working;
    let mut server = TestServer::start(data);
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    let control = server.next_connection().await;
    client
        .open_thread(thread_id.clone())
        .await
        .expect("open thread");
    wait_for(&client, |state| {
        state.workspace.thread(&thread_id).is_some()
    })
    .await;

    let mut idle = sample_thread(thread_id.clone(), "Working");
    idle.status = ThreadStatus::Idle;
    control
        .push(Event::ThreadSummaryUpserted(idle.clone()))
        .await;
    let state = wait_for(&client, |state| {
        state
            .workspace
            .thread_summary(&thread_id)
            .is_some_and(|summary| summary.status == ThreadStatus::Idle)
    })
    .await;
    assert_eq!(
        state
            .workspace
            .thread(&thread_id)
            .map(|view| view.detail().summary.status),
        Some(ThreadStatus::Working),
        "summary ownership leaves the loaded view's live status untouched"
    );

    control
        .push_thread(
            &thread_id,
            ThreadEvent::Live {
                state: ThreadLiveState::Working,
                presence: HarnessPresence::Opening,
                available_options: None,
                commands: None,
            },
        )
        .await;
    let state = wait_for(&client, |state| {
        state.workspace.thread(&thread_id).is_some_and(|view| {
            view.detail().summary.status == ThreadStatus::Working
                && view.detail().presence == HarnessPresence::Opening
        })
    })
    .await;
    assert_eq!(
        state
            .workspace
            .thread_summary(&thread_id)
            .map(|summary| summary.status),
        Some(ThreadStatus::Idle),
        "an older live event never rewrites the workspace summary"
    );

    client
        .close_thread(thread_id.clone())
        .await
        .expect("close thread");
    let state = wait_for(&client, |state| {
        state.workspace.thread(&thread_id).is_none()
    })
    .await;
    assert_eq!(
        state
            .workspace
            .thread_summary(&thread_id)
            .map(|summary| summary.status),
        Some(ThreadStatus::Idle),
        "the sidebar summary keeps its workspace-owned status after close"
    );
}

const fn is_refetch(request: &Request) -> bool {
    matches!(
        request,
        Request::WorkspaceSnapshot(methods::WorkspaceSnapshot)
            | Request::ThreadGet(_)
            | Request::ThreadSubscribe(_)
    )
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario covers summary upserts, harness changes, and removals"
)]
async fn targeted_workspace_events_apply_in_place_without_refetch() {
    let thread_id = ThreadId::new();
    let thread = sample_thread(thread_id.clone(), "Before");
    let mut data = ServerData::new(thread);
    let question = Question::Form {
        id: viz_client::protocol::RequestId::new(),
        message: "Approve?".into(),
        fields: Vec::new(),
    };
    let live_options = sample_harness().options;
    let live_commands = vec![SlashCommand {
        name: "plan".into(),
        description: Some("Plan work".into()),
    }];
    let running = sample_turn(&thread_id, TurnId::new(), 1, TurnStatus::Running, "run");
    let mut detail = sample_detail(sample_thread(thread_id.clone(), "Before"));
    detail.summary.status = ThreadStatus::WaitingQuestion;
    detail.available_options = live_options.clone();
    detail.commands = live_commands.clone();
    detail.pending_question = Some(question.clone());
    detail.running_turn = Some(running.clone());
    detail.presence = HarnessPresence::Opening;
    data.thread_mut(&thread_id).detail = detail;
    let (log_tx, mut log_rx) = mpsc::unbounded_channel();
    data.log = Some(log_tx);
    let mut server = TestServer::start(data);
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    let control = server.next_connection().await;
    client
        .open_thread(thread_id.clone())
        .await
        .expect("open thread");
    wait_for(&client, |state| {
        state.workspace.thread(&thread_id).is_some()
    })
    .await;
    let state = wait_for(&client, |state| {
        state
            .workspace
            .thread_summary(&thread_id)
            .is_some_and(|summary| summary.status == ThreadStatus::WaitingQuestion)
    })
    .await;
    assert_eq!(
        state
            .workspace
            .thread_summary(&thread_id)
            .map(|summary| summary.status),
        Some(ThreadStatus::WaitingQuestion),
        "the baseline reconciles the workspace summary"
    );
    let _ = drain_requests(&mut log_rx);

    let mut renamed = sample_thread(thread_id.clone(), "Renamed");
    renamed.status = ThreadStatus::Working;
    control
        .push(Event::ThreadSummaryUpserted(renamed.clone()))
        .await;
    let third_id = ThreadId::new();
    control
        .push(Event::ThreadSummaryUpserted(sample_thread(
            third_id.clone(),
            "Third",
        )))
        .await;
    let mut harness = sample_harness();
    harness.name = "Echo v2".into();
    control
        .push(Event::HarnessesChanged {
            harnesses: vec![harness.clone()],
        })
        .await;
    let state = wait_for(&client, |state| {
        state.workspace.thread_summary(&third_id).is_some()
            && state
                .workspace
                .harnesses()
                .first()
                .map(|info| info.name.as_str())
                == Some("Echo v2")
    })
    .await;
    assert_eq!(state.workspace.thread_summary(&thread_id), Some(&renamed));
    assert_eq!(
        state
            .workspace
            .thread(&thread_id)
            .map(|view| view.detail().summary.clone()),
        Some(viz_client::protocol::ThreadSummary {
            status: ThreadStatus::WaitingQuestion,
            ..renamed.clone()
        }),
        "the loaded view keeps its live status while updating metadata in place"
    );
    let live = state.workspace.thread(&thread_id).expect("view");
    assert_eq!(live.detail().available_options, live_options);
    assert_eq!(live.detail().commands, live_commands);
    assert_eq!(live.detail().pending_question.as_ref(), Some(&question));
    assert_eq!(live.detail().running_turn.as_ref(), Some(&running));
    assert_eq!(live.detail().presence, HarnessPresence::Opening);

    control
        .push(Event::ThreadRemoved {
            id: third_id.clone(),
        })
        .await;
    let state = wait_for(&client, |state| {
        state.workspace.thread_summary(&third_id).is_none()
    })
    .await;
    assert!(state.workspace.thread(&thread_id).is_some());
    control
        .push(Event::ThreadRemoved {
            id: thread_id.clone(),
        })
        .await;
    let state = wait_for(&client, |state| {
        state.workspace.thread(&thread_id).is_none()
            && state.workspace.thread_summary(&thread_id).is_none()
    })
    .await;
    assert!(state.workspace.snapshot().is_some());
    let refetches: Vec<_> = drain_requests(&mut log_rx)
        .into_iter()
        .filter(is_refetch)
        .collect();
    assert!(
        refetches.is_empty(),
        "targeted events must not refetch: {refetches:?}"
    );
}

#[tokio::test]
async fn workspace_invalidated_refetches_snapshot_and_loaded_details() {
    let thread_id = ThreadId::new();
    let thread = sample_thread(thread_id.clone(), "Before");
    let data = ServerData::new(thread);
    let mut server = TestServer::start(data.clone());
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    let control = server.next_connection().await;
    client
        .open_thread(thread_id.clone())
        .await
        .expect("open thread");
    wait_for(&client, |state| {
        state.workspace.thread(&thread_id).is_some()
    })
    .await;

    let third_id = ThreadId::new();
    let renamed = sample_thread(thread_id.clone(), "Renamed");
    let mut detail = sample_detail(renamed.clone());
    detail.commands = vec![SlashCommand {
        name: "review".into(),
        description: None,
    }];
    let mut updated = data;
    updated.snapshot = sample_snapshot(
        vec![renamed, sample_thread(third_id.clone(), "Third")],
        Vec::new(),
    );
    updated.thread_mut(&thread_id).detail = detail.clone();
    server.update(updated);
    control.push(Event::WorkspaceInvalidated).await;

    let state = wait_for(&client, |state| {
        state.workspace.thread_summary(&third_id).is_some()
            && state
                .workspace
                .thread(&thread_id)
                .is_some_and(|view| view.detail().commands == detail.commands)
    })
    .await;
    assert_eq!(
        state
            .workspace
            .thread_summary(&thread_id)
            .map(|summary| summary.title.as_str()),
        Some("Renamed")
    );
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario covers stale, foreign, in-order, and gapped revisions"
)]
async fn thread_events_filter_by_subscription_and_resubscribe_on_gap() {
    let thread_id = ThreadId::new();
    let other_id = ThreadId::new();
    let turn_id = TurnId::new();
    let entries: Vec<Entry> = (1..=6)
        .map(|seq| text_entry(seq, &thread_id, &turn_id, &format!("entry {seq}")))
        .collect();
    let mut data = ServerData::new(sample_thread(thread_id.clone(), "Synced"));
    data.add_thread(sample_thread(other_id.clone(), "Other"));
    data.set_page(&thread_id, vec![entries[0].clone()], Vec::new());
    let (log_tx, mut log_rx) = mpsc::unbounded_channel();
    data.log = Some(log_tx);
    let mut server = TestServer::start(data.clone());
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    let control = server.next_connection().await;
    for id in [&thread_id, &other_id] {
        client.open_thread(id.clone()).await.expect("open thread");
    }
    wait_for(&client, |state| {
        state.workspace.thread(&thread_id).is_some() && state.workspace.thread(&other_id).is_some()
    })
    .await;
    let baseline = control.sync_point(&thread_id);
    let at = |revision| support::SyncPoint {
        subscription_id: baseline.subscription_id.clone(),
        revision,
    };
    let upsert = |index: usize| ThreadEvent::EntryUpserted {
        entry: entries[index].clone(),
    };
    let seqs = |state: &viz_client::ClientState| {
        state
            .workspace
            .thread(&thread_id)
            .map(|view| {
                view.entries()
                    .iter()
                    .map(|entry| entry.seq)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    };

    control.push_thread_at(&thread_id, at(1), upsert(1)).await;
    // A replayed revision and a foreign subscription are both ignored.
    control.push_thread_at(&thread_id, at(1), upsert(2)).await;
    control
        .push_thread_at(
            &thread_id,
            support::SyncPoint {
                subscription_id: viz_client::protocol::SubscriptionId::new(),
                revision: 2,
            },
            upsert(3),
        )
        .await;
    control.push_thread_at(&thread_id, at(2), upsert(4)).await;
    let state = wait_for(&client, |state| seqs(state).len() == 3).await;
    assert_eq!(seqs(&state), vec![1, 2, 5]);
    let _ = drain_requests(&mut log_rx);

    // A skipped revision resubscribes just this thread onto the new baseline.
    // Old-subscription events queued behind the gap are ignored without
    // triggering another resubscribe.
    let mut recovered = data;
    recovered.set_page(&thread_id, entries.clone(), Vec::new());
    recovered.thread_mut(&thread_id).revision = 40;
    let (subscribe_gate_tx, subscribe_gate_rx) = watch::channel(false);
    recovered.subscribe_gate = Some(subscribe_gate_rx);
    server.update(recovered);
    control.push_thread_at(&thread_id, at(4), upsert(5)).await;
    let resubscribe = wait_request_matching(&mut log_rx, |request| {
        matches!(
            request,
            Request::ThreadSubscribe(methods::ThreadSubscribe { id }) if id == &thread_id
        )
    })
    .await;
    assert!(matches!(resubscribe, Request::ThreadSubscribe(_)));
    let mut stale_first = entries[0].clone();
    stale_first.data = EntryData::Text {
        text: "stale old".into(),
    };
    let mut stale_second = entries[1].clone();
    stale_second.data = EntryData::Text {
        text: "stale old two".into(),
    };
    control
        .push_thread_at(
            &thread_id,
            at(5),
            ThreadEvent::EntryUpserted { entry: stale_first },
        )
        .await;
    control
        .push_thread_at(
            &thread_id,
            at(6),
            ThreadEvent::EntryUpserted {
                entry: stale_second,
            },
        )
        .await;
    let _sent = subscribe_gate_tx.send(true);
    let state = wait_for(&client, |state| seqs(state).len() == 6).await;
    assert_eq!(seqs(&state), vec![1, 2, 3, 4, 5, 6]);
    let resubscribed = control.sync_point(&thread_id);
    assert_ne!(resubscribed.subscription_id, baseline.subscription_id);
    assert_eq!(resubscribed.revision, 40);
    let seventh = text_entry(7, &thread_id, &turn_id, "entry 7");
    control
        .push_thread_at(
            &thread_id,
            support::SyncPoint {
                subscription_id: resubscribed.subscription_id,
                revision: 41,
            },
            ThreadEvent::EntryUpserted { entry: seventh },
        )
        .await;
    let other_entry = sample_entry(
        1,
        EntryId::new(),
        other_id.clone(),
        None,
        EntryData::Text {
            text: "other new".into(),
        },
    );
    control
        .push_thread(&other_id, ThreadEvent::EntryUpserted { entry: other_entry })
        .await;
    let state = wait_for(&client, |state| {
        seqs(state) == vec![1, 2, 3, 4, 5, 6, 7]
            && state
                .workspace
                .thread(&other_id)
                .is_some_and(|view| view.entries().len() == 1)
    })
    .await;
    let view = state.workspace.thread(&thread_id).expect("view");
    assert_eq!(view.entries()[0].data, entries[0].data);
    let refetches: Vec<_> = drain_requests(&mut log_rx)
        .into_iter()
        .filter(is_refetch)
        .collect();
    assert!(
        refetches.is_empty(),
        "old-subscription events must not resubscribe again: {refetches:?}"
    );
}

#[tokio::test]
async fn subscribe_baseline_installs_inline_overlay() {
    let thread_id = ThreadId::new();
    let live_id = EntryId::new();
    let mut data = ServerData::new(sample_thread(thread_id.clone(), "Overlay"));
    data.thread_mut(&thread_id).overlay = Some(viz_client::protocol::StreamOverlay {
        entry_id: live_id.clone(),
        kind: DeltaKind::Text,
        text: "partial".into(),
    });
    let mut server = TestServer::start(data);
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    let control = server.next_connection().await;
    client
        .open_thread(thread_id.clone())
        .await
        .expect("open thread");
    let overlay_text = |state: &viz_client::ClientState| {
        state
            .workspace
            .thread(&thread_id)
            .and_then(|view| view.overlay().get(&live_id))
            .map(|entry| entry.text(DeltaKind::Text).to_owned())
    };
    let state = wait_for(&client, |state| overlay_text(state).is_some()).await;
    assert_eq!(overlay_text(&state).as_deref(), Some("partial"));

    control
        .push_thread(
            &thread_id,
            ThreadEvent::StreamDelta {
                entry_id: live_id.clone(),
                kind: DeltaKind::Text,
                chunk: " more".into(),
            },
        )
        .await;
    let state = wait_for(&client, |state| {
        overlay_text(state).as_deref() == Some("partial more")
    })
    .await;
    assert_eq!(overlay_text(&state).as_deref(), Some("partial more"));
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario covers disconnect, reconnect snapshot refetch, and resubscription"
)]
async fn reconnect_refetches_snapshot_and_resubscribes_open_threads() {
    let thread_id = ThreadId::new();
    let turn_id = TurnId::new();
    let first = text_entry(1, &thread_id, &turn_id, "before");
    let thread = sample_thread(thread_id.clone(), "Before");
    let mut data = ServerData::new(thread);
    data.set_page(
        &thread_id,
        vec![first.clone()],
        vec![sample_turn(
            &thread_id,
            turn_id.clone(),
            1,
            TurnStatus::Completed,
            "before",
        )],
    );
    let mut server = TestServer::start(data.clone());
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    let first_control = server.next_connection().await;
    client
        .open_thread(thread_id.clone())
        .await
        .expect("open thread");
    wait_for(&client, |state| {
        state
            .workspace
            .thread(&thread_id)
            .is_some_and(|view| view.entries().len() == 1)
    })
    .await;
    let live_id = EntryId::new();
    first_control
        .push_thread(
            &thread_id,
            ThreadEvent::StreamDelta {
                entry_id: live_id,
                kind: DeltaKind::Text,
                chunk: "partial".into(),
            },
        )
        .await;
    wait_for(&client, |state| {
        state
            .workspace
            .thread(&thread_id)
            .is_some_and(|view| !view.overlay().is_empty())
    })
    .await;

    let after = sample_thread(thread_id.clone(), "After");
    let second = text_entry(2, &thread_id, &turn_id, "after");
    let (log_tx, mut log_rx) = mpsc::unbounded_channel();
    let mut updated = data;
    updated.snapshot = sample_snapshot(vec![after.clone()], Vec::new());
    updated.thread_mut(&thread_id).detail = sample_detail(after);
    updated.set_page(
        &thread_id,
        vec![first, second],
        vec![sample_turn(
            &thread_id,
            turn_id,
            2,
            TurnStatus::Running,
            "after",
        )],
    );
    updated.log = Some(log_tx);
    server.update(updated);
    first_control.disconnect();

    let state = wait_for(&client, |state| {
        state
            .workspace
            .thread_summary(&thread_id)
            .is_some_and(|summary| summary.title == "After")
            && state
                .workspace
                .thread(&thread_id)
                .is_some_and(|view| view.entries().len() == 2 && view.overlay().is_empty())
    })
    .await;
    assert!(matches!(
        state.connection,
        ConnectionStatus::Connected { .. }
    ));
    let _second_control = server.next_connection().await;
    let requests = drain_requests(&mut log_rx);
    assert!(requests.iter().any(|request| matches!(
        request,
        Request::ThreadSubscribe(methods::ThreadSubscribe { id }) if id == &thread_id
    )));
    assert!(
        !requests
            .iter()
            .any(|request| matches!(request, Request::ThreadGet(methods::ThreadGet { .. })))
    );
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario covers reconnect, failed resubscribe notice, and sibling retention"
)]
async fn reconnect_unloads_failed_subscription_without_dropping_siblings() {
    let first_id = ThreadId::new();
    let second_id = ThreadId::new();
    let mut ids = [first_id.clone(), second_id.clone()];
    ids.sort();
    let failed_id = ids[0].clone();
    let surviving_id = ids[1].clone();

    let first = sample_thread(first_id.clone(), "First");
    let second = sample_thread(second_id.clone(), "Second");
    let mut data = ServerData::new(first.clone());
    data.add_thread(second.clone());
    let mut server = TestServer::start(data.clone());
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    let first_control = server.next_connection().await;
    let mut notices = client.subscribe_notices();
    client
        .open_thread(first_id.clone())
        .await
        .expect("open first");
    client
        .open_thread(second_id.clone())
        .await
        .expect("open second");
    wait_for(&client, |state| {
        state.workspace.thread(&first_id).is_some() && state.workspace.thread(&second_id).is_some()
    })
    .await;

    let mut updated = data;
    updated.snapshot = sample_snapshot(
        vec![
            sample_thread(first_id.clone(), "First"),
            sample_thread(second_id.clone(), "Second refreshed"),
        ],
        Vec::new(),
    );
    updated.thread_mut(&surviving_id).detail =
        sample_detail(sample_thread(second_id.clone(), "Second refreshed"));
    updated
        .subscribe_errors
        .insert(failed_id.clone(), RpcError::unavailable("subscribe failed"));
    server.update(updated);
    first_control.disconnect();

    let _failed_connection = server.next_connection().await;
    let state = wait_for(&client, |state| {
        matches!(state.connection, ConnectionStatus::Connected { .. })
            && state.workspace.thread(&failed_id).is_none()
            && state
                .workspace
                .thread(&surviving_id)
                .is_some_and(|view| view.detail().summary.title == "Second refreshed")
    })
    .await;
    assert!(matches!(
        state.connection,
        ConnectionStatus::Connected { .. }
    ));
    let notice = tokio::time::timeout(Duration::from_secs(2), notices.recv())
        .await
        .expect("notice before timeout")
        .expect("notice channel open");
    assert_eq!(notice.thread_id, Some(failed_id));
    assert_eq!(notice.level, NoticeLevel::Warning);
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario verifies background invalidation refresh plus independent per-thread detail failures"
)]
async fn workspace_invalidated_refreshes_in_background_and_isolates_thread_failures() {
    let first_id = ThreadId::new();
    let second_id = ThreadId::new();
    let third_id = ThreadId::new();
    let turn_id = TurnId::new();
    let first = text_entry(1, &first_id, &turn_id, "before");
    let mut data = ServerData::new(sample_thread(first_id.clone(), "Before"));
    data.add_thread(sample_thread(second_id.clone(), "Second"));
    data.add_thread(sample_thread(third_id.clone(), "Third"));
    data.set_page(
        &first_id,
        vec![first],
        vec![sample_turn(
            &first_id,
            turn_id,
            1,
            TurnStatus::Completed,
            "before",
        )],
    );
    let (log_tx, mut log_rx) = mpsc::unbounded_channel();
    data.log = Some(log_tx);
    let mut server = TestServer::start(data.clone());
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    let control = server.next_connection().await;
    for id in [&first_id, &second_id, &third_id] {
        client.open_thread(id.clone()).await.expect("open thread");
    }
    wait_for(&client, |state| {
        state.workspace.thread(&first_id).is_some()
            && state.workspace.thread(&second_id).is_some()
            && state.workspace.thread(&third_id).is_some()
    })
    .await;
    let _ = drain_requests(&mut log_rx);

    let after = sample_thread(first_id.clone(), "After");
    let mut detail = sample_detail(after.clone());
    detail.commands = vec![SlashCommand {
        name: "review".into(),
        description: None,
    }];
    let (snapshot_gate_tx, snapshot_gate_rx) = watch::channel(false);
    let mut recovered = data;
    recovered.snapshot = sample_snapshot(
        vec![
            after.clone(),
            sample_thread(second_id.clone(), "Second"),
            sample_thread(third_id.clone(), "Third"),
        ],
        Vec::new(),
    );
    recovered.thread_mut(&first_id).detail = detail.clone();
    recovered
        .thread_get_errors
        .insert(second_id.clone(), RpcError::not_found("deleted"));
    recovered.thread_get_errors.insert(
        third_id.clone(),
        RpcError::unavailable("temporarily unavailable"),
    );
    recovered.snapshot_gate = Some(snapshot_gate_rx);
    server.update(recovered);
    control.push(Event::WorkspaceInvalidated).await;
    wait_request(&mut log_rx, |request| {
        matches!(
            request,
            Request::WorkspaceSnapshot(methods::WorkspaceSnapshot)
        )
    })
    .await;

    let live_id = EntryId::new();
    control
        .push_thread(
            &first_id,
            ThreadEvent::StreamDelta {
                entry_id: live_id.clone(),
                kind: DeltaKind::Text,
                chunk: "while refreshing".into(),
            },
        )
        .await;
    tokio::time::timeout(
        Duration::from_secs(2),
        wait_for(&client, |state| {
            state
                .workspace
                .thread(&first_id)
                .is_some_and(|view| view.overlay().get(&live_id).is_some())
        }),
    )
    .await
    .expect("events while workspace refresh pending");
    tokio::time::timeout(Duration::from_secs(2), client.stop(first_id.clone()))
        .await
        .expect("command while workspace refresh pending")
        .expect("stop ok");

    let _sent = snapshot_gate_tx.send(true);
    let state = wait_for(&client, |state| {
        matches!(state.connection, ConnectionStatus::Connected { .. })
            && state
                .workspace
                .thread_summary(&first_id)
                .is_some_and(|summary| summary.title == "After")
            && state
                .workspace
                .thread(&first_id)
                .is_some_and(|view| view.detail().commands == detail.commands)
            && state.workspace.thread(&second_id).is_none()
    })
    .await;
    assert!(state.workspace.thread(&first_id).is_some());
    assert!(
        state.workspace.thread(&third_id).is_some(),
        "transient per-thread detail failure must not unload the thread"
    );
}

#[tokio::test]
async fn pending_rpc_does_not_block_streaming_or_stop() {
    let thread_id = ThreadId::new();
    let thread = sample_thread(thread_id.clone(), "Rpc");
    let (wait_gate_tx, wait_gate_rx) = watch::channel(false);
    let mut data = ServerData::new(thread);
    data.wait_gate = Some(wait_gate_rx);
    let (log_tx, mut log_rx) = mpsc::unbounded_channel();
    data.log = Some(log_tx);
    let mut server = TestServer::start(data);
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    let control = server.next_connection().await;
    client
        .open_thread(thread_id.clone())
        .await
        .expect("open thread");
    wait_for(&client, |state| {
        state.workspace.thread(&thread_id).is_some()
    })
    .await;
    let wait_client = client.clone();
    let wait_thread = thread_id.clone();
    let wait_task = tokio::spawn(async move {
        wait_client
            .call(methods::ThreadWait {
                id: wait_thread,
                timeout_ms: None,
            })
            .await
    });
    wait_request(&mut log_rx, |request| {
        matches!(request, Request::ThreadWait(methods::ThreadWait { .. }))
    })
    .await;
    let live_id = EntryId::new();
    control
        .push_thread(
            &thread_id,
            ThreadEvent::StreamDelta {
                entry_id: live_id.clone(),
                kind: DeltaKind::Text,
                chunk: "streaming".into(),
            },
        )
        .await;
    wait_for(&client, |state| {
        state
            .workspace
            .thread(&thread_id)
            .is_some_and(|view| view.overlay().get(&live_id).is_some())
    })
    .await;
    client
        .stop(thread_id.clone())
        .await
        .expect("stop while rpc pending");
    let _sent = wait_gate_tx.send(true);
    let outcome = wait_task.await.expect("wait task").expect("wait response");
    assert_eq!(outcome, WaitOutcome::Timeout);
}

#[tokio::test]
async fn repo_groups_order_pinned_then_recent_with_basename_labels() {
    let pinned_with_threads = "/work/pinned".to_owned();
    let pinned_empty = "/work/empty".to_owned();
    let recent_repo = "/work/recent".to_owned();
    let old_repo = "/work/old".to_owned();

    let mut recent_old = sample_thread(ThreadId::new(), "Recent old");
    recent_old.repo = recent_repo.clone();
    recent_old.updated_at = 100;
    let mut recent_new = sample_thread(ThreadId::new(), "Recent new");
    recent_new.repo = recent_repo.clone();
    recent_new.updated_at = 300;
    let mut old = sample_thread(ThreadId::new(), "Old");
    old.repo = old_repo.clone();
    old.updated_at = 200;
    let mut pinned_thread = sample_thread(ThreadId::new(), "Pinned");
    pinned_thread.repo = pinned_with_threads.clone();
    pinned_thread.updated_at = 50;

    let mut data = ServerData::new(pinned_thread.clone());
    let mut snapshot = sample_snapshot(
        vec![recent_old.clone(), old, recent_new.clone(), pinned_thread],
        Vec::new(),
    );
    snapshot.pinned_repos = vec![pinned_with_threads.clone(), pinned_empty.clone()];
    data.snapshot = snapshot;
    let server = TestServer::start(data);
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    let state = client.snapshot();
    let groups = state.workspace.repo_groups();
    assert_eq!(
        groups.iter().map(|group| group.repo).collect::<Vec<_>>(),
        vec![
            pinned_with_threads.as_str(),
            pinned_empty.as_str(),
            recent_repo.as_str(),
            old_repo.as_str(),
        ]
    );
    assert!(groups[0].pinned);
    assert_eq!(groups[0].label, "pinned");
    assert_eq!(groups[0].threads.len(), 1);
    assert!(groups[1].pinned);
    assert_eq!(groups[1].label, "empty");
    assert_eq!(groups[1].threads.len(), 0);
    assert!(!groups[2].pinned);
    assert_eq!(groups[2].label, "recent");
    assert_eq!(
        groups[2]
            .threads
            .iter()
            .map(|thread| thread.id.clone())
            .collect::<Vec<_>>(),
        vec![recent_new.id, recent_old.id]
    );
    assert!(!groups[3].pinned);
    assert_eq!(groups[3].label, "old");
}

#[tokio::test]
async fn running_turn_preserves_overlay_until_completion() {
    let thread_id = ThreadId::new();
    let running_id = TurnId::new();
    let running = sample_turn(
        &thread_id,
        running_id.clone(),
        1,
        TurnStatus::Running,
        "running",
    );
    let thread = sample_thread(thread_id.clone(), "Overlay");
    let mut detail = sample_detail(thread.clone());
    detail.running_turn = Some(running.clone());
    let mut data = ServerData::new(thread);
    data.thread_mut(&thread_id).detail = detail;
    data.set_page(&thread_id, Vec::new(), vec![running.clone()]);
    let mut server = TestServer::start(data);
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    let control = server.next_connection().await;
    client
        .open_thread(thread_id.clone())
        .await
        .expect("open thread");
    wait_for(&client, |state| {
        state.workspace.thread(&thread_id).is_some()
    })
    .await;
    let live_id = EntryId::new();
    control
        .push_thread(
            &thread_id,
            ThreadEvent::StreamDelta {
                entry_id: live_id.clone(),
                kind: DeltaKind::Text,
                chunk: "live".into(),
            },
        )
        .await;
    wait_for(&client, |state| {
        state
            .workspace
            .thread(&thread_id)
            .is_some_and(|view| view.overlay().get(&live_id).is_some())
    })
    .await;
    let mut done = running;
    done.status = TurnStatus::Completed;
    done.ended_at = Some(1_700_000_002_000);
    control
        .push_thread(&thread_id, ThreadEvent::TurnUpserted { turn: done })
        .await;
    wait_for(&client, |state| {
        state
            .workspace
            .thread(&thread_id)
            .is_some_and(|view| view.detail().running_turn.is_none() && view.overlay().is_empty())
    })
    .await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario verifies unsubscribe boundary draining, other-thread event preservation, and idempotent reopen"
)]
async fn rapid_close_reopen_discards_buffered_events_before_baseline() {
    let closing_id = ThreadId::new();
    let other_id = ThreadId::new();
    let closing_turn = TurnId::new();
    let other_turn = TurnId::new();
    let closing_entry = text_entry(1, &closing_id, &closing_turn, "closing");
    let other_entry = text_entry(1, &other_id, &other_turn, "other");
    let closing = sample_thread(closing_id.clone(), "Closing");
    let other = sample_thread(other_id.clone(), "Other");
    let mut data = ServerData::new(closing);
    data.add_thread(other);
    data.set_page(
        &closing_id,
        vec![closing_entry.clone()],
        vec![sample_turn(
            &closing_id,
            closing_turn,
            1,
            TurnStatus::Running,
            "closing",
        )],
    );
    data.set_page(
        &other_id,
        vec![other_entry],
        vec![sample_turn(
            &other_id,
            other_turn.clone(),
            1,
            TurnStatus::Running,
            "other",
        )],
    );
    let (log_tx, mut log_rx) = mpsc::unbounded_channel();
    data.log = Some(log_tx);
    let mut server = TestServer::start(data.clone());
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    let control = server.next_connection().await;
    client
        .open_thread(closing_id.clone())
        .await
        .expect("open closing");
    client
        .open_thread(other_id.clone())
        .await
        .expect("open other");
    wait_for(&client, |state| {
        state.workspace.thread(&closing_id).is_some() && state.workspace.thread(&other_id).is_some()
    })
    .await;

    let (unsubscribe_tx, unsubscribe_rx) = watch::channel(false);
    let mut gated = data;
    gated.unsubscribe_gate = Some(unsubscribe_rx);
    server.update(gated);
    let close_client = client.clone();
    let close_id = closing_id.clone();
    let close_task = tokio::spawn(async move { close_client.close_thread(close_id).await });
    wait_request(
        &mut log_rx,
        |request| matches!(request, Request::ThreadUnsubscribe(methods::ThreadUnsubscribe { id }) if id == &closing_id),
    )
    .await;
    let old_live = EntryId::new();
    control
        .push_thread(
            &closing_id,
            ThreadEvent::StreamDelta {
                entry_id: old_live,
                kind: DeltaKind::Text,
                chunk: "stale".into(),
            },
        )
        .await;
    let other_new = text_entry(2, &other_id, &other_turn, "other update");
    control
        .push_thread(&other_id, ThreadEvent::EntryUpserted { entry: other_new })
        .await;
    let _sent = unsubscribe_tx.send(true);
    close_task.await.expect("close task").expect("close ok");

    wait_for(&client, |state| {
        state
            .workspace
            .thread(&other_id)
            .is_some_and(|view| view.entries().len() == 2)
    })
    .await;
    client
        .open_thread(closing_id.clone())
        .await
        .expect("reopen closing");
    let state = wait_for(&client, |state| {
        state.workspace.thread(&closing_id).is_some()
    })
    .await;
    {
        let view = state.workspace.thread(&closing_id).expect("view");
        assert_eq!(view.entries().len(), 1);
        assert!(view.overlay().is_empty());
    }
    let _ = drain_requests(&mut log_rx);
    client
        .open_thread(closing_id.clone())
        .await
        .expect("repeat open");
    let requests = drain_requests(&mut log_rx);
    assert!(!requests.iter().any(|request| matches!(
        request,
        Request::ThreadSubscribe(methods::ThreadSubscribe { id }) if id == &closing_id
    )));
}

fn sample_subscription(used_percent: f32) -> SubscriptionUsage {
    SubscriptionUsage {
        provider: SubscriptionProvider::Claude,
        plan: Some("max".into()),
        status: UsageStatus::Available,
        windows: vec![UsageWindow {
            kind: UsageWindowKind::Session,
            label: "5h".into(),
            used_percent,
            window_mins: Some(300),
            resets_at: Some(1_800_000_000_000),
        }],
        checked_at: Some(1_700_000_000_000),
    }
}

#[tokio::test]
async fn subscriptions_snapshot_event_and_refresh() {
    let thread = sample_thread(ThreadId::new(), "Usage");
    let mut data = ServerData::new(thread);
    let initial = sample_subscription(10.0);
    data.snapshot.subscriptions = vec![initial.clone()];
    let mut server = TestServer::start(data.clone());
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    let control = server.next_connection().await;
    let state = wait_for(&client, |state| !state.workspace.subscriptions().is_empty()).await;
    assert_eq!(state.workspace.subscriptions(), [initial]);

    let updated = sample_subscription(55.0);
    control
        .push(Event::SubscriptionsChanged {
            subscriptions: vec![updated.clone()],
        })
        .await;
    let state = wait_for(&client, |state| {
        state
            .workspace
            .subscriptions()
            .first()
            .and_then(|usage| usage.windows.first())
            .is_some_and(|window| (window.used_percent - 55.0).abs() < f32::EPSILON)
    })
    .await;
    assert_eq!(
        state.workspace.subscriptions(),
        std::slice::from_ref(&updated)
    );

    let mut refreshed_data = data;
    refreshed_data.snapshot.subscriptions = vec![updated.clone()];
    server.update(refreshed_data);
    let refreshed = client.refresh_subscriptions().await.expect("refresh");
    assert_eq!(refreshed, vec![updated]);
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario verifies a stalled send decouples events, open_thread, and another RPC"
)]
async fn slow_send_does_not_block_events_open_or_other_rpcs() {
    let first_id = ThreadId::new();
    let second_id = ThreadId::new();
    let turn_id = TurnId::new();
    let started = sample_turn(&first_id, turn_id.clone(), 2, TurnStatus::Running, "slow");
    let mut data = ServerData::new(sample_thread(first_id.clone(), "First"));
    data.add_thread(sample_thread(second_id.clone(), "Second"));
    let (send_gate_tx, send_gate_rx) = watch::channel(false);
    data.send_gate = Some(send_gate_rx);
    data.send_result = Ok(SendOutcome::Started(started));
    let (log_tx, mut log_rx) = mpsc::unbounded_channel();
    data.log = Some(log_tx);
    let mut server = TestServer::start(data);
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    let control = server.next_connection().await;
    client
        .open_thread(first_id.clone())
        .await
        .expect("open first");
    wait_for(&client, |state| state.workspace.thread(&first_id).is_some()).await;

    let send_client = client.clone();
    let send_thread = first_id.clone();
    let send_task = tokio::spawn(async move {
        send_client
            .send(PromptSubmission::new(send_thread, "slow"))
            .await
    });
    wait_request(&mut log_rx, |request| {
        matches!(request, Request::ThreadSend(methods::ThreadSend { .. }))
    })
    .await;

    let live_id = EntryId::new();
    control
        .push_thread(
            &first_id,
            ThreadEvent::StreamDelta {
                entry_id: live_id.clone(),
                kind: DeltaKind::Text,
                chunk: "stream".into(),
            },
        )
        .await;
    control
        .push(Event::ThreadSummaryUpserted(sample_thread(
            first_id.clone(),
            "Renamed",
        )))
        .await;
    tokio::time::timeout(
        Duration::from_secs(2),
        wait_for(&client, |state| {
            state
                .workspace
                .thread(&first_id)
                .is_some_and(|view| view.overlay().get(&live_id).is_some())
                && state
                    .workspace
                    .thread_summary(&first_id)
                    .is_some_and(|summary| summary.title == "Renamed")
        }),
    )
    .await
    .expect("events while send pending");
    tokio::time::timeout(
        Duration::from_secs(2),
        client.open_thread(second_id.clone()),
    )
    .await
    .expect("open while send pending")
    .expect("open second");
    let state = wait_for(&client, |state| {
        state.workspace.thread(&second_id).is_some()
    })
    .await;
    assert!(state.workspace.thread(&second_id).is_some());
    let detail = tokio::time::timeout(
        Duration::from_secs(2),
        client.call(methods::ThreadGet {
            id: second_id.clone(),
        }),
    )
    .await
    .expect("rpc while send pending")
    .expect("thread get");
    assert_eq!(detail.summary.title, "Second");
    assert!(!send_task.is_finished(), "send RPC must still be stalled");

    let _sent = send_gate_tx.send(true);
    let outcome = send_task.await.expect("send task").expect("send ok");
    assert_eq!(outcome.turn_id(), &turn_id);
    wait_for(&client, |state| {
        state
            .workspace
            .thread(&first_id)
            .is_some_and(|view| view.turns().iter().any(|turn| turn.id == turn_id))
    })
    .await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario verifies a stalled load_older decouples stream events and RPCs"
)]
async fn slow_load_older_does_not_block_stream_events() {
    let thread_id = ThreadId::new();
    let turn_id = TurnId::new();
    let entries: Vec<Entry> = (1..=4)
        .map(|seq| text_entry(seq, &thread_id, &turn_id, &format!("entry {seq}")))
        .collect();
    let thread = sample_thread(thread_id.clone(), "Paged");
    let mut data = ServerData::new(thread);
    data.page_size = 2;
    let (entries_gate_tx, entries_gate_rx) = watch::channel(false);
    data.entries_gate = Some(entries_gate_rx);
    data.set_page(
        &thread_id,
        entries,
        vec![sample_turn(
            &thread_id,
            turn_id.clone(),
            1,
            TurnStatus::Running,
            "paged",
        )],
    );
    let (log_tx, mut log_rx) = mpsc::unbounded_channel();
    data.log = Some(log_tx);
    let mut server = TestServer::start(data);
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    let control = server.next_connection().await;
    client
        .open_thread(thread_id.clone())
        .await
        .expect("open thread");
    let state = wait_for(&client, |state| {
        state
            .workspace
            .thread(&thread_id)
            .is_some_and(|view| view.entries().len() == 2 && view.has_more_older())
    })
    .await;
    assert_eq!(
        state
            .workspace
            .thread(&thread_id)
            .expect("view")
            .entries()
            .iter()
            .map(|entry| entry.seq)
            .collect::<Vec<_>>(),
        vec![3, 4]
    );

    let older_client = client.clone();
    let older_thread = thread_id.clone();
    let older_task = tokio::spawn(async move { older_client.load_older(older_thread).await });
    wait_request(&mut log_rx, |request| {
        matches!(
            request,
            Request::ThreadEntries(methods::ThreadEntries { .. })
        )
    })
    .await;

    let live_id = EntryId::new();
    control
        .push_thread(
            &thread_id,
            ThreadEvent::StreamDelta {
                entry_id: live_id.clone(),
                kind: DeltaKind::Text,
                chunk: "live while paging".into(),
            },
        )
        .await;
    tokio::time::timeout(
        Duration::from_secs(2),
        wait_for(&client, |state| {
            state
                .workspace
                .thread(&thread_id)
                .is_some_and(|view| view.overlay().get(&live_id).is_some())
        }),
    )
    .await
    .expect("stream event while load_older pending");
    tokio::time::timeout(Duration::from_secs(2), client.stop(thread_id.clone()))
        .await
        .expect("stop while load_older pending")
        .expect("stop ok");
    assert!(
        !older_task.is_finished(),
        "load_older RPC must still be stalled"
    );

    let _sent = entries_gate_tx.send(true);
    let has_more = older_task
        .await
        .expect("load_older task")
        .expect("load_older ok");
    assert!(!has_more);
    let state = wait_for(&client, |state| {
        state
            .workspace
            .thread(&thread_id)
            .is_some_and(|view| view.entries().len() == 4)
    })
    .await;
    assert_eq!(
        state
            .workspace
            .thread(&thread_id)
            .expect("view")
            .entries()
            .iter()
            .map(|entry| entry.seq)
            .collect::<Vec<_>>(),
        vec![1, 2, 3, 4]
    );
}

#[tokio::test]
async fn send_steering_outcome_returns_cleanly() {
    let thread_id = ThreadId::new();
    let turn_id = TurnId::new();
    let mut data = ServerData::new(sample_thread(thread_id.clone(), "Steer"));
    data.send_result = Ok(SendOutcome::Steering {
        turn_id: turn_id.clone(),
    });
    let server = TestServer::start(data);
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    client
        .open_thread(thread_id.clone())
        .await
        .expect("open thread");
    wait_for(&client, |state| {
        state.workspace.thread(&thread_id).is_some()
    })
    .await;
    let outcome = client
        .send(PromptSubmission::new(thread_id, "steer"))
        .await
        .expect("steer accepted");
    assert_eq!(outcome, SendOutcome::Steering { turn_id });
}

#[tokio::test]
async fn late_started_send_reply_does_not_downgrade_terminal_turn() {
    let thread_id = ThreadId::new();
    let turn_id = TurnId::new();
    let running = sample_turn(&thread_id, turn_id.clone(), 2, TurnStatus::Running, "race");
    let mut completed = running.clone();
    completed.status = TurnStatus::Completed;
    completed.ended_at = Some(1_700_000_002_000);
    let mut data = ServerData::new(sample_thread(thread_id.clone(), "Race"));
    let (send_gate_tx, send_gate_rx) = watch::channel(false);
    data.send_gate = Some(send_gate_rx);
    data.send_result = Ok(SendOutcome::Started(running));
    let (log_tx, mut log_rx) = mpsc::unbounded_channel();
    data.log = Some(log_tx);
    let mut server = TestServer::start(data);
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    let control = server.next_connection().await;
    client
        .open_thread(thread_id.clone())
        .await
        .expect("open thread");
    wait_for(&client, |state| {
        state.workspace.thread(&thread_id).is_some()
    })
    .await;
    let send_client = client.clone();
    let send_thread = thread_id.clone();
    let send_task = tokio::spawn(async move {
        send_client
            .send(PromptSubmission::new(send_thread, "race"))
            .await
    });
    wait_request(&mut log_rx, |request| {
        matches!(request, Request::ThreadSend(methods::ThreadSend { .. }))
    })
    .await;
    control
        .push_thread(&thread_id, ThreadEvent::TurnUpserted { turn: completed })
        .await;
    wait_for(&client, |state| {
        state.workspace.thread(&thread_id).is_some_and(|view| {
            view.turns()
                .iter()
                .any(|turn| turn.id == turn_id && turn.status == TurnStatus::Completed)
        })
    })
    .await;
    let _sent = send_gate_tx.send(true);
    let outcome = send_task.await.expect("send task").expect("send ok");
    assert_eq!(outcome.turn_id(), &turn_id);
    let state = client.snapshot();
    let view = state.workspace.thread(&thread_id).expect("view");
    assert_eq!(
        view.turns()
            .iter()
            .find(|turn| turn.id == turn_id)
            .map(|turn| turn.status),
        Some(TurnStatus::Completed)
    );
    assert!(view.detail().running_turn.is_none());
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario covers a gated initial subscribe, close, and immediate reopen"
)]
async fn close_during_pending_subscribe_then_reopen_keeps_new_subscription_live() {
    let thread_id = ThreadId::new();
    let mut data = ServerData::new(sample_thread(thread_id.clone(), "Pending"));
    let (first_gate_tx, first_gate_rx) = watch::channel(false);
    data.push_subscribe_gate(first_gate_rx);
    let (log_tx, mut log_rx) = mpsc::unbounded_channel();
    data.log = Some(log_tx);
    let mut server = TestServer::start(data);
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    let control = server.next_connection().await;

    let first_client = client.clone();
    let first_thread = thread_id.clone();
    let first_open = tokio::spawn(async move { first_client.open_thread(first_thread).await });
    let initial = wait_request_matching(&mut log_rx, |request| {
        matches!(
            request,
            Request::ThreadSubscribe(methods::ThreadSubscribe { id }) if id == &thread_id
        )
    })
    .await;
    assert!(matches!(initial, Request::ThreadSubscribe(_)));
    tokio::time::timeout(
        Duration::from_secs(2),
        client.close_thread(thread_id.clone()),
    )
    .await
    .expect("close returns while subscribe is pending")
    .expect("close ok");
    assert!(client.snapshot().workspace.thread(&thread_id).is_none());

    let reopen_client = client.clone();
    let reopen_thread = thread_id.clone();
    let second_open = tokio::spawn(async move { reopen_client.open_thread(reopen_thread).await });
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    let _sent = first_gate_tx.send(true);
    let first_result = tokio::time::timeout(Duration::from_secs(2), first_open)
        .await
        .expect("first open resolves")
        .expect("first join");
    assert!(matches!(
        first_result,
        Err(viz_client::Error::ThreadNotOpen(_))
    ));
    tokio::time::timeout(Duration::from_secs(2), second_open)
        .await
        .expect("second open resolves")
        .expect("second join")
        .expect("second open ok");
    wait_for(&client, |state| {
        state.workspace.thread(&thread_id).is_some()
    })
    .await;
    let requests: Vec<Request> = drain_requests(&mut log_rx)
        .into_iter()
        .filter(|request| {
            matches!(
                request,
                Request::ThreadSubscribe(_) | Request::ThreadUnsubscribe(_)
            )
        })
        .collect();
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert!(matches!(
        &requests[0],
        Request::ThreadUnsubscribe(methods::ThreadUnsubscribe { id }) if id == &thread_id
    ));
    assert!(matches!(
        &requests[1],
        Request::ThreadSubscribe(methods::ThreadSubscribe { id }) if id == &thread_id
    ));

    let live_id = EntryId::new();
    control
        .push_thread(
            &thread_id,
            ThreadEvent::StreamDelta {
                entry_id: live_id.clone(),
                kind: DeltaKind::Text,
                chunk: "live".into(),
            },
        )
        .await;
    wait_for(&client, |state| {
        state
            .workspace
            .thread(&thread_id)
            .is_some_and(|view| view.overlay().get(&live_id).is_some())
    })
    .await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario covers stale pagination after resubscribe and concurrent load_older"
)]
async fn load_older_guards_cursor_and_subscription_across_resubscribe() {
    let thread_id = ThreadId::new();
    let turn_id = TurnId::new();
    let entries: Vec<Entry> = (1..=4)
        .map(|seq| text_entry(seq, &thread_id, &turn_id, &format!("entry {seq}")))
        .collect();
    let mut data = ServerData::new(sample_thread(thread_id.clone(), "Paged"));
    data.page_size = 2;
    data.set_page(
        &thread_id,
        entries,
        vec![sample_turn(
            &thread_id,
            turn_id,
            1,
            TurnStatus::Running,
            "paged",
        )],
    );
    let (entries_gate_tx, entries_gate_rx) = watch::channel(false);
    data.entries_gate = Some(entries_gate_rx);
    let (log_tx, mut log_rx) = mpsc::unbounded_channel();
    data.log = Some(log_tx);
    let mut server = TestServer::start(data.clone());
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    let control = server.next_connection().await;
    client
        .open_thread(thread_id.clone())
        .await
        .expect("open thread");
    let seqs = |state: &viz_client::ClientState| {
        state
            .workspace
            .thread(&thread_id)
            .map(|view| {
                view.entries()
                    .iter()
                    .map(|entry| entry.seq)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    };
    let state = wait_for(&client, |state| {
        state
            .workspace
            .thread(&thread_id)
            .is_some_and(|view| view.entries().len() == 2 && view.has_more_older())
    })
    .await;
    assert_eq!(seqs(&state), vec![3, 4]);
    let thread_rev = state
        .workspace
        .thread(&thread_id)
        .expect("view")
        .thread_rev();
    let _ = drain_requests(&mut log_rx);

    let older_client = client.clone();
    let older_thread = thread_id.clone();
    let older_task = tokio::spawn(async move { older_client.load_older(older_thread).await });
    wait_request(&mut log_rx, |request| {
        matches!(
            request,
            Request::ThreadEntries(methods::ThreadEntries { .. })
        )
    })
    .await;
    let baseline = control.sync_point(&thread_id);
    control
        .push_thread_at(
            &thread_id,
            support::SyncPoint {
                subscription_id: baseline.subscription_id,
                revision: baseline.revision + 2,
            },
            ThreadEvent::EntryUpserted {
                entry: sample_entry(
                    99,
                    EntryId::new(),
                    thread_id.clone(),
                    None,
                    EntryData::Text { text: "gap".into() },
                ),
            },
        )
        .await;
    wait_request(&mut log_rx, |request| {
        matches!(
            request,
            Request::ThreadSubscribe(methods::ThreadSubscribe { id }) if id == &thread_id
        )
    })
    .await;
    wait_for(&client, |state| {
        state
            .workspace
            .thread(&thread_id)
            .is_some_and(|view| view.thread_rev() > thread_rev)
    })
    .await;
    let _sent = entries_gate_tx.send(true);
    let _has_more = older_task
        .await
        .expect("load_older task")
        .expect("load_older ok");
    assert_eq!(
        seqs(&client.snapshot()),
        vec![3, 4],
        "stale prepend after baseline replacement must not mutate entries"
    );

    let (concurrent_gate_tx, concurrent_gate_rx) = watch::channel(false);
    let mut updated = server.snapshot_data();
    updated.entries_gate = Some(concurrent_gate_rx);
    server.update(updated);
    let _ = drain_requests(&mut log_rx);
    let first_client = client.clone();
    let first_thread = thread_id.clone();
    let first = tokio::spawn(async move { first_client.load_older(first_thread).await });
    let second_client = client.clone();
    let second_thread = thread_id.clone();
    let second = tokio::spawn(async move { second_client.load_older(second_thread).await });
    wait_request(&mut log_rx, |request| {
        matches!(
            request,
            Request::ThreadEntries(methods::ThreadEntries { .. })
        )
    })
    .await;
    wait_request(&mut log_rx, |request| {
        matches!(
            request,
            Request::ThreadEntries(methods::ThreadEntries { .. })
        )
    })
    .await;
    let _sent = concurrent_gate_tx.send(true);
    let (first_result, second_result) = tokio::join!(first, second);
    first_result.expect("first join").expect("first load_older");
    second_result
        .expect("second join")
        .expect("second load_older");
    let state = wait_for(&client, |state| {
        state
            .workspace
            .thread(&thread_id)
            .is_some_and(|view| view.entries().len() == 4)
    })
    .await;
    assert_eq!(seqs(&state), vec![1, 2, 3, 4]);
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario disconnects twice while resubscribe is gated and then restores it"
)]
async fn disconnect_during_gated_resubscribe_keeps_thread_loaded_and_restores() {
    let thread_id = ThreadId::new();
    let mut data = ServerData::new(sample_thread(thread_id.clone(), "Guarded"));
    let (log_tx, mut log_rx) = mpsc::unbounded_channel();
    data.log = Some(log_tx);
    let mut server = TestServer::start(data.clone());
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    let first_control = server.next_connection().await;
    client
        .open_thread(thread_id.clone())
        .await
        .expect("open thread");
    wait_for(&client, |state| {
        state.workspace.thread(&thread_id).is_some()
    })
    .await;
    let (gate_tx, gate_rx) = watch::channel(false);
    let mut gated = data;
    gated.subscribe_gate = Some(gate_rx);
    server.update(gated);
    let _ = drain_requests(&mut log_rx);

    first_control.disconnect();
    let second_control = server.next_connection().await;
    wait_request(&mut log_rx, |request| {
        matches!(
            request,
            Request::ThreadSubscribe(methods::ThreadSubscribe { id }) if id == &thread_id
        )
    })
    .await;
    assert!(
        client.snapshot().workspace.thread(&thread_id).is_some(),
        "thread remains loaded while resubscribe is gated"
    );

    let _ = drain_requests(&mut log_rx);
    second_control.disconnect();
    let third_control = server.next_connection().await;
    wait_request(&mut log_rx, |request| {
        matches!(
            request,
            Request::ThreadSubscribe(methods::ThreadSubscribe { id }) if id == &thread_id
        )
    })
    .await;
    let state = wait_for(&client, |state| {
        matches!(state.connection, ConnectionStatus::Connected { .. })
            && state.workspace.thread(&thread_id).is_some()
    })
    .await;
    let thread_rev = state
        .workspace
        .thread(&thread_id)
        .expect("view")
        .thread_rev();
    let _sent = gate_tx.send(true);
    wait_for(&client, |state| {
        state
            .workspace
            .thread(&thread_id)
            .is_some_and(|view| view.thread_rev() > thread_rev)
    })
    .await;
    drop(third_control);
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario verifies sibling progress while a recovery subscription is gated"
)]
async fn sibling_progress_while_recovery_subscribe_is_gated() {
    let first_id = ThreadId::new();
    let second_id = ThreadId::new();
    let mut data = ServerData::new(sample_thread(first_id.clone(), "First"));
    data.add_thread(sample_thread(second_id.clone(), "Second"));
    let (log_tx, mut log_rx) = mpsc::unbounded_channel();
    data.log = Some(log_tx);
    let mut server = TestServer::start(data);
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    let control = server.next_connection().await;
    client
        .open_thread(first_id.clone())
        .await
        .expect("open first");
    client
        .open_thread(second_id.clone())
        .await
        .expect("open second");
    wait_for(&client, |state| {
        state.workspace.thread(&first_id).is_some() && state.workspace.thread(&second_id).is_some()
    })
    .await;
    let _ = drain_requests(&mut log_rx);
    let (gate_tx, gate_rx) = watch::channel(false);
    let mut gated = server.snapshot_data();
    gated.subscribe_gate = Some(gate_rx);
    server.update(gated);
    let baseline = control.sync_point(&first_id);
    control
        .push_thread_at(
            &first_id,
            support::SyncPoint {
                subscription_id: baseline.subscription_id,
                revision: baseline.revision + 2,
            },
            ThreadEvent::EntryUpserted {
                entry: sample_entry(
                    1,
                    EntryId::new(),
                    first_id.clone(),
                    None,
                    EntryData::Text { text: "gap".into() },
                ),
            },
        )
        .await;
    wait_request(&mut log_rx, |request| {
        matches!(
            request,
            Request::ThreadSubscribe(methods::ThreadSubscribe { id }) if id == &first_id
        )
    })
    .await;

    let sibling_entry = sample_entry(
        1,
        EntryId::new(),
        second_id.clone(),
        None,
        EntryData::Text {
            text: "sibling".into(),
        },
    );
    control
        .push_thread(
            &second_id,
            ThreadEvent::EntryUpserted {
                entry: sibling_entry.clone(),
            },
        )
        .await;
    tokio::time::timeout(
        Duration::from_secs(2),
        wait_for(&client, |state| {
            state.workspace.thread(&second_id).is_some_and(|view| {
                view.entries()
                    .iter()
                    .any(|entry| entry.id == sibling_entry.id)
            })
        }),
    )
    .await
    .expect("sibling progress while recovery gated");
    let detail = tokio::time::timeout(
        Duration::from_secs(2),
        client.call(methods::ThreadGet {
            id: second_id.clone(),
        }),
    )
    .await
    .expect("rpc while recovery gated")
    .expect("thread get");
    assert_eq!(detail.summary.title, "Second");

    let first_rev = client
        .snapshot()
        .workspace
        .thread(&first_id)
        .expect("first view")
        .thread_rev();
    let _sent = gate_tx.send(true);
    wait_for(&client, |state| {
        state
            .workspace
            .thread(&first_id)
            .is_some_and(|view| view.thread_rev() > first_rev)
    })
    .await;
}

#[tokio::test]
async fn pending_subscribe_reapplies_newer_summary_upsert() {
    let thread_id = ThreadId::new();
    let mut data = ServerData::new(sample_thread(thread_id.clone(), "Before"));
    let (gate_tx, gate_rx) = watch::channel(false);
    data.push_subscribe_gate(gate_rx);
    let (log_tx, mut log_rx) = mpsc::unbounded_channel();
    data.log = Some(log_tx);
    let mut server = TestServer::start(data);
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    let control = server.next_connection().await;
    let open_client = client.clone();
    let open_thread = thread_id.clone();
    let open_task = tokio::spawn(async move { open_client.open_thread(open_thread).await });
    wait_request(&mut log_rx, |request| {
        matches!(
            request,
            Request::ThreadSubscribe(methods::ThreadSubscribe { id }) if id == &thread_id
        )
    })
    .await;
    let mut renamed = sample_thread(thread_id.clone(), "Renamed");
    renamed.settings.model = Some("deep".into());
    renamed.status = ThreadStatus::Working;
    control
        .push(Event::ThreadSummaryUpserted(renamed.clone()))
        .await;
    wait_for(&client, |state| {
        state
            .workspace
            .thread_summary(&thread_id)
            .is_some_and(|summary| summary.title == "Renamed")
    })
    .await;
    let _sent = gate_tx.send(true);
    tokio::time::timeout(Duration::from_secs(2), open_task)
        .await
        .expect("open resolves")
        .expect("join")
        .expect("open ok");
    let state = wait_for(&client, |state| {
        state.workspace.thread(&thread_id).is_some()
    })
    .await;
    let view = state.workspace.thread(&thread_id).expect("view");
    assert_eq!(view.detail().summary.title, "Renamed");
    assert_eq!(view.detail().summary.settings, renamed.settings);
    assert_eq!(
        state
            .workspace
            .thread_summary(&thread_id)
            .map(|summary| summary.status),
        Some(ThreadStatus::Working)
    );
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario triggers a gated gap recovery and checks open_thread waits"
)]
async fn open_thread_during_gap_recovery_waits_for_recovery() {
    let thread_id = ThreadId::new();
    let mut data = ServerData::new(sample_thread(thread_id.clone(), "Recovering"));
    let (log_tx, mut log_rx) = mpsc::unbounded_channel();
    data.log = Some(log_tx);
    let mut server = TestServer::start(data);
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    let control = server.next_connection().await;
    client
        .open_thread(thread_id.clone())
        .await
        .expect("open thread");
    wait_for(&client, |state| {
        state.workspace.thread(&thread_id).is_some()
    })
    .await;
    let _ = drain_requests(&mut log_rx);
    let (gate_tx, gate_rx) = watch::channel(false);
    let mut gated = server.snapshot_data();
    gated.subscribe_gate = Some(gate_rx);
    server.update(gated);
    let baseline = control.sync_point(&thread_id);
    control
        .push_thread_at(
            &thread_id,
            support::SyncPoint {
                subscription_id: baseline.subscription_id,
                revision: baseline.revision + 2,
            },
            ThreadEvent::EntryUpserted {
                entry: sample_entry(
                    1,
                    EntryId::new(),
                    thread_id.clone(),
                    None,
                    EntryData::Text { text: "gap".into() },
                ),
            },
        )
        .await;
    wait_request(&mut log_rx, |request| {
        matches!(
            request,
            Request::ThreadSubscribe(methods::ThreadSubscribe { id }) if id == &thread_id
        )
    })
    .await;
    let open_client = client.clone();
    let open_thread = thread_id.clone();
    let mut open_task = tokio::spawn(async move { open_client.open_thread(open_thread).await });
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut open_task)
            .await
            .is_err(),
        "open_thread must wait for pending recovery"
    );
    let _sent = gate_tx.send(true);
    tokio::time::timeout(Duration::from_secs(2), open_task)
        .await
        .expect("open resolves")
        .expect("join")
        .expect("open ok");
    assert!(client.snapshot().workspace.thread(&thread_id).is_some());
}

#[tokio::test]
async fn close_with_outstanding_call_resolves_it() {
    let thread_id = ThreadId::new();
    let mut data = ServerData::new(sample_thread(thread_id.clone(), "Shutdown"));
    let (wait_gate_tx, wait_gate_rx) = watch::channel(false);
    data.wait_gate = Some(wait_gate_rx);
    let (log_tx, mut log_rx) = mpsc::unbounded_channel();
    data.log = Some(log_tx);
    let server = TestServer::start(data);
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    let call_client = client.clone();
    let call_thread = thread_id.clone();
    let call_task = tokio::spawn(async move {
        call_client
            .call(methods::ThreadWait {
                id: call_thread,
                timeout_ms: None,
            })
            .await
    });
    wait_request(&mut log_rx, |request| {
        matches!(request, Request::ThreadWait(methods::ThreadWait { .. }))
    })
    .await;
    client.close();
    let result = tokio::time::timeout(Duration::from_secs(2), call_task)
        .await
        .expect("outstanding call returns")
        .expect("call join");
    let _error = result.expect_err("outstanding call must fail after close");
    let _sent = wait_gate_tx.send(true);
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario verifies a late send acknowledgement cannot mutate a replacement baseline"
)]
async fn late_send_reply_does_not_mutate_replacement_baseline() {
    let thread_id = ThreadId::new();
    let turn_id = TurnId::new();
    let running = sample_turn(&thread_id, turn_id.clone(), 2, TurnStatus::Running, "late");
    let mut data = ServerData::new(sample_thread(thread_id.clone(), "Race"));
    let (send_gate_tx, send_gate_rx) = watch::channel(false);
    data.send_gate = Some(send_gate_rx);
    data.send_result = Ok(SendOutcome::Started(running));
    let (log_tx, mut log_rx) = mpsc::unbounded_channel();
    data.log = Some(log_tx);
    let mut server = TestServer::start(data);
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    let control = server.next_connection().await;
    client
        .open_thread(thread_id.clone())
        .await
        .expect("open thread");
    let state = wait_for(&client, |state| {
        state.workspace.thread(&thread_id).is_some()
    })
    .await;
    let thread_rev = state
        .workspace
        .thread(&thread_id)
        .expect("view")
        .thread_rev();
    let _ = drain_requests(&mut log_rx);
    let send_client = client.clone();
    let send_thread = thread_id.clone();
    let send_task = tokio::spawn(async move {
        send_client
            .send(PromptSubmission::new(send_thread, "late"))
            .await
    });
    wait_request(&mut log_rx, |request| {
        matches!(request, Request::ThreadSend(methods::ThreadSend { .. }))
    })
    .await;

    let baseline = control.sync_point(&thread_id);
    control
        .push_thread_at(
            &thread_id,
            support::SyncPoint {
                subscription_id: baseline.subscription_id,
                revision: baseline.revision + 2,
            },
            ThreadEvent::EntryUpserted {
                entry: sample_entry(
                    1,
                    EntryId::new(),
                    thread_id.clone(),
                    None,
                    EntryData::Text { text: "gap".into() },
                ),
            },
        )
        .await;
    wait_for(&client, |state| {
        state
            .workspace
            .thread(&thread_id)
            .is_some_and(|view| view.thread_rev() > thread_rev)
    })
    .await;
    let _sent = send_gate_tx.send(true);
    let outcome = tokio::time::timeout(Duration::from_secs(2), send_task)
        .await
        .expect("send resolves")
        .expect("send join")
        .expect("send acknowledged");
    assert_eq!(outcome.turn_id(), &turn_id);
    let state = client.snapshot();
    let view = state.workspace.thread(&thread_id).expect("view");
    assert!(
        view.turns().iter().all(|turn| turn.id != turn_id),
        "late send reply must not mutate replacement baseline"
    );
}

#[tokio::test]
async fn failed_subscribe_propagates_error_to_all_waiters() {
    let thread_id = ThreadId::new();
    let mut data = ServerData::new(sample_thread(thread_id.clone(), "Failing"));
    let (gate_tx, gate_rx) = watch::channel(false);
    data.subscribe_gate = Some(gate_rx);
    data.subscribe_errors.insert(
        thread_id.clone(),
        RpcError::unavailable("catalog unavailable"),
    );
    let (log_tx, mut log_rx) = mpsc::unbounded_channel();
    data.log = Some(log_tx);
    let mut server = TestServer::start(data);
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    let _control = server.next_connection().await;
    let first = client.open_thread(thread_id.clone());
    let second = client.open_thread(thread_id.clone());
    let releaser = async {
        wait_request(&mut log_rx, |request| {
            matches!(
                request,
                Request::ThreadSubscribe(methods::ThreadSubscribe { id }) if id == &thread_id
            )
        })
        .await;
        let _sent = gate_tx.send(true);
    };
    let (first_result, second_result, ()) = tokio::join!(first, second, releaser);
    for error in [
        first_result.expect_err("first waiter fails"),
        second_result.expect_err("second waiter fails"),
    ] {
        let viz_client::Error::Rpc(viz_rpc::Error::Rpc(rpc)) = error else {
            panic!("expected server RPC error, got {error:?}");
        };
        assert_eq!(rpc.code, viz_client::protocol::ErrorCode::Unavailable);
        assert_eq!(rpc.message, "catalog unavailable");
    }
    let remaining = drain_requests(&mut log_rx);
    assert!(
        !remaining
            .iter()
            .any(|request| matches!(request, Request::ThreadSubscribe(_))),
        "expected exactly one ThreadSubscribe RPC: {remaining:?}"
    );
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario covers a gated snapshot, intervening mutations, and stale discard"
)]
async fn stale_workspace_snapshot_after_mutations_is_discarded_and_refetched() {
    let first_id = ThreadId::new();
    let second_id = ThreadId::new();
    let mut data = ServerData::new(sample_thread(first_id.clone(), "First"));
    data.add_thread(sample_thread(second_id.clone(), "Second"));
    data.snapshot
        .threads
        .retain(|summary| summary.id != second_id);
    let (log_tx, mut log_rx) = mpsc::unbounded_channel();
    data.log = Some(log_tx);
    let mut server = TestServer::start(data);
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    let control = server.next_connection().await;
    client
        .open_thread(first_id.clone())
        .await
        .expect("open first");
    wait_for(&client, |state| state.workspace.thread(&first_id).is_some()).await;
    let (gate_tx, gate_rx) = watch::channel(false);
    let mut gated = server.snapshot_data();
    gated.snapshot_gate = Some(gate_rx);
    server.update(gated);
    let _ = drain_requests(&mut log_rx);
    control.push(Event::WorkspaceInvalidated).await;
    wait_request(&mut log_rx, |request| {
        matches!(
            request,
            Request::WorkspaceSnapshot(methods::WorkspaceSnapshot)
        )
    })
    .await;

    control
        .push(Event::ThreadSummaryUpserted(sample_thread(
            second_id.clone(),
            "Second",
        )))
        .await;
    wait_for(&client, |state| {
        state.workspace.thread_summary(&second_id).is_some()
    })
    .await;
    client
        .open_thread(second_id.clone())
        .await
        .expect("open second");
    wait_for(&client, |state| {
        state.workspace.thread(&second_id).is_some()
    })
    .await;

    let mut updated = server.snapshot_data();
    updated.snapshot = sample_snapshot(
        vec![
            sample_thread(first_id.clone(), "First refreshed"),
            sample_thread(second_id.clone(), "Second"),
        ],
        Vec::new(),
    );
    server.update(updated);
    let _sent = gate_tx.send(true);
    wait_request(&mut log_rx, |request| {
        matches!(
            request,
            Request::WorkspaceSnapshot(methods::WorkspaceSnapshot)
        )
    })
    .await;
    let state = wait_for(&client, |state| {
        state
            .workspace
            .thread_summary(&first_id)
            .is_some_and(|summary| summary.title == "First refreshed")
    })
    .await;
    assert!(
        state.workspace.thread(&second_id).is_some(),
        "stale snapshot must not wipe the reopened thread"
    );
    assert!(state.workspace.thread_summary(&second_id).is_some());
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario covers a gated ThreadGet, live events, and stale detail discard"
)]
async fn background_detail_refresh_discards_older_result_after_live_events() {
    let thread_id = ThreadId::new();
    let turn_id = TurnId::new();
    let running = sample_turn(&thread_id, turn_id.clone(), 1, TurnStatus::Running, "work");
    let thread = sample_thread(thread_id.clone(), "Detail");
    let mut detail = sample_detail(thread.clone());
    detail.running_turn = Some(running.clone());
    let mut data = ServerData::new(thread);
    data.thread_mut(&thread_id).detail = detail;
    data.set_page(&thread_id, Vec::new(), vec![running.clone()]);
    let (log_tx, mut log_rx) = mpsc::unbounded_channel();
    data.log = Some(log_tx);
    let mut server = TestServer::start(data);
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    let control = server.next_connection().await;
    client
        .open_thread(thread_id.clone())
        .await
        .expect("open thread");
    wait_for(&client, |state| {
        state.workspace.thread(&thread_id).is_some_and(|view| {
            view.detail()
                .running_turn
                .as_ref()
                .is_some_and(|turn| turn.id == turn_id)
        })
    })
    .await;
    let (gate_tx, gate_rx) = watch::channel(false);
    let mut gated = server.snapshot_data();
    gated.thread_get_gate = Some(gate_rx);
    server.update(gated);
    let _ = drain_requests(&mut log_rx);
    control.push(Event::WorkspaceInvalidated).await;
    wait_request(&mut log_rx, |request| {
        matches!(
            request,
            Request::ThreadGet(methods::ThreadGet { id }) if id == &thread_id
        )
    })
    .await;
    let mut completed = running.clone();
    completed.status = TurnStatus::Completed;
    completed.ended_at = Some(1_700_000_010_000);
    control
        .push_thread(&thread_id, ThreadEvent::TurnUpserted { turn: completed })
        .await;
    control
        .push_thread(
            &thread_id,
            ThreadEvent::Live {
                state: ThreadLiveState::Idle,
                presence: HarnessPresence::Ready,
                available_options: None,
                commands: None,
            },
        )
        .await;
    let state = wait_for(&client, |state| {
        state.workspace.thread(&thread_id).is_some_and(|view| {
            view.detail().summary.status == ThreadStatus::Idle
                && view.detail().running_turn.is_none()
                && view
                    .turns()
                    .iter()
                    .any(|turn| turn.id == turn_id && turn.status == TurnStatus::Completed)
        })
    })
    .await;
    let thread_rev = state
        .workspace
        .thread(&thread_id)
        .expect("view")
        .thread_rev();
    let _sent = gate_tx.send(true);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let state = client.snapshot();
    let view = state.workspace.thread(&thread_id).expect("view");
    assert_eq!(view.thread_rev(), thread_rev);
    assert!(view.detail().running_turn.is_none());
    assert_eq!(view.detail().summary.status, ThreadStatus::Idle);
    assert_eq!(
        view.turns()
            .iter()
            .find(|turn| turn.id == turn_id)
            .map(|turn| turn.status),
        Some(TurnStatus::Completed)
    );
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario buffers a summary on S1, cancels it, and reopens S2 with summary B"
)]
async fn pending_summary_is_scoped_to_cancelled_attempt() {
    let thread_id = ThreadId::new();
    let mut data = ServerData::new(sample_thread(thread_id.clone(), "Base"));
    let (gate_tx, gate_rx) = watch::channel(false);
    data.push_subscribe_gate(gate_rx);
    let (log_tx, mut log_rx) = mpsc::unbounded_channel();
    data.log = Some(log_tx);
    let mut server = TestServer::start(data);
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    let control = server.next_connection().await;
    let first_client = client.clone();
    let first_thread = thread_id.clone();
    let first_open = tokio::spawn(async move { first_client.open_thread(first_thread).await });
    wait_request(&mut log_rx, |request| {
        matches!(
            request,
            Request::ThreadSubscribe(methods::ThreadSubscribe { id }) if id == &thread_id
        )
    })
    .await;
    control
        .push(Event::ThreadSummaryUpserted(sample_thread(
            thread_id.clone(),
            "A",
        )))
        .await;
    wait_for(&client, |state| {
        state
            .workspace
            .thread_summary(&thread_id)
            .is_some_and(|summary| summary.title == "A")
    })
    .await;
    tokio::time::timeout(
        Duration::from_secs(2),
        client.close_thread(thread_id.clone()),
    )
    .await
    .expect("close returns while subscribe pending")
    .expect("close ok");
    let first_result = tokio::time::timeout(Duration::from_secs(2), first_open)
        .await
        .expect("first open resolves")
        .expect("first join");
    assert!(matches!(
        first_result,
        Err(viz_client::Error::ThreadNotOpen(_))
    ));
    assert!(client.snapshot().workspace.thread(&thread_id).is_none());

    let _sent = gate_tx.send(true);
    wait_request(&mut log_rx, |request| {
        matches!(
            request,
            Request::ThreadUnsubscribe(methods::ThreadUnsubscribe { id }) if id == &thread_id
        )
    })
    .await;
    let mut summary_b = sample_thread(thread_id.clone(), "B");
    summary_b.settings.model = Some("deep".into());
    let mut updated = server.snapshot_data();
    updated.snapshot.threads = vec![summary_b.clone()];
    updated.thread_mut(&thread_id).detail = sample_detail(summary_b.clone());
    server.update(updated);
    control
        .push(Event::ThreadSummaryUpserted(summary_b.clone()))
        .await;
    wait_for(&client, |state| {
        state
            .workspace
            .thread_summary(&thread_id)
            .is_some_and(|summary| summary.title == "B")
    })
    .await;
    client
        .open_thread(thread_id.clone())
        .await
        .expect("reopen thread");
    let state = wait_for(&client, |state| {
        state.workspace.thread(&thread_id).is_some()
    })
    .await;
    let view = state.workspace.thread(&thread_id).expect("view");
    assert_eq!(view.detail().summary.title, "B");
    assert_eq!(view.detail().summary.settings, summary_b.settings);
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one raw-socket scenario verifies client event lag reconnects and refetches"
)]
#[expect(
    clippy::excessive_nesting,
    clippy::wildcard_enum_match_arm,
    reason = "the raw test server loop mirrors the wire protocol directly"
)]
async fn lagged_events_drop_connection_and_refetch() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let socket_path = directory.path().join("lag.sock");
    let listener = UnixListener::bind(&socket_path).expect("bind lag socket");
    let thread_id = ThreadId::new();
    let server_thread = thread_id.clone();
    let server_task = tokio::spawn(async move {
        for attempt in 0..2 {
            let (mut stream, _) = listener.accept().await.expect("accept lag client");
            while let Some(message) = read_wire(&mut stream).await {
                let WireMessage::Request { id, request } = message else {
                    continue;
                };
                let is_snapshot = matches!(request, Request::WorkspaceSnapshot(_));
                let result = match request {
                    Request::Hello(_) => Ok(Response::Hello(Hello {
                        protocol_version: PROTOCOL_VERSION,
                        environment: "lag".into(),
                        version: "0.5.0".into(),
                        server_instance_id: "lag-instance".into(),
                    })),
                    Request::WorkspaceSnapshot(_) => {
                        let title = if attempt == 0 { "Before" } else { "After" };
                        Ok(Response::WorkspaceSnapshot(sample_snapshot(
                            vec![sample_thread(server_thread.clone(), title)],
                            Vec::new(),
                        )))
                    }
                    other => Err(RpcError::invalid_input(format!(
                        "unexpected request: {other:?}"
                    ))),
                };
                write_wire(&mut stream, &WireMessage::Response { id, result }).await;
                if is_snapshot && attempt == 0 {
                    let mut burst = Vec::new();
                    for _ in 0..1100 {
                        let payload = serde_json::to_vec(&WireMessage::Event {
                            event: Event::ThreadRemoved {
                                id: ThreadId::new(),
                            },
                        })
                        .expect("encode burst event");
                        let length = u32::try_from(payload.len()).expect("burst frame length");
                        burst.extend_from_slice(&length.to_be_bytes());
                        burst.extend_from_slice(&payload);
                    }
                    stream.write_all(&burst).await.expect("write burst");
                }
            }
        }
    });
    let endpoint = Endpoint::Unix(SocketPath::new(socket_path).expect("lag socket path"));
    let client = WorkspaceClient::connect(endpoint, fast_options());
    let state = wait_for(&client, |state| {
        state
            .workspace
            .thread_summary(&thread_id)
            .is_some_and(|summary| summary.title == "After")
    })
    .await;
    assert!(matches!(
        state.connection,
        ConnectionStatus::Connected { .. }
    ));
    server_task.abort();
}

async fn read_wire(stream: &mut UnixStream) -> Option<WireMessage> {
    let mut length = [0u8; 4];
    stream.read_exact(&mut length).await.ok()?;
    let length = usize::try_from(u32::from_be_bytes(length)).expect("frame length");
    let mut payload = vec![0u8; length];
    stream.read_exact(&mut payload).await.ok()?;
    Some(serde_json::from_slice(&payload).expect("decode wire message"))
}

async fn write_wire(stream: &mut UnixStream, message: &WireMessage) {
    let payload = serde_json::to_vec(message).expect("encode wire message");
    let length = u32::try_from(payload.len()).expect("frame length");
    stream
        .write_all(&length.to_be_bytes())
        .await
        .expect("write frame length");
    stream
        .write_all(&payload)
        .await
        .expect("write frame payload");
}
