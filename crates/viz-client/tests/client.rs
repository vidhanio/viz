//! Focused lifecycle, event, paging, reconnect, and RPC concurrency tests for
//! the workspace connection task, driven by an in-process `viz-rpc` server.

mod support;

use std::time::Duration;

use support::{
    ServerData, TestServer, fast_options, sample_detail, sample_entry, sample_harness,
    sample_snapshot, sample_thread, sample_turn, wait_for,
};
use tokio::sync::{mpsc, watch};
use viz_client::{
    ConnectionStatus, WorkspaceClient,
    protocol::{
        DeltaKind, Entry, EntryData, EntryId, Event, NoticeLevel, Question, Request, RpcError,
        SlashCommand, SubscriptionProvider, SubscriptionUsage, ThreadId, ThreadLiveState,
        ThreadStatus, TurnId, TurnStatus, Usage, UsageStatus, UsageWindow, UsageWindowKind,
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
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let request = tokio::time::timeout_at(deadline, receiver.recv())
            .await
            .expect("request before timeout")
            .expect("server log open");
        if matches(&request) {
            return;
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
    let groups = view.turn_groups();
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].summary.map(|summary| &summary.id), Some(&turn_id));
    assert_eq!(groups[0].entries.len(), 2);
    let requests = drain_requests(&mut log_rx);
    assert!(requests.iter().any(|request| matches!(
        request,
        Request::ThreadSubscribe { id } if id == &thread_id
    )));
    assert!(
        !requests
            .iter()
            .any(|request| matches!(request, Request::ThreadGet { .. }))
    );
    assert!(
        !requests
            .iter()
            .any(|request| matches!(request, Request::ThreadEntries { .. }))
    );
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
        vec![Event::EntryUpserted {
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
        .push(Event::StreamDelta {
            thread_id: thread_id.clone(),
            entry_id: live_id.clone(),
            kind: DeltaKind::Text,
            chunk: "hi".into(),
        })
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
    control.push(Event::EntryUpserted { entry: durable }).await;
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
        .push(Event::StreamDelta {
            thread_id: thread_id.clone(),
            entry_id: old_id.clone(),
            kind: DeltaKind::Text,
            chunk: "old".into(),
        })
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
        .push(Event::EntryUpserted { entry: superseded })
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
        Request::ThreadUnsubscribe { id } if id == &thread_id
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
        .push(Event::StreamDelta {
            thread_id: thread_id.clone(),
            entry_id: live_id,
            kind: DeltaKind::Text,
            chunk: "partial".into(),
        })
        .await;
    control
        .push(Event::ThreadLive {
            thread_id: thread_id.clone(),
            state: ThreadLiveState::Idle,
            available_options: None,
            commands: None,
        })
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
    control.push(Event::TurnUpserted(completed.clone())).await;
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
    let groups = view.turn_groups();
    assert_eq!(
        groups[0].summary.map(|turn| turn.status),
        Some(TurnStatus::Completed)
    );
    assert_eq!(
        groups[0].summary.and_then(|turn| turn.usage.as_ref()),
        Some(&usage)
    );
    control
        .push(Event::Notice {
            level: NoticeLevel::Warning,
            message: "heads up".into(),
        })
        .await;
    let notice = tokio::time::timeout(Duration::from_secs(2), notices.recv())
        .await
        .expect("notice before timeout")
        .expect("notice channel open");
    assert_eq!(notice.level, NoticeLevel::Warning);
    assert_eq!(notice.message, "heads up");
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
        .push(Event::ThreadLive {
            thread_id: thread_id.clone(),
            state: ThreadLiveState::WaitingQuestion {
                question: question.clone(),
            },
            available_options: Some(options.clone()),
            commands: Some(commands.clone()),
        })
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
        Some(ThreadStatus::WaitingQuestion)
    );
    control
        .push(Event::ThreadLive {
            thread_id: thread_id.clone(),
            state: ThreadLiveState::Idle,
            available_options: None,
            commands: None,
        })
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
    reason = "one scenario covers snapshot refresh, detail refresh, and deletion"
)]
async fn threads_changed_and_deleted_update_workspace() {
    let thread_id = ThreadId::new();
    let thread = sample_thread(thread_id.clone(), "Before");
    let mut data = ServerData::new(thread);
    let (log_tx, _log_rx) = mpsc::unbounded_channel();
    data.log = Some(log_tx);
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
    let third = sample_thread(third_id.clone(), "Third");
    let mut renamed = sample_thread(thread_id.clone(), "Renamed");
    renamed.status = ThreadStatus::Working;
    let mut detail = sample_detail(renamed.clone());
    detail.commands = vec![SlashCommand {
        name: "review".into(),
        description: None,
    }];
    let mut updated = data.clone();
    updated.snapshot = sample_snapshot(vec![renamed, third], Vec::new());
    updated.thread_mut(&thread_id).detail = detail.clone();
    updated.add_thread(sample_thread(third_id.clone(), "Third"));
    server.update(updated);
    control.push(Event::ThreadsChanged).await;

    let state = wait_for(&client, |state| {
        state
            .workspace
            .thread_summary(&thread_id)
            .is_some_and(|summary| summary.title == "Renamed")
    })
    .await;
    assert!(state.workspace.thread_summary(&third_id).is_some());
    assert_eq!(
        state
            .workspace
            .thread(&thread_id)
            .map(|view| view.detail().commands.clone()),
        Some(detail.commands)
    );
    control
        .push(Event::ThreadDeleted {
            id: third_id.clone(),
        })
        .await;
    let state = wait_for(&client, |state| {
        state.workspace.thread_summary(&third_id).is_none()
    })
    .await;
    assert!(state.workspace.thread(&thread_id).is_some());
    control
        .push(Event::ThreadDeleted {
            id: thread_id.clone(),
        })
        .await;
    let state = wait_for(&client, |state| {
        state.workspace.thread(&thread_id).is_none()
            && state.workspace.thread_summary(&thread_id).is_none()
    })
    .await;
    assert!(state.workspace.snapshot().is_some());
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
        .push(Event::StreamDelta {
            thread_id: thread_id.clone(),
            entry_id: live_id,
            kind: DeltaKind::Text,
            chunk: "partial".into(),
        })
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
        Request::ThreadSubscribe { id } if id == &thread_id
    )));
    assert!(
        !requests
            .iter()
            .any(|request| matches!(request, Request::ThreadGet { .. }))
    );
}

