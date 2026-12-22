//! Focused regression tests for workspace refresh, subscription baselines,
//! recovery failures, daemon restarts, and fleet resolution.

mod support;

use std::time::Duration;

use support::{
    ServerData, TestServer, fast_options, sample_detail, sample_entry, sample_harness,
    sample_snapshot, sample_thread, sample_turn, wait_for,
};
use tokio::sync::{mpsc, watch};
use viz_client::{
    ConnectionStatus, Endpoint, EnvId, EnvState, FleetState, ThreadKey, ThreadView, Workspace,
    WorkspaceClient,
    protocol::{
        EntryData, EntryId, Event, HarnessPresence, Hello, NoticeLevel, PROTOCOL_VERSION, Question,
        Request, RequestId, SubscriptionId, ThreadBaseline, ThreadEvent, ThreadId, ThreadStatus,
        TurnId, TurnStatus, methods,
    },
};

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
        assert!(
            !matches!(request, Request::WorkspaceSnapshot(_)),
            "unexpected workspace snapshot refresh: {request:?}"
        );
    }
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario covers a gated snapshot plus local close/open/reopen during refresh"
)]
async fn workspace_invalidated_accepts_snapshot_across_local_open_and_close() {
    let first_id = ThreadId::new();
    let second_id = ThreadId::new();
    let mut data = ServerData::new(sample_thread(first_id.clone(), "First"));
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
    let _ = drain_requests(&mut log_rx);

    let (gate_tx, gate_rx) = watch::channel(false);
    let mut gated = server.snapshot_data();
    gated.snapshot_gate = Some(gate_rx);
    server.update(gated);
    control.push(Event::WorkspaceInvalidated).await;
    wait_request(&mut log_rx, |request| {
        matches!(request, Request::WorkspaceSnapshot(_))
    })
    .await;

    let mut updated = server.snapshot_data();
    updated.add_thread(sample_thread(second_id.clone(), "Second"));
    server.update(updated);

    client
        .close_thread(first_id.clone())
        .await
        .expect("close first");
    client
        .open_thread(first_id.clone())
        .await
        .expect("reopen first");
    client
        .open_thread(second_id.clone())
        .await
        .expect("open second during refresh");
    wait_for(&client, |state| {
        state.workspace.thread(&first_id).is_some() && state.workspace.thread(&second_id).is_some()
    })
    .await;

    let _sent = gate_tx.send(true);
    wait_request(&mut log_rx, |request| {
        matches!(
            request,
            Request::ThreadGet(methods::ThreadGet { id }) if id == &second_id
        )
    })
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let requests = drain_requests(&mut log_rx);
    assert!(
        !requests
            .iter()
            .any(|request| matches!(request, Request::WorkspaceSnapshot(_))),
        "local open/close must not discard and refetch the snapshot: {requests:?}"
    );

    let state = client.snapshot();
    assert!(state.workspace.thread(&first_id).is_some());
    assert!(state.workspace.thread(&second_id).is_some());
    assert_eq!(
        state
            .workspace
            .thread_summary(&second_id)
            .map(|summary| summary.title.as_str()),
        Some("Second")
    );
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario covers a gated snapshot plus close/reopen with a new subscription"
)]
async fn reopened_thread_during_refresh_preserves_new_subscription_baseline() {
    let thread_id = ThreadId::new();
    let mut data = ServerData::new(sample_thread(thread_id.clone(), "Before"));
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
    gated.snapshot_gate = Some(gate_rx);
    server.update(gated);
    control.push(Event::WorkspaceInvalidated).await;
    wait_request(&mut log_rx, |request| {
        matches!(request, Request::WorkspaceSnapshot(_))
    })
    .await;

    let after = sample_thread(thread_id.clone(), "After");
    let mut updated = server.snapshot_data();
    updated.snapshot = sample_snapshot(vec![after.clone()], Vec::new());
    updated.thread_mut(&thread_id).detail = sample_detail(after.clone());
    server.update(updated);

    client
        .close_thread(thread_id.clone())
        .await
        .expect("close thread");
    client
        .open_thread(thread_id.clone())
        .await
        .expect("reopen thread");
    wait_for(&client, |state| {
        state
            .workspace
            .thread(&thread_id)
            .is_some_and(|view| view.detail().summary.title == "After")
    })
    .await;

    let _sent = gate_tx.send(true);
    wait_request(&mut log_rx, |request| {
        matches!(
            request,
            Request::ThreadGet(methods::ThreadGet { id }) if id == &thread_id
        )
    })
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let requests = drain_requests(&mut log_rx);
    assert!(
        !requests
            .iter()
            .any(|request| matches!(request, Request::WorkspaceSnapshot(_))),
        "reopening during refresh must not trigger a refetch: {requests:?}"
    );
    let state = client.snapshot();
    assert_eq!(
        state
            .workspace
            .thread(&thread_id)
            .map(|view| view.detail().summary.title.as_str()),
        Some("After")
    );
    assert_eq!(
        state
            .workspace
            .thread_summary(&thread_id)
            .map(|summary| summary.title.as_str()),
        Some("After")
    );
}

