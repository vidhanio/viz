#![expect(
    clippy::panic,
    clippy::wildcard_enum_match_arm,
    clippy::too_many_lines,
    reason = "black-box steering tests read as ordered scenarios and extract expected wire variants"
)]

//! Black-box coverage for tool-safe steering, turn ids, and hard stop.

mod common;

use std::{
    fs,
    path::PathBuf,
    time::{Duration, Instant},
};

use common::{
    Daemon, call, completed_answer_from, echo_harness, launch, rpc_err, rpc_ok, send_turn,
    thread_detail, wait_for_file, wait_turn,
};
use viz_protocol::{
    AttachmentInput, Entry, EntryCursor, EntryData, ErrorCode, Event, Request, Response,
    SendOutcome, ThreadEvent, ThreadId, ThreadLiveState, ThreadStatus, ToolStatus, TurnId,
    TurnOutcome, WaitOutcome, methods,
};
use viz_rpc::Client;

fn attachment(name: &str, bytes: &[u8]) -> AttachmentInput {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    AttachmentInput {
        name: name.to_owned(),
        mime: "text/plain".to_owned(),
        data_base64: STANDARD.encode(bytes),
    }
}

fn session_id(answer: &str) -> String {
    answer
        .rsplit("session=")
        .next()
        .and_then(|rest| rest.split_whitespace().next())
        .expect("session id in answer")
        .to_owned()
}

async fn wait_for_live_state(
    events: &mut tokio::sync::broadcast::Receiver<Event>,
    thread: &ThreadId,
    state: ThreadLiveState,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let event = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("live state event before timeout")
            .expect("event stream open");
        if let Event::Thread {
            thread_id,
            change: ThreadEvent::Live { state: actual, .. },
            ..
        } = event
            && &thread_id == thread
            && actual == state
        {
            return;
        }
    }
}

async fn wait_for_stream_chunk(
    events: &mut tokio::sync::broadcast::Receiver<Event>,
    thread: &ThreadId,
    expected: &str,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let event = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("stream event before timeout")
            .expect("event stream open");
        if let Event::Thread {
            thread_id,
            change: ThreadEvent::StreamDelta { chunk, .. },
            ..
        } = event
            && &thread_id == thread
            && chunk.contains(expected)
        {
            return;
        }
    }
}

async fn subscribe_thread(
    client: &Client,
    thread: &ThreadId,
) -> tokio::sync::broadcast::Receiver<Event> {
    let events = client.subscribe_events().expect("events");
    rpc_ok(
        client,
        Request::ThreadSubscribe(methods::ThreadSubscribe { id: thread.clone() }),
    )
    .await;
    events
}

async fn wait_for_tool_event(
    events: &mut tokio::sync::broadcast::Receiver<Event>,
    thread: &ThreadId,
    title: &str,
    status: ToolStatus,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let event = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("tool event before timeout")
            .expect("event stream open");
        if let Event::Thread {
            thread_id,
            change: ThreadEvent::EntryUpserted { entry },
            ..
        } = event
            && &thread_id == thread
            && let EntryData::Tool(call) = &entry.data
            && call.title == title
            && call.status == status
        {
            return;
        }
    }
}

fn digest(bytes: &[u8]) -> String {
    use sha2::{Digest as _, Sha256};
    hex::encode(Sha256::digest(bytes))
}

async fn entries(client: &Client, thread: &ThreadId) -> Vec<Entry> {
    let Response::Entries(page) = client
        .call_raw(Request::ThreadEntries(methods::ThreadEntries {
            id: thread.clone(),
            cursor: EntryCursor::Latest,
            limit: Some(100),
        }))
        .await
        .expect("entries")
    else {
        panic!("expected entries");
    };
    page.entries
}

async fn attachment_get_error(
    client: &Client,
    thread: &ThreadId,
    bytes: &[u8],
) -> viz_protocol::RpcError {
    rpc_err(
        client,
        Request::AttachmentGet(methods::AttachmentGet {
            thread_id: thread.clone(),
            digest: digest(bytes),
        }),
    )
    .await
}

async fn tool_status(client: &Client, thread: &ThreadId, title: &str) -> Option<ToolStatus> {
    let Response::Entries(page) = client
        .call_raw(Request::ThreadEntries(methods::ThreadEntries {
            id: thread.clone(),
            cursor: EntryCursor::Latest,
            limit: Some(100),
        }))
        .await
        .expect("entries")
    else {
        panic!("expected entries");
    };
    page.entries.iter().find_map(|entry| match &entry.data {
        EntryData::Tool(call) if call.title == title => Some(call.status),
        _ => None,
    })
}

