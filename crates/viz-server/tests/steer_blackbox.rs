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
    AttachmentInput, EntryCursor, EntryData, ErrorCode, Event, Request, Response, SendOutcome,
    ThreadEvent, ThreadId, ThreadLiveState, ThreadStatus, ToolStatus, TurnId, TurnOutcome,
    WaitOutcome, methods,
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

    let mut events = client.subscribe_events().expect("events");
    let _baseline = rpc_ok(
        &client,
        Request::ThreadSubscribe(methods::ThreadSubscribe { id: thread.clone() }),
    )
    .await;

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
    wait_for_file(
        &PathBuf::from(format!("{gate_text}.tool_open")),
        Duration::from_secs(10),
    )
    .await;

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
    tokio::time::sleep(Duration::from_millis(200)).await;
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
    let first = send_turn(&client, &thread, "wait-cancel", Vec::new()).await;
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
    let gate = daemon.root.join("steer-conflict-regate");
    let gate_text = gate.display().to_string();
    let first = send_turn(
        &client,
        &thread,
        &format!("steer-tool {gate_text}"),
        Vec::new(),
    )
    .await;
    wait_for_file(
        &PathBuf::from(format!("{gate_text}.tool_open")),
        Duration::from_secs(10),
    )
    .await;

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

    let wait_pending = wait_turn(&client, &thread, &steer_id, 10_000);
    let stop = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        rpc_ok(
            &client,
            Request::ThreadStop(methods::ThreadStop { id: thread.clone() }),
        )
        .await;
    };
    let (pending_outcome, ()) = tokio::join!(wait_pending, stop);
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
    let gate = daemon.root.join("steer-stop-gate");
    let gate_text = gate.display().to_string();
    let first = send_turn(
        &client,
        &thread,
        &format!("steer-tool {gate_text}"),
        Vec::new(),
    )
    .await;
    wait_for_file(
        &PathBuf::from(format!("{gate_text}.tool_open")),
        Duration::from_secs(10),
    )
    .await;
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
    let wait_pending = wait_turn(&client, &thread, &steer_id, 10_000);
    let stop = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        rpc_ok(
            &client,
            Request::ThreadStop(methods::ThreadStop { id: thread.clone() }),
        )
        .await;
    };
    let (pending, ()) = tokio::join!(wait_pending, stop);
    let active = wait_turn(&client, &thread, &first.id, 10_000).await;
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