#[tokio::test]
async fn stale_buffered_summary_does_not_regress_fresh_baseline() {
    let thread_id = ThreadId::new();
    let mut fresh = sample_thread(thread_id.clone(), "Fresh");
    fresh.updated_at = 2_000;
    let mut data = ServerData::new(fresh.clone());
    data.thread_mut(&thread_id).detail = sample_detail(fresh.clone());
    let (gate_tx, gate_rx) = watch::channel(false);
    data.push_subscribe_gate(gate_rx);
    let (log_tx, mut log_rx) = mpsc::unbounded_channel();
    data.log = Some(log_tx);
    let mut server = TestServer::start(data);
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    let control = server.next_connection().await;
    let _ = drain_requests(&mut log_rx);
    let open_client = client.clone();
    let open_thread = thread_id.clone();
    let open_task = tokio::spawn(async move { open_client.open_thread(open_thread).await });
    wait_request(&mut log_rx, |request| {
        matches!(request, Request::ThreadSubscribe(_))
    })
    .await;

    let mut buffered = fresh;
    buffered.title = "Stale".into();
    buffered.updated_at = 1_000;
    buffered.status = ThreadStatus::Working;
    control.push(Event::ThreadSummaryUpserted(buffered)).await;
    wait_for(&client, |state| {
        state
            .workspace
            .thread_summary(&thread_id)
            .is_some_and(|summary| summary.title == "Stale")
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
    assert_eq!(view.detail().summary.title, "Fresh");
    assert_eq!(view.detail().summary.updated_at, 2_000);
    assert_eq!(view.detail().summary.status, ThreadStatus::Idle);
    let summary = state.workspace.thread_summary(&thread_id).expect("summary");
    assert_eq!(summary.title, "Fresh");
    assert_eq!(summary.updated_at, 2_000);
    assert_eq!(summary.status, ThreadStatus::Idle);
}

#[tokio::test]
async fn equal_timestamp_stale_working_summary_does_not_override_fresh_idle_baseline() {
    let thread_id = ThreadId::new();
    let mut fresh = sample_thread(thread_id.clone(), "Fresh");
    fresh.updated_at = 2_000;
    fresh.status = ThreadStatus::Idle;
    let mut data = ServerData::new(fresh.clone());
    data.thread_mut(&thread_id).detail = sample_detail(fresh.clone());
    let (gate_tx, gate_rx) = watch::channel(false);
    data.push_subscribe_gate(gate_rx);
    let (log_tx, mut log_rx) = mpsc::unbounded_channel();
    data.log = Some(log_tx);
    let mut server = TestServer::start(data);
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    let control = server.next_connection().await;
    let _ = drain_requests(&mut log_rx);
    let open_client = client.clone();
    let open_thread = thread_id.clone();
    let open_task = tokio::spawn(async move { open_client.open_thread(open_thread).await });
    wait_request(&mut log_rx, |request| {
        matches!(request, Request::ThreadSubscribe(_))
    })
    .await;

    let mut stale_summary = fresh;
    stale_summary.title = "Renamed".into();
    stale_summary.status = ThreadStatus::Working;
    control
        .push(Event::ThreadSummaryUpserted(stale_summary))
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
    assert_eq!(view.detail().summary.status, ThreadStatus::Idle);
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
    reason = "one scenario gates a subscribe, pushes live and summary events, and checks authority"
)]
async fn waiting_question_during_subscribe_wins_equal_timestamp_baseline() {
    let thread_id = ThreadId::new();
    let mut working = sample_thread(thread_id.clone(), "Working");
    working.status = ThreadStatus::Working;
    working.updated_at = 2_000;
    let mut data = ServerData::new(working.clone());
    data.thread_mut(&thread_id).detail = sample_detail(working.clone());
    let question = Question::Form {
        id: RequestId::new(),
        message: "Approve?".into(),
        fields: Vec::new(),
    };
    data.subscribe_events_before_response.insert(
        thread_id.clone(),
        vec![ThreadEvent::Live {
            state: viz_client::protocol::ThreadLiveState::WaitingQuestion {
                question: question.clone(),
            },
            presence: HarnessPresence::Ready,
            available_options: None,
            commands: None,
        }],
    );
    let (gate_tx, gate_rx) = watch::channel(false);
    data.push_subscribe_gate(gate_rx);
    let (log_tx, mut log_rx) = mpsc::unbounded_channel();
    data.log = Some(log_tx);
    let mut server = TestServer::start(data);
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    let control = server.next_connection().await;
    let _ = drain_requests(&mut log_rx);
    let open_client = client.clone();
    let open_thread = thread_id.clone();
    let open_task = tokio::spawn(async move { open_client.open_thread(open_thread).await });
    wait_request(&mut log_rx, |request| {
        matches!(request, Request::ThreadSubscribe(_))
    })
    .await;

    let mut waiting = working;
    waiting.status = ThreadStatus::WaitingQuestion;
    control.push(Event::ThreadSummaryUpserted(waiting)).await;
    wait_for(&client, |state| {
        state
            .workspace
            .thread_summary(&thread_id)
            .is_some_and(|summary| summary.status == ThreadStatus::WaitingQuestion)
    })
    .await;

    let _sent = gate_tx.send(true);
    tokio::time::timeout(Duration::from_secs(2), open_task)
        .await
        .expect("open resolves")
        .expect("join")
        .expect("open ok");
    let state = wait_for(&client, |state| {
        state
            .workspace
            .thread(&thread_id)
            .is_some_and(|view| view.detail().summary.status == ThreadStatus::WaitingQuestion)
    })
    .await;
    let view = state.workspace.thread(&thread_id).expect("view");
    assert_eq!(view.detail().pending_question.as_ref(), Some(&question));
    assert_eq!(
        state
            .workspace
            .thread_summary(&thread_id)
            .map(|summary| summary.status),
        Some(ThreadStatus::WaitingQuestion)
    );
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario gates a snapshot, pushes concurrent events, and checks no refetch"
)]
async fn concurrent_summary_and_harness_events_during_refresh_do_not_refetch() {
    let thread_id = ThreadId::new();
    let mut data = ServerData::new(sample_thread(thread_id.clone(), "Initial"));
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
    gated.snapshot_gate = Some(gate_rx);
    server.update(gated);
    control.push(Event::WorkspaceInvalidated).await;
    wait_request(&mut log_rx, |request| {
        matches!(request, Request::WorkspaceSnapshot(_))
    })
    .await;

    let mut renamed = sample_thread(thread_id.clone(), "Renamed concurrently");
    renamed.updated_at += 5;
    control
        .push(Event::ThreadSummaryUpserted(renamed.clone()))
        .await;
    control
        .push(Event::HarnessesChanged {
            harnesses: vec![sample_harness()],
        })
        .await;
    wait_for(&client, |state| {
        state
            .workspace
            .thread_summary(&thread_id)
            .is_some_and(|summary| summary.title == "Renamed concurrently")
    })
    .await;

    let _sent = gate_tx.send(true);
    wait_request(&mut log_rx, |request| {
        matches!(
            request,
            Request::ThreadGet(methods::ThreadGet { id }) if id == &thread_id
        )
    })
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let requests = drain_requests(&mut log_rx);
    assert!(
        !requests
            .iter()
            .any(|request| matches!(request, Request::WorkspaceSnapshot(_))),
        "accepted snapshot must not loop on concurrent summary/harness events: {requests:?}"
    );
    let state = client.snapshot();
    assert_eq!(
        state
            .workspace
            .thread_summary(&thread_id)
            .map(|summary| &summary.title),
        Some(&"Renamed concurrently".to_owned())
    );
}