#[tokio::test]
async fn tool_safe_steering_waits_for_open_tool_and_reuses_live_session() {
    let daemon = Daemon::new(&echo_harness(""));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work");
    let (server, client) = daemon.start().await;
    let thread = launch(&client, &work).await;

    let initial = send_turn(&client, &thread, "session-id", Vec::new()).await;
    let initial_answer =
        completed_answer_from(wait_turn(&client, &thread, &initial.id, 20_000).await);
    let session = session_id(&initial_answer);

    let mut events = subscribe_thread(&client, &thread).await;

    let gate = daemon.root.join("steer-gate");
    let gate_text = gate.display().to_string();
    let first = send_turn(
        &client,
        &thread,
        &format!("steer-tool {gate_text}"),
        Vec::new(),
    )
    .await;
    assert_eq!(first.status, viz_protocol::TurnStatus::Running);
    wait_for_tool_event(&mut events, &thread, "Steer tool", ToolStatus::Running).await;

    let steering = call(
        &client,
        methods::ThreadSend {
            id: thread.clone(),
            text: "session-id".to_owned(),
            attachments: Vec::new(),
            turn_id: None,
        },
    )
    .await;
    let SendOutcome::Steering { turn_id: steer_id } = steering else {
        panic!("expected steering outcome, got {steering:?}");
    };
    wait_for_live_state(&mut events, &thread, ThreadLiveState::Steering).await;
    assert!(
        !PathBuf::from(format!("{gate_text}.early_cancel")).exists(),
        "steer must not cancel while the tool call is open"
    );
    assert_eq!(
        tool_status(&client, &thread, "Steer tool").await,
        Some(ToolStatus::Running),
        "open tool call must remain running while steering waits"
    );
    assert_eq!(
        thread_detail(&client, &thread)
            .await
            .running_turn
            .expect("active turn")
            .id,
        first.id
    );

    fs::write(&gate, "go").expect("release tool");
    let outcome = wait_turn(&client, &thread, &first.id, 20_000).await;
    assert!(
        matches!(
            outcome,
            WaitOutcome::Completed {
                status: TurnOutcome::Cancelled,
                ..
            }
        ),
        "first turn must cancel after the tool completes: {outcome:?}"
    );
    assert_eq!(
        tool_status(&client, &thread, "Steer tool").await,
        Some(ToolStatus::Completed),
        "tool call completed before the cancel boundary"
    );

    let steered = completed_answer_from(wait_turn(&client, &thread, &steer_id, 20_000).await);
    assert_eq!(
        session_id(&steered),
        session,
        "steer turn runs on the same live ACP session"
    );
    let detail = thread_detail(&client, &thread).await;
    assert_eq!(detail.summary.status, ThreadStatus::Idle);
    assert!(detail.running_turn.is_none());
    assert!(
        !PathBuf::from(format!("{gate_text}.early_cancel")).exists(),
        "no early cancel was delivered"
    );
    assert_eq!(
        fs::read_to_string(format!("{gate_text}.cancels")).expect("cancel count"),
        "1\n",
        "exactly one session/cancel was sent"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn immediate_steering_cancels_once_when_no_tool_is_open() {
    let daemon = Daemon::new(&echo_harness(""));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work");
    let (server, client) = daemon.start().await;
    let thread = launch(&client, &work).await;

    let initial = send_turn(&client, &thread, "session-id", Vec::new()).await;
    let initial_answer =
        completed_answer_from(wait_turn(&client, &thread, &initial.id, 20_000).await);
    let session = session_id(&initial_answer);

    let mut events = client.subscribe_events().expect("events");
    rpc_ok(
        &client,
        Request::ThreadSubscribe(methods::ThreadSubscribe { id: thread.clone() }),
    )
    .await;
    let cancel_gate = daemon.root.join("cancel-count");
    let cancel_text = cancel_gate.display().to_string();
    let first = send_turn(
        &client,
        &thread,
        &format!("wait-cancel-count {cancel_text}"),
        Vec::new(),
    )
    .await;
    wait_for_stream_chunk(&mut events, &thread, "waiting").await;
    let steering = call(
        &client,
        methods::ThreadSend {
            id: thread.clone(),
            text: "session-id".to_owned(),
            attachments: Vec::new(),
            turn_id: None,
        },
    )
    .await;
    let SendOutcome::Steering { turn_id: steer_id } = steering else {
        panic!("expected steering outcome, got {steering:?}");
    };
    let outcome = wait_turn(&client, &thread, &first.id, 20_000).await;
    assert!(
        matches!(
            outcome,
            WaitOutcome::Completed {
                status: TurnOutcome::Cancelled,
                ..
            }
        ),
        "wait-cancel turn must cancel immediately: {outcome:?}"
    );
    let steered = completed_answer_from(wait_turn(&client, &thread, &steer_id, 20_000).await);
    assert_eq!(session_id(&steered), session);
    assert_eq!(
        fs::read_to_string(format!("{cancel_text}.cancels")).expect("cancel count"),
        "1\n",
        "immediate steering sends exactly one session/cancel"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn steer_id_is_idempotent_second_steer_conflicts_and_stop_drops_orphans() {
    use sha2::{Digest as _, Sha256};

    let daemon = Daemon::new(&echo_harness(""));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work");
    let (server, client) = daemon.start().await;
    let thread = launch(&client, &work).await;
    let mut events = subscribe_thread(&client, &thread).await;
    let gate = daemon.root.join("steer-conflict-regate");
    let gate_text = gate.display().to_string();
    let first = send_turn(
        &client,
        &thread,
        &format!("steer-tool {gate_text}"),
        Vec::new(),
    )
    .await;
    wait_for_tool_event(&mut events, &thread, "Steer tool", ToolStatus::Running).await;

    let steer_id = TurnId::new();
    let input = attachment("pending.txt", b"pending-bytes");
    let request = |turn_id: TurnId, text: &str, attachments: Vec<AttachmentInput>| {
        Request::ThreadSend(methods::ThreadSend {
            id: thread.clone(),
            text: text.to_owned(),
            attachments,
            turn_id: Some(turn_id),
        })
    };
    let first_outcome = rpc_ok(
        &client,
        request(steer_id.clone(), "first steer", vec![input.clone()]),
    )
    .await;
    assert_eq!(
        first_outcome,
        Response::Send(SendOutcome::Steering {
            turn_id: steer_id.clone()
        })
    );
    let retried = rpc_ok(
        &client,
        request(steer_id.clone(), "first steer", vec![input.clone()]),
    )
    .await;
    assert_eq!(
        retried,
        Response::Send(SendOutcome::Steering {
            turn_id: steer_id.clone()
        }),
        "retrying the pending steer turn_id is idempotent"
    );
    let conflict = rpc_err(
        &client,
        request(
            TurnId::new(),
            "second steer",
            vec![attachment("other.txt", b"other")],
        ),
    )
    .await;
    assert_eq!(conflict.code, ErrorCode::Conflict, "{conflict}");
    assert!(
        conflict.message.contains("steer is already pending"),
        "{conflict}"
    );

    rpc_ok(
        &client,
        Request::ThreadStop(methods::ThreadStop { id: thread.clone() }),
    )
    .await;
    let pending_outcome = wait_turn(&client, &thread, &steer_id, 20_000).await;
    assert!(
        matches!(
            pending_outcome,
            WaitOutcome::Completed {
                status: TurnOutcome::Cancelled,
                ..
            }
        ),
        "pending steer waiter resolves cancelled on stop: {pending_outcome:?}"
    );
    let active_outcome = wait_turn(&client, &thread, &first.id, 20_000).await;
    assert!(
        matches!(
            active_outcome,
            WaitOutcome::Completed {
                status: TurnOutcome::Cancelled,
                ..
            }
        ),
        "active turn cancels on stop: {active_outcome:?}"
    );
    let digest = hex::encode(Sha256::digest(b"pending-bytes"));
    let orphan = rpc_err(
        &client,
        Request::AttachmentGet(methods::AttachmentGet {
            thread_id: thread.clone(),
            digest,
        }),
    )
    .await;
    assert_eq!(orphan.code, ErrorCode::NotFound, "{orphan}");
    let Response::Entries(page) = rpc_ok(
        &client,
        Request::ThreadEntries(methods::ThreadEntries {
            id: thread.clone(),
            cursor: EntryCursor::Latest,
            limit: Some(100),
        }),
    )
    .await
    else {
        panic!("expected entries");
    };
    assert!(
        page.entries.iter().all(|entry| !matches!(
            &entry.data,
            EntryData::Prompt { text, .. } if text == "first steer"
        )),
        "dropped pending steer never persisted a prompt"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn explicit_stop_hard_cancels_open_tool_and_discards_pending_steer() {
    let daemon = Daemon::new(&echo_harness(""));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work");
    let (server, client) = daemon.start().await;
    let thread = launch(&client, &work).await;
    let mut events = subscribe_thread(&client, &thread).await;
    let gate = daemon.root.join("steer-stop-gate");
    let gate_text = gate.display().to_string();
    let first = send_turn(
        &client,
        &thread,
        &format!("steer-tool {gate_text}"),
        Vec::new(),
    )
    .await;
    wait_for_tool_event(&mut events, &thread, "Steer tool", ToolStatus::Running).await;
    let steer_id = TurnId::new();
    let steering = call(
        &client,
        methods::ThreadSend {
            id: thread.clone(),
            text: "pending".to_owned(),
            attachments: Vec::new(),
            turn_id: Some(steer_id.clone()),
        },
    )
    .await;
    assert_eq!(
        steering,
        SendOutcome::Steering {
            turn_id: steer_id.clone()
        }
    );

    let started = Instant::now();
    rpc_ok(
        &client,
        Request::ThreadStop(methods::ThreadStop { id: thread.clone() }),
    )
    .await;
    let pending = wait_turn(&client, &thread, &steer_id, 20_000).await;
    let active = wait_turn(&client, &thread, &first.id, 20_000).await;
    assert!(
        matches!(
            pending,
            WaitOutcome::Completed {
                status: TurnOutcome::Cancelled,
                ..
            }
        ),
        "pending steer waiter wakes cancelled: {pending:?}"
    );
    assert!(
        matches!(
            active,
            WaitOutcome::Completed {
                status: TurnOutcome::Cancelled,
                ..
            }
        ),
        "active turn cancels: {active:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "stop must hard-cancel immediately rather than waiting for cancel grace: {:?}",
        started.elapsed()
    );
    assert!(
        PathBuf::from(format!("{gate_text}.early_cancel")).exists(),
        "explicit stop sends cancel even while a tool is open"
    );
    assert_ne!(
        tool_status(&client, &thread, "Steer tool").await,
        Some(ToolStatus::Completed),
        "open tool must not complete after explicit stop"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn stubborn_cancel_deadline_restarts_pending_steer_fresh_and_kills_harness() {
    let daemon = Daemon::new(&echo_harness(""));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work");
    let (server, client) = daemon.start().await;
    let thread = launch(&client, &work).await;
    let initial = send_turn(&client, &thread, "session-id", Vec::new()).await;
    let initial_answer =
        completed_answer_from(wait_turn(&client, &thread, &initial.id, 20_000).await);
    let session = session_id(&initial_answer);

    let gate = daemon.root.join("stubborn");
    let gate_text = gate.display().to_string();
    let first = send_turn(
        &client,
        &thread,
        &format!("stubborn {gate_text}"),
        Vec::new(),
    )
    .await;
    wait_for_file(
        &PathBuf::from(format!("{gate_text}.started")),
        Duration::from_secs(10),
    )
    .await;

    let steer_id = TurnId::new();
    let pending_bytes = b"stubborn-pending";
    let steering = call(
        &client,
        methods::ThreadSend {
            id: thread.clone(),
            text: "pending after stubborn".to_owned(),
            attachments: vec![attachment("stubborn-pending.txt", pending_bytes)],
            turn_id: Some(steer_id.clone()),
        },
    )
    .await;
    assert_eq!(
        steering,
        SendOutcome::Steering {
            turn_id: steer_id.clone()
        }
    );
    let pending_outcome = wait_turn(&client, &thread, &steer_id, 20_000).await;
    let pending_answer = completed_answer_from(pending_outcome);
    assert!(
        pending_answer.ends_with("pending after stubborn"),
        "pending steer restarts fresh when the cancel deadline expires: {pending_answer}"
    );
    let active_outcome = wait_turn(&client, &thread, &first.id, 20_000).await;
    assert!(
        matches!(
            active_outcome,
            WaitOutcome::Completed {
                status: TurnOutcome::Cancelled,
                ..
            }
        ),
        "stubborn turn is cancelled at the bounded deadline: {active_outcome:?}"
    );
    assert_eq!(
        fs::read_to_string(format!("{gate_text}.cancels")).expect("stubborn cancel count"),
        "1\n"
    );
    let digest = digest(pending_bytes);
    let Response::Attachment(attachment) = rpc_ok(
        &client,
        Request::AttachmentGet(methods::AttachmentGet {
            thread_id: thread.clone(),
            digest,
        }),
    )
    .await
    else {
        panic!("expected attachment");
    };
    assert_eq!(attachment.name, "stubborn-pending.txt");
    assert!(
        entries(&client, &thread).await.iter().any(|entry| matches!(
            &entry.data,
            EntryData::Prompt { text, .. } if text == "pending after stubborn"
        )),
        "pending steer persisted its prompt on the fresh turn"
    );
    let detail = thread_detail(&client, &thread).await;
    assert_eq!(detail.summary.status, ThreadStatus::Idle);
    assert!(detail.running_turn.is_none());

    let next = send_turn(&client, &thread, "session-id", Vec::new()).await;
    let next_answer = completed_answer_from(wait_turn(&client, &thread, &next.id, 20_000).await);
    assert_ne!(
        session_id(&next_answer),
        session,
        "deadline kills the stubborn harness so the next turn opens a fresh session"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn harness_crash_during_opening_restarts_pending_steer_fresh() {
    let daemon = Daemon::new(&echo_harness(""));
    let gate = daemon.root.join("open-crash");
    let gate_text = gate.display().to_string();
    let secret = common::secret_file(&daemon.root.join("open-crash.secret"), &gate_text);
    let env = format!(
        "[server.harnesses.echo.env]\n{}",
        common::harness_env(&[("VIZ_MOCK_ACP_CRASH_ON_OPEN", &secret)])
    );
    daemon.write_config(&format!("{}{env}", echo_harness("")));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work");
    let (server, client) = daemon.start().await;
    let thread = launch(&client, &work).await;

    let first = send_turn(&client, &thread, "opening prompt", Vec::new()).await;
    wait_for_file(
        &PathBuf::from(format!("{gate_text}.started")),
        Duration::from_secs(10),
    )
    .await;
    let steer_id = TurnId::new();
    let pending_bytes = b"opening-pending";
    let steering = call(
        &client,
        methods::ThreadSend {
            id: thread.clone(),
            text: "pending opening steer".to_owned(),
            attachments: vec![attachment("opening-pending.txt", pending_bytes)],
            turn_id: Some(steer_id.clone()),
        },
    )
    .await;
    assert_eq!(
        steering,
        SendOutcome::Steering {
            turn_id: steer_id.clone()
        }
    );
    let pending_outcome = wait_turn(&client, &thread, &steer_id, 20_000);
    fs::write(&gate, "crash").expect("release opening crash");
    let pending_outcome = pending_outcome.await;
    assert!(
        matches!(
            &pending_outcome,
            WaitOutcome::Completed {
                status: TurnOutcome::Failed,
                error: Some(message),
                ..
            } if message.contains("harness failed to start")
        ),
        "pending steer during opening retries as a fresh turn and fails cleanly: {pending_outcome:?}"
    );
    let active_outcome = wait_turn(&client, &thread, &first.id, 20_000).await;
    assert!(
        matches!(
            active_outcome,
            WaitOutcome::Completed {
                status: TurnOutcome::Failed,
                ..
            }
        ),
        "opening turn fails when the harness dies: {active_outcome:?}"
    );
    assert!(
        entries(&client, &thread).await.iter().any(|entry| matches!(
            &entry.data,
            EntryData::Prompt { text, .. } if text == "pending opening steer"
        )),
        "pending steer during opening persisted its prompt on the fresh attempt"
    );
    let digest = digest(pending_bytes);
    let Response::Attachment(attachment) = rpc_ok(
        &client,
        Request::AttachmentGet(methods::AttachmentGet {
            thread_id: thread.clone(),
            digest,
        }),
    )
    .await
    else {
        panic!("expected attachment");
    };
    assert_eq!(attachment.name, "opening-pending.txt");
    let next = send_turn(&client, &thread, "next after crash", Vec::new()).await;
    assert_eq!(next.status, viz_protocol::TurnStatus::Running);
    let next_outcome = wait_turn(&client, &thread, &next.id, 20_000).await;
    assert!(
        matches!(
            next_outcome,
            WaitOutcome::Completed {
                status: TurnOutcome::Failed,
                ..
            }
        ),
        "thread is not halted; it attempts a fresh opening after the failure: {next_outcome:?}"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn harness_crash_during_tool_steer_restarts_pending_steer_fresh() {
    let daemon = Daemon::new(&echo_harness(""));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work");
    let (server, client) = daemon.start().await;
    let thread = launch(&client, &work).await;
    let mut events = subscribe_thread(&client, &thread).await;
    let gate = daemon.root.join("steer-crash");
    let gate_text = gate.display().to_string();
    let first = send_turn(
        &client,
        &thread,
        &format!("steer-crash {gate_text}"),
        Vec::new(),
    )
    .await;
    wait_for_tool_event(&mut events, &thread, "Crash tool", ToolStatus::Running).await;
    let steer_id = TurnId::new();
    let pending_bytes = b"crash-pending";
    let steering = call(
        &client,
        methods::ThreadSend {
            id: thread.clone(),
            text: "pending crash steer".to_owned(),
            attachments: vec![attachment("crash-pending.txt", pending_bytes)],
            turn_id: Some(steer_id.clone()),
        },
    )
    .await;
    assert_eq!(
        steering,
        SendOutcome::Steering {
            turn_id: steer_id.clone()
        }
    );
    wait_for_live_state(&mut events, &thread, ThreadLiveState::Steering).await;
    assert!(
        !PathBuf::from(format!("{gate_text}.early_cancel")).exists(),
        "steering does not cancel the open tool before the crash"
    );
    let pending_outcome = wait_turn(&client, &thread, &steer_id, 20_000);
    fs::write(&gate, "crash").expect("crash harness");
    let pending_outcome = pending_outcome.await;
    let pending_answer = completed_answer_from(pending_outcome);
    assert!(
        pending_answer.ends_with("pending crash steer"),
        "pending steer restarts fresh after the harness crash: {pending_answer}"
    );
    let active_outcome = wait_turn(&client, &thread, &first.id, 20_000).await;
    assert!(
        matches!(
            active_outcome,
            WaitOutcome::Completed {
                status: TurnOutcome::Failed,
                ..
            }
        ),
        "active turn fails when the harness crashes: {active_outcome:?}"
    );
    assert!(
        entries(&client, &thread).await.iter().any(|entry| matches!(
            &entry.data,
            EntryData::Prompt { text, .. } if text == "pending crash steer"
        )),
        "pending steer persisted its prompt on the fresh turn"
    );
    let digest = digest(pending_bytes);
    let Response::Attachment(attachment) = rpc_ok(
        &client,
        Request::AttachmentGet(methods::AttachmentGet {
            thread_id: thread.clone(),
            digest,
        }),
    )
    .await
    else {
        panic!("expected attachment");
    };
    assert_eq!(attachment.name, "crash-pending.txt");
    let next = send_turn(&client, &thread, "after crash", Vec::new()).await;
    let answer = completed_answer_from(wait_turn(&client, &thread, &next.id, 20_000).await);
    assert!(answer.ends_with("after crash"), "{answer}");
    server.shutdown().await;
}

#[tokio::test]
async fn cross_thread_pending_turn_id_conflicts_and_late_store_conflict_does_not_halt() {
    let daemon = Daemon::new(&echo_harness(""));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work");
    let (server, client) = daemon.start().await;
    let thread_a = launch(&client, &work).await;
    let thread_b = launch(&client, &work).await;
    let mut events = subscribe_thread(&client, &thread_a).await;
    let gate = daemon.root.join("turn-id-conflict");
    let gate_text = gate.display().to_string();
    let first = send_turn(
        &client,
        &thread_a,
        &format!("steer-tool {gate_text}"),
        Vec::new(),
    )
    .await;
    wait_for_tool_event(&mut events, &thread_a, "Steer tool", ToolStatus::Running).await;

    let shared_id = TurnId::new();
    let pending_bytes = b"late-conflict-pending";
    let pending = call(
        &client,
        methods::ThreadSend {
            id: thread_a.clone(),
            text: "pending shared".to_owned(),
            attachments: vec![attachment("late-conflict.txt", pending_bytes)],
            turn_id: Some(shared_id.clone()),
        },
    )
    .await;
    assert_eq!(
        pending,
        SendOutcome::Steering {
            turn_id: shared_id.clone()
        }
    );

    let foreign = rpc_err(
        &client,
        Request::ThreadSend(methods::ThreadSend {
            id: thread_b.clone(),
            text: "cross thread".to_owned(),
            attachments: vec![attachment("foreign.txt", b"foreign")],
            turn_id: Some(shared_id.clone()),
        }),
    )
    .await;
    assert_eq!(foreign.code, ErrorCode::Conflict, "{foreign}");
    assert!(
        entries(&client, &thread_b).await.is_empty(),
        "cross-thread conflict is rejected before admission"
    );

    let database = daemon.state.join("test/viz.sqlite");
    let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", database.display()))
        .await
        .expect("open raw database");
    #[expect(
        clippy::disallowed_methods,
        reason = "black-box test injects a foreign late-collision turn row to exercise the Conflict path"
    )]
    sqlx::query(
        "INSERT INTO turns (id, thread_id, status, prompt_json, origin, created_at, ended_at)
         VALUES (?, ?, 'failed', ?, 'user', 1, 1)",
    )
    .bind(shared_id.as_str())
    .bind(thread_b.as_str())
    .bind(r#"{"text":"foreign turn","attachments":[]}"#)
    .execute(&pool)
    .await
    .expect("insert foreign turn row");
    pool.close().await;

    fs::write(&gate, "go").expect("release tool");
    let active_outcome = wait_turn(&client, &thread_a, &first.id, 20_000).await;
    assert!(
        matches!(
            active_outcome,
            WaitOutcome::Completed {
                status: TurnOutcome::Cancelled,
                ..
            }
        ),
        "{active_outcome:?}"
    );
    let pending_outcome = wait_turn(&client, &thread_a, &shared_id, 20_000).await;
    assert!(
        matches!(
            pending_outcome,
            WaitOutcome::Completed {
                status: TurnOutcome::Cancelled,
                ..
            }
        ),
        "late store conflict discards the pending steer cleanly: {pending_outcome:?}"
    );
    assert_eq!(
        attachment_get_error(&client, &thread_a, pending_bytes)
            .await
            .code,
        ErrorCode::NotFound
    );
    let next = send_turn(&client, &thread_a, "after late conflict", Vec::new()).await;
    assert_eq!(
        completed_answer_from(wait_turn(&client, &thread_a, &next.id, 20_000).await),
        "echo: after late conflict",
        "late StoreError::Conflict must not halt the thread"
    );
    let detail = thread_detail(&client, &thread_a).await;
    assert_eq!(detail.summary.status, ThreadStatus::Idle);
    server.shutdown().await;
}

#[tokio::test]
async fn discarded_pending_steer_turn_id_can_be_retried_and_wait_turn_sees_success() {
    let daemon = Daemon::new(&echo_harness(""));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work");
    let (server, client) = daemon.start().await;
    let thread = launch(&client, &work).await;
    let mut events = subscribe_thread(&client, &thread).await;
    let gate = daemon.root.join("discard-retry");
    let gate_text = gate.display().to_string();
    let first = send_turn(
        &client,
        &thread,
        &format!("steer-tool {gate_text}"),
        Vec::new(),
    )
    .await;
    wait_for_tool_event(&mut events, &thread, "Steer tool", ToolStatus::Running).await;

    let steer_id = TurnId::new();
    let steering = call(
        &client,
        methods::ThreadSend {
            id: thread.clone(),
            text: "discarded steer".to_owned(),
            attachments: Vec::new(),
            turn_id: Some(steer_id.clone()),
        },
    )
    .await;
    assert_eq!(
        steering,
        SendOutcome::Steering {
            turn_id: steer_id.clone()
        }
    );
    rpc_ok(
        &client,
        Request::ThreadStop(methods::ThreadStop { id: thread.clone() }),
    )
    .await;
    let discarded = wait_turn(&client, &thread, &steer_id, 20_000).await;
    assert!(
        matches!(
            discarded,
            WaitOutcome::Completed {
                status: TurnOutcome::Cancelled,
                ..
            }
        ),
        "stop discards pending turn id: {discarded:?}"
    );
    let active = wait_turn(&client, &thread, &first.id, 20_000).await;
    assert!(matches!(
        active,
        WaitOutcome::Completed {
            status: TurnOutcome::Cancelled,
            ..
        }
    ));

    let retried = call(
        &client,
        methods::ThreadSend {
            id: thread.clone(),
            text: "retried steer".to_owned(),
            attachments: Vec::new(),
            turn_id: Some(steer_id.clone()),
        },
    )
    .await;
    let SendOutcome::Started(started) = retried else {
        panic!("expected retried turn to start, got {retried:?}");
    };
    assert_eq!(started.id, steer_id);
    let outcome = wait_turn(&client, &thread, &steer_id, 20_000).await;
    let answer = completed_answer_from(outcome);
    assert!(answer.ends_with("retried steer"), "{answer}");
    let again = wait_turn(&client, &thread, &steer_id, 20_000).await;
    assert!(
        matches!(
            again,
            WaitOutcome::Completed {
                status: TurnOutcome::Completed,
                ..
            }
        ),
        "wait_turn sees the durable successful retry, not the old discarded entry: {again:?}"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn pending_steer_admission_failure_is_visible_and_recovers() {
    let daemon = Daemon::new(&echo_harness(""));
    let needs_auth = common::secret_file(&daemon.root.join("needs-auth.secret"), "0");
    let env = format!(
        "[server.harnesses.echo.env]\n{}",
        common::harness_env(&[("VIZ_MOCK_ACP_NEEDS_AUTH", &needs_auth)])
    );
    daemon.write_config(&format!("{}{env}", echo_harness("")));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work");
    let (server, client) = daemon.start().await;
    let thread = launch(&client, &work).await;
    let mut events = subscribe_thread(&client, &thread).await;

    let gate = daemon.root.join("steer-admission-gate");
    let gate_text = gate.display().to_string();
    let first = send_turn(
        &client,
        &thread,
        &format!("steer-tool {gate_text}"),
        Vec::new(),
    )
    .await;
    wait_for_tool_event(&mut events, &thread, "Steer tool", ToolStatus::Running).await;

    let steer_id = TurnId::new();
    let steering = call(
        &client,
        methods::ThreadSend {
            id: thread.clone(),
            text: "pending admission".to_owned(),
            attachments: Vec::new(),
            turn_id: Some(steer_id.clone()),
        },
    )
    .await;
    assert_eq!(
        steering,
        SendOutcome::Steering {
            turn_id: steer_id.clone()
        }
    );

    fs::write(&needs_auth, "1").expect("require auth");
    rpc_ok(
        &client,
        Request::HarnessesRefresh(methods::HarnessesRefresh),
    )
    .await;
    fs::write(&gate, "go").expect("release tool");
    let active = wait_turn(&client, &thread, &first.id, 20_000).await;
    assert!(
        matches!(
            active,
            WaitOutcome::Completed {
                status: TurnOutcome::Cancelled,
                ..
            }
        ),
        "active turn cancels at the steer boundary: {active:?}"
    );
    let pending = wait_turn(&client, &thread, &steer_id, 20_000).await;
    assert!(
        matches!(
            &pending,
            WaitOutcome::Completed {
                status: TurnOutcome::Failed,
                error: Some(message),
                ..
            } if message.contains("authentication")
        ),
        "pending steer admission failure is a visible failure: {pending:?}"
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut noticed = false;
    while !noticed {
        let event = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("notice before timeout")
            .expect("event stream open");
        if let Event::Thread {
            thread_id,
            change:
                ThreadEvent::Notice {
                    level: viz_protocol::NoticeLevel::Error,
                    message,
                },
            ..
        } = event
            && thread_id == thread
            && message.contains("could not start steer turn")
            && message.contains("authentication")
        {
            noticed = true;
        }
    }
    assert!(
        entries(&client, &thread)
            .await
            .iter()
            .all(|entry| !matches!(
                &entry.data,
                EntryData::Prompt { text, .. } if text == "pending admission"
            )),
        "failed pending steer persisted no prompt"
    );
    let database = daemon.state.join("test/viz.sqlite");
    let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", database.display()))
        .await
        .expect("open raw database");
    #[expect(
        clippy::disallowed_methods,
        reason = "black-box test verifies the failed pending steer created no durable turn row"
    )]
    let count: i64 = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM turns WHERE id = ?")
        .bind(steer_id.as_str())
        .fetch_one(&pool)
        .await
        .expect("count turns");
    pool.close().await;
    assert_eq!(count, 0, "claim-time admission failure creates no turn row");
    let detail = thread_detail(&client, &thread).await;
    assert_eq!(detail.summary.status, ThreadStatus::Idle);
    assert!(detail.running_turn.is_none());

    fs::write(&needs_auth, "0").expect("allow auth");
    rpc_ok(
        &client,
        Request::HarnessesRefresh(methods::HarnessesRefresh),
    )
    .await;
    let next = send_turn(&client, &thread, "recovered", Vec::new()).await;
    assert_eq!(
        completed_answer_from(wait_turn(&client, &thread, &next.id, 20_000).await),
        "echo: recovered",
        "a subsequent valid send succeeds after admission failure"
    );
    server.shutdown().await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one opening-steer workflow verifies merged text, attachments, and single harness dispatch"
)]
async fn steering_during_opening_merges_the_undispatched_prompt_and_attachments() {
    let daemon = Daemon::new(&echo_harness(""));
    let gate = daemon.root.join("opening-steer-gate");
    let gate_text = gate.display().to_string();
    let gate_secret =
        common::secret_file(&daemon.root.join("opening-steer-gate.secret"), &gate_text);
    let prompt_log = daemon.root.join("opening-steer-prompts.jsonl");
    let log_secret = common::secret_file(
        &daemon.root.join("opening-steer-log.secret"),
        &prompt_log.to_string_lossy(),
    );
    let env = format!(
        "[server.harnesses.echo.env]\n{}",
        common::harness_env(&[
            ("VIZ_MOCK_ACP_LIVE_OPEN_GATE", &gate_secret),
            ("VIZ_MOCK_ACP_PROMPT_LOG", &log_secret),
        ])
    );
    daemon.write_config(&format!("{}{env}", echo_harness("")));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work");
    let (server, client) = daemon.start().await;
    let thread = launch(&client, &work).await;

    let first_bytes = b"first-opening-attachment";
    let first = send_turn(
        &client,
        &thread,
        "first opening prompt",
        vec![attachment("first.txt", first_bytes)],
    )
    .await;
    wait_for_file(
        &PathBuf::from(format!("{gate_text}.started")),
        Duration::from_secs(10),
    )
    .await;

    let steer_id = TurnId::new();
    let steer_bytes = b"steer-attachment";
    let steering = call(
        &client,
        methods::ThreadSend {
            id: thread.clone(),
            text: "steer follow-up".to_owned(),
            attachments: vec![attachment("steer.txt", steer_bytes)],
            turn_id: Some(steer_id.clone()),
        },
    )
    .await;
    assert_eq!(
        steering,
        SendOutcome::Steering {
            turn_id: steer_id.clone()
        }
    );
    fs::write(&gate, "go").expect("release opening gate");

    let answer = completed_answer_from(wait_turn(&client, &thread, &steer_id, 20_000).await);
    let first_at = answer
        .find("first opening prompt")
        .expect("merged answer includes the undispatched prompt");
    let steer_at = answer
        .find("steer follow-up")
        .expect("merged answer includes the steer prompt");
    assert!(first_at < steer_at, "prompt order is preserved: {answer}");
    let first_outcome = wait_turn(&client, &thread, &first.id, 20_000).await;
    assert!(
        matches!(
            first_outcome,
            WaitOutcome::Completed {
                status: TurnOutcome::Cancelled,
                ..
            }
        ),
        "the undispatched first turn still ends cancelled: {first_outcome:?}"
    );

    for (name, bytes) in [
        ("first.txt", &first_bytes[..]),
        ("steer.txt", &steer_bytes[..]),
    ] {
        let Response::Attachment(attachment) = rpc_ok(
            &client,
            Request::AttachmentGet(methods::AttachmentGet {
                thread_id: thread.clone(),
                digest: digest(bytes),
            }),
        )
        .await
        else {
            panic!("expected merged attachment {name}");
        };
        assert_eq!(attachment.name, name);
    }
    let log = fs::read_to_string(&prompt_log).expect("prompt log");
    let lines: Vec<&str> = log.lines().filter(|line| !line.trim().is_empty()).collect();
    assert_eq!(lines.len(), 1, "only one prompt reached the harness: {log}");
    assert!(
        lines[0].contains("first opening prompt") && lines[0].contains("steer follow-up"),
        "merged prompt reached the harness: {log}"
    );
    server.shutdown().await;
}