#[tokio::test]
async fn reconnect_unloads_failed_subscription_and_retries() {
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
    let _successful_connection = server.next_connection().await;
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
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario forces broadcast lag and verifies reconnection refetch"
)]
async fn lagged_events_drop_connection_and_refetch() {
    let thread_id = ThreadId::new();
    let turn_id = TurnId::new();
    let first = text_entry(1, &thread_id, &turn_id, "before");
    let second = text_entry(2, &thread_id, &turn_id, "after");
    let thread = sample_thread(thread_id.clone(), "Before");
    let (send_gate_tx, send_gate_rx) = watch::channel(false);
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
    data.send_gate = Some(send_gate_rx);
    data.send_result = Ok(sample_turn(
        &thread_id,
        turn_id.clone(),
        2,
        TurnStatus::Running,
        "send",
    ));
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
    wait_for(&client, |state| {
        state.workspace.thread(&thread_id).is_some()
    })
    .await;

    let send_client = client.clone();
    let send_thread = thread_id.clone();
    let send_task = tokio::spawn(async move {
        send_client
            .send(send_thread, "blocking command", Vec::new())
            .await
    });
    wait_request(&mut log_rx, |request| {
        matches!(request, Request::ThreadSend { .. })
    })
    .await;

    let after = sample_thread(thread_id.clone(), "After");
    let mut recovered = data;
    recovered.snapshot = sample_snapshot(vec![after.clone()], Vec::new());
    recovered.thread_mut(&thread_id).detail = sample_detail(after);
    recovered.set_page(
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
    recovered.send_gate = None;
    server.update(recovered);
    for _ in 0..1100 {
        control
            .push(Event::StreamDelta {
                thread_id: thread_id.clone(),
                entry_id: EntryId::new(),
                kind: DeltaKind::Text,
                chunk: "x".into(),
            })
            .await;
    }
    let _sent = send_gate_tx.send(true);
    send_task.await.expect("send task").expect("send accepted");
    let state = wait_for(&client, |state| {
        matches!(state.connection, ConnectionStatus::Connected { .. })
            && state
                .workspace
                .thread_summary(&thread_id)
                .is_some_and(|summary| summary.title == "After")
            && state
                .workspace
                .thread(&thread_id)
                .is_some_and(|view| view.entries().len() == 2 && view.overlay().is_empty())
    })
    .await;
    assert!(state.workspace.thread(&thread_id).is_some());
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
            .request(Request::ThreadWait {
                id: wait_thread,
                timeout_ms: None,
            })
            .await
    });
    wait_request(&mut log_rx, |request| {
        matches!(request, Request::ThreadWait { .. })
    })
    .await;
    let live_id = EntryId::new();
    control
        .push(Event::StreamDelta {
            thread_id: thread_id.clone(),
            entry_id: live_id.clone(),
            kind: DeltaKind::Text,
            chunk: "streaming".into(),
        })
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
    let response = wait_task.await.expect("wait task").expect("wait response");
    assert!(matches!(
        response,
        viz_client::protocol::Response::Wait { .. }
    ));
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
#[expect(
    clippy::too_many_lines,
    reason = "one scenario covers queued cancellation, running overlay retention, and running completion"
)]
async fn cancelling_queued_turn_preserves_running_overlay() {
    let thread_id = ThreadId::new();
    let running_id = TurnId::new();
    let queued_id = TurnId::new();
    let running = sample_turn(
        &thread_id,
        running_id.clone(),
        1,
        TurnStatus::Running,
        "running",
    );
    let queued = sample_turn(
        &thread_id,
        queued_id.clone(),
        2,
        TurnStatus::Queued,
        "queued",
    );
    let thread = sample_thread(thread_id.clone(), "Overlay");
    let mut detail = sample_detail(thread.clone());
    detail.running_turn = Some(running.clone());
    detail.queued_turns = vec![queued.clone()];
    let mut data = ServerData::new(thread);
    data.thread_mut(&thread_id).detail = detail;
    data.set_page(
        &thread_id,
        Vec::new(),
        vec![running.clone(), queued.clone()],
    );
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
        .push(Event::StreamDelta {
            thread_id: thread_id.clone(),
            entry_id: live_id.clone(),
            kind: DeltaKind::Text,
            chunk: "live".into(),
        })
        .await;
    wait_for(&client, |state| {
        state
            .workspace
            .thread(&thread_id)
            .is_some_and(|view| view.overlay().get(&live_id).is_some())
    })
    .await;
    let mut cancelled = queued;
    cancelled.status = TurnStatus::Cancelled;
    cancelled.ended_at = Some(1_700_000_002_000);
    control.push(Event::TurnUpserted(cancelled)).await;
    let state = wait_for(&client, |state| {
        state
            .workspace
            .thread(&thread_id)
            .is_some_and(|view| view.detail().queued_turns.is_empty())
    })
    .await;
    {
        let view = state.workspace.thread(&thread_id).expect("view");
        assert_eq!(
            view.detail().running_turn.as_ref().map(|turn| &turn.id),
            Some(&running_id)
        );
        assert_eq!(
            view.overlay()
                .get(&live_id)
                .map(|entry| entry.text(DeltaKind::Text)),
            Some("live")
        );
        assert_eq!(
            view.turns()
                .iter()
                .find(|turn| turn.id == queued_id)
                .map(|turn| turn.status),
            Some(TurnStatus::Cancelled)
        );
    }
    let mut done = running;
    done.status = TurnStatus::Completed;
    done.ended_at = Some(1_700_000_002_000);
    control.push(Event::TurnUpserted(done)).await;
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
        |request| matches!(request, Request::ThreadUnsubscribe { id } if id == &closing_id),
    )
    .await;
    let old_live = EntryId::new();
    control
        .push(Event::StreamDelta {
            thread_id: closing_id.clone(),
            entry_id: old_live,
            kind: DeltaKind::Text,
            chunk: "stale".into(),
        })
        .await;
    let other_new = text_entry(2, &other_id, &other_turn, "other update");
    control
        .push(Event::EntryUpserted { entry: other_new })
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
        Request::ThreadSubscribe { id } if id == &closing_id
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