#[tokio::test]
async fn workspace_invalidated_during_refresh_schedules_one_follow_up() {
    let thread_id = ThreadId::new();
    let mut data = ServerData::new(sample_thread(thread_id, "Follow up"));
    let (log_tx, mut log_rx) = mpsc::unbounded_channel();
    data.log = Some(log_tx);
    let mut server = TestServer::start(data);
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    let control = server.next_connection().await;
    let _ = drain_requests(&mut log_rx);

    let (gate_tx, gate_rx) = watch::channel(false);
    let mut gated = server.snapshot_data();
    gated.snapshot_gate = Some(gate_rx);
    server.update(gated);
    control.push(Event::WorkspaceInvalidated).await;
    wait_request(&mut log_rx, |request| {
        matches!(request, Request::WorkspaceSnapshot(_))
    })
    .await;
    control.push(Event::WorkspaceInvalidated).await;
    let _sent = gate_tx.send(true);
    wait_request(&mut log_rx, |request| {
        matches!(request, Request::WorkspaceSnapshot(_))
    })
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let requests = drain_requests(&mut log_rx);
    assert!(
        !requests
            .iter()
            .any(|request| matches!(request, Request::WorkspaceSnapshot(_))),
        "only one follow-up refresh may be scheduled per in-flight snapshot: {requests:?}"
    );
}

#[tokio::test]
async fn open_thread_while_offline_subscribes_after_reconnect() {
    let thread_id = ThreadId::new();
    let mut server =
        TestServer::start(ServerData::new(sample_thread(thread_id.clone(), "Offline")));
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    let control = server.next_connection().await;
    drop(control);
    server.stop().await;
    wait_for(&client, |state| {
        matches!(state.connection, ConnectionStatus::Reconnecting { .. })
    })
    .await;

    client
        .open_thread(thread_id.clone())
        .await
        .expect("offline open is remembered");
    server.restart();
    let _new_control = server.next_connection().await;
    let state = wait_for(&client, |state| {
        matches!(state.connection, ConnectionStatus::Connected { .. })
            && state
                .workspace
                .thread(&thread_id)
                .is_some_and(|view| view.detail().summary.title == "Offline")
    })
    .await;
    assert!(state.workspace.thread(&thread_id).is_some());
}

#[tokio::test]
async fn thread_get_not_found_removes_snapshot_summary_and_resubscription() {
    let thread_id = ThreadId::new();
    let mut data = ServerData::new(sample_thread(thread_id.clone(), "Deleted"));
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
    let _ = drain_requests(&mut log_rx);

    let mut updated = data;
    updated.subscribe_errors.insert(
        thread_id.clone(),
        viz_client::protocol::RpcError::not_found("thread deleted"),
    );
    updated.thread_get_errors.insert(
        thread_id.clone(),
        viz_client::protocol::RpcError::not_found("deleted"),
    );
    server.update(updated);
    control.push(Event::WorkspaceInvalidated).await;
    let state = wait_for(&client, |state| {
        state.workspace.thread(&thread_id).is_none()
            && state.workspace.thread_summary(&thread_id).is_none()
    })
    .await;
    assert!(state.workspace.thread(&thread_id).is_none());
    assert!(state.workspace.thread_summary(&thread_id).is_none());

    let _ = drain_requests(&mut log_rx);
    control.disconnect();
    let _reconnected = server.next_connection().await;
    wait_for(&client, |state| {
        matches!(state.connection, ConnectionStatus::Connected { .. })
    })
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let requests = drain_requests(&mut log_rx);
    assert!(
        !requests
            .iter()
            .any(|request| matches!(request, Request::ThreadSubscribe(_))),
        "deleted thread must stay closed after reconnect: {requests:?}"
    );
}

#[tokio::test]
async fn equal_timestamp_summary_preserves_active_baseline_status() {
    let thread_id = ThreadId::new();
    let mut fresh = sample_thread(thread_id.clone(), "Fresh");
    fresh.updated_at = 2_000;
    fresh.status = ThreadStatus::Working;
    let mut data = ServerData::new(fresh.clone());
    data.thread_mut(&thread_id).detail = sample_detail(fresh.clone());
    let (gate_tx, gate_rx) = watch::channel(false);
    data.push_subscribe_gate(gate_rx);
    let (log_tx, mut log_rx) = mpsc::unbounded_channel();
    data.log = Some(log_tx);
    let mut server = TestServer::start(data);
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    let control = server.next_connection().await;
    let _ = drain_requests(&mut log_rx);
    let open_client = client.clone();
    let open_thread = thread_id.clone();
    let open_task = tokio::spawn(async move { open_client.open_thread(open_thread).await });
    wait_request(&mut log_rx, |request| {
        matches!(request, Request::ThreadSubscribe(_))
    })
    .await;

    let mut renamed = fresh;
    renamed.title = "Renamed".into();
    renamed.status = ThreadStatus::Idle;
    control.push(Event::ThreadSummaryUpserted(renamed)).await;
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
    assert_eq!(view.detail().summary.status, ThreadStatus::Working);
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
    reason = "one scenario drives a gap, a malformed recovery response, and notice assertions"
)]
async fn recovery_non_closed_error_unloads_view_and_warns() {
    let thread_id = ThreadId::new();
    let mut data = ServerData::new(sample_thread(thread_id.clone(), "Recover"));
    let (log_tx, mut log_rx) = mpsc::unbounded_channel();
    data.log = Some(log_tx);
    let mut server = TestServer::start(data);
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    let control = server.next_connection().await;
    let mut notices = client.subscribe_notices();
    client
        .open_thread(thread_id.clone())
        .await
        .expect("open thread");
    wait_for(&client, |state| {
        state.workspace.thread(&thread_id).is_some()
    })
    .await;
    let _ = drain_requests(&mut log_rx);
    let baseline = control.sync_point(&thread_id);

    let mut updated = server.snapshot_data();
    updated.subscribe_wrong_response.insert(thread_id.clone());
    server.update(updated);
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
        matches!(request, Request::ThreadSubscribe(_))
    })
    .await;
    wait_for(&client, |state| {
        state.workspace.thread(&thread_id).is_none()
    })
    .await;
    let notice = tokio::time::timeout(Duration::from_secs(2), notices.recv())
        .await
        .expect("notice before timeout")
        .expect("notice channel open");
    assert_eq!(notice.level, NoticeLevel::Warning);
    assert_eq!(notice.thread_id, Some(thread_id.clone()));
    assert!(
        notice.message.contains("resubscribing thread"),
        "notice: {}",
        notice.message
    );

    tokio::time::sleep(Duration::from_millis(100)).await;
    let requests = drain_requests(&mut log_rx);
    assert!(
        !requests
            .iter()
            .any(|request| matches!(request, Request::ThreadSubscribe(_))),
        "unloaded thread must not spin in gap recovery: {requests:?}"
    );
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario covers live fields, disconnect clearing, and restart rehydration"
)]
async fn disconnect_clears_ephemeral_live_state_and_restart_rehydrates() {
    let thread_id = ThreadId::new();
    let turn_id = TurnId::new();
    let mut summary = sample_thread(thread_id.clone(), "Live");
    summary.status = ThreadStatus::WaitingQuestion;
    let mut detail = sample_detail(summary.clone());
    detail.pending_question = Some(Question::Form {
        id: RequestId::new(),
        message: "answer".into(),
        fields: Vec::new(),
    });
    detail.running_turn = Some(sample_turn(
        &thread_id,
        turn_id,
        1,
        TurnStatus::Running,
        "work",
    ));
    detail.presence = HarnessPresence::Opening;
    let mut data = ServerData::new(summary);
    data.thread_mut(&thread_id).detail = detail;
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
            view.detail().pending_question.is_some()
                && view.detail().running_turn.is_some()
                && view.detail().presence == HarnessPresence::Opening
        })
    })
    .await;
    let live_entry = EntryId::new();
    control
        .push_thread(
            &thread_id,
            ThreadEvent::StreamDelta {
                entry_id: live_entry.clone(),
                kind: viz_client::protocol::DeltaKind::Text,
                chunk: "partial".into(),
            },
        )
        .await;
    wait_for(&client, |state| {
        state
            .workspace
            .thread(&thread_id)
            .is_some_and(|view| view.overlay().get(&live_entry).is_some())
    })
    .await;

    drop(control);
    server.stop().await;
    let state = wait_for(&client, |state| {
        matches!(state.connection, ConnectionStatus::Reconnecting { .. })
    })
    .await;
    let view = state.workspace.thread(&thread_id).expect("view retained");
    assert!(view.detail().pending_question.is_none());
    assert!(view.detail().running_turn.is_none());
    assert_eq!(view.detail().presence, HarnessPresence::Closed);
    assert_eq!(view.detail().summary.status, ThreadStatus::Idle);
    assert!(view.overlay().is_empty());
    assert_eq!(
        state
            .workspace
            .thread_summary(&thread_id)
            .map(|summary| summary.status),
        Some(ThreadStatus::Idle)
    );

    let mut restarted = server.snapshot_data();
    restarted.server_instance_id = "restarted-instance".into();
    let fresh = sample_thread(thread_id.clone(), "After restart");
    restarted.snapshot = sample_snapshot(vec![fresh.clone()], Vec::new());
    restarted.thread_mut(&thread_id).detail = sample_detail(fresh);
    server.update(restarted);
    server.restart();
    let _new_control = server.next_connection().await;
    let state = wait_for(&client, |state| {
        matches!(state.connection, ConnectionStatus::Connected { .. })
            && state.workspace.thread(&thread_id).is_some_and(|view| {
                view.detail().summary.title == "After restart"
                    && view.detail().presence == HarnessPresence::Ready
            })
    })
    .await;
    let view = state.workspace.thread(&thread_id).expect("view");
    assert!(view.detail().pending_question.is_none());
    assert!(view.detail().running_turn.is_none());
    assert_eq!(view.detail().presence, HarnessPresence::Ready);
    assert_eq!(view.detail().summary.status, ThreadStatus::Idle);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one fixture verifies status fallback and exact-id env resolution together"
)]
fn fleet_status_prefers_loaded_view_and_resolve_env_prefers_exact_id() {
    let thread_id = ThreadId::new();
    let mut summary = sample_thread(thread_id.clone(), "Summary");
    summary.status = ThreadStatus::Working;
    let workspace = Workspace::from_snapshot(sample_snapshot(vec![summary.clone()], Vec::new()));
    let local_id = EnvId::local();
    let studio_id = EnvId::parse("studio").expect("studio id");
    let key = ThreadKey::new(local_id.clone(), thread_id.clone());
    let hello = |environment: &str| ConnectionStatus::Connected {
        hello: Hello {
            protocol_version: PROTOCOL_VERSION,
            environment: environment.into(),
            version: "0.1.0".into(),
            server_instance_id: "instance".into(),
        },
    };
    let env_state = |id: EnvId, status: ConnectionStatus, workspace: Workspace| EnvState {
        id,
        endpoint: Endpoint::Local,
        local: false,
        status,
        workspace,
        workspace_rev: 0,
        canonical_environment: None,
    };
    let fleet = FleetState::new(
        vec![
            env_state(local_id.clone(), hello("studio"), workspace),
            env_state(
                studio_id.clone(),
                hello("workstation"),
                Workspace::default(),
            ),
        ],
        local_id.clone(),
    );
    assert_eq!(fleet.status(&key), Some(ThreadStatus::Working));
    assert_eq!(fleet.resolve_env("local"), Some(&local_id));
    assert_eq!(fleet.resolve_env("studio"), Some(&studio_id));
    assert_eq!(fleet.resolve_env("workstation"), Some(&studio_id));

    let mut view_workspace =
        Workspace::from_snapshot(sample_snapshot(vec![summary.clone()], Vec::new()));
    let mut loaded = summary;
    loaded.status = ThreadStatus::WaitingQuestion;
    let view = ThreadView::from_baseline(ThreadBaseline {
        subscription_id: SubscriptionId::new(),
        revision: 0,
        detail: Box::new(sample_detail(loaded)),
        entries: Vec::new(),
        turns: Vec::new(),
        overlay: None,
        has_more: false,
    });
    view_workspace.insert_view(thread_id, view);
    let fleet = FleetState::new(
        vec![env_state(
            local_id.clone(),
            ConnectionStatus::Connecting,
            view_workspace,
        )],
        local_id,
    );
    assert_eq!(
        fleet.status(&key),
        Some(ThreadStatus::WaitingQuestion),
        "loaded view status wins over snapshot summary"
    );
}

#[test]
fn fleet_is_busy_covers_active_statuses() {
    let thread_id = ThreadId::new();
    for (status, busy) in [
        (ThreadStatus::Idle, false),
        (ThreadStatus::Working, true),
        (ThreadStatus::Steering, true),
        (ThreadStatus::WaitingQuestion, true),
        (ThreadStatus::Error, false),
    ] {
        let mut thread = sample_thread(thread_id.clone(), "Busy");
        thread.status = status;
        let workspace = Workspace::from_snapshot(sample_snapshot(vec![thread], Vec::new()));
        let env = EnvState {
            id: EnvId::local(),
            endpoint: Endpoint::Local,
            local: true,
            status: ConnectionStatus::Connecting,
            workspace_rev: workspace.workspace_rev(),
            workspace,
            canonical_environment: None,
        };
        let fleet = FleetState::new(vec![env], EnvId::local());
        assert_eq!(
            fleet.is_busy(&ThreadKey::new(EnvId::local(), thread_id.clone())),
            busy,
            "{status:?}"
        );
    }
}
