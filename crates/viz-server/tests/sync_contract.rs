#![expect(
    clippy::wildcard_enum_match_arm,
    reason = "black-box test assertions extract expected wire variants"
)]

//! Protocol-3 sync contract against the real daemon: instance identity,
//! targeted workspace events, harness presence, and idempotent sends.

mod common;

use std::{fs, time::Duration};

use common::{Daemon, call, echo_harness, entries, launch, rpc_err, wait_turn};
use tokio::sync::broadcast;
use viz_protocol::{
    EntryData, ErrorCode, Event, HarnessPresence, HarnessProbeState, Request, ThreadEvent,
    ThreadId, ThreadStatus, ThreadSummary, TurnId, TurnOutcome, WaitOutcome, methods,
};

const PATIENCE: Duration = Duration::from_secs(20);

/// Waits for the first event `extract` accepts, failing on
/// `WorkspaceInvalidated` since none of these workflows should fall back to a
/// bulk refetch.
async fn next_matching<T>(
    events: &mut broadcast::Receiver<Event>,
    mut extract: impl FnMut(Event) -> Option<T> + Send,
) -> T {
    tokio::time::timeout(PATIENCE, async {
        loop {
            let event = events.recv().await.expect("event stream open");
            assert_ne!(
                event,
                Event::WorkspaceInvalidated,
                "unexpected bulk fallback"
            );
            if let Some(found) = extract(event) {
                return found;
            }
        }
    })
    .await
    .expect("matching event before timeout")
}

async fn next_summary(
    events: &mut broadcast::Receiver<Event>,
    id: &ThreadId,
    accept: impl Fn(&ThreadSummary) -> bool + Sync,
) -> ThreadSummary {
    next_matching(events, |event| match event {
        Event::ThreadSummaryUpserted(summary) if &summary.id == id && accept(&summary) => {
            Some(summary)
        }
        _ => None,
    })
    .await
}

#[tokio::test]
async fn hello_reports_one_instance_id_per_daemon_run() {
    let daemon = Daemon::new(&echo_harness(""));
    let (server, first) = daemon.start().await;
    let second = daemon.connect().await;
    let instance = first.hello().server_instance_id.clone();
    assert_ne!(instance, "");
    assert_eq!(second.hello().server_instance_id, instance);
    drop((first, second));
    server.shutdown().await;

    let server = daemon.start_server().await;
    let restarted = daemon.connect().await;
    assert_ne!(
        restarted.hello().server_instance_id,
        instance,
        "a restarted daemon mints a fresh instance id"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn thread_lifecycle_emits_targeted_workspace_events() {
    let daemon = Daemon::new(&echo_harness(""));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work");
    let (server, client) = daemon.start().await;
    let mut events = client.subscribe_events().expect("events");

    let thread = launch(&client, &work).await;
    let created = next_summary(&mut events, &thread, |_| true).await;
    assert_eq!(created.title, "Test thread");

    call(
        &client,
        methods::ThreadUpdate {
            id: thread.clone(),
            title: Some("Renamed".into()),
            archived: None,
            unread: None,
            harness: viz_protocol::Patch::Unchanged,
            settings: None,
        },
    )
    .await;
    next_summary(&mut events, &thread, |summary| summary.title == "Renamed").await;

    let turn = common::send(&client, &thread, "hello").await;
    next_summary(&mut events, &thread, |summary| {
        summary.status == ThreadStatus::Working
    })
    .await;
    let outcome = wait_turn(&client, &thread, &turn, 20_000).await;
    assert!(
        matches!(
            outcome,
            WaitOutcome::Completed {
                status: TurnOutcome::Completed,
                ..
            }
        ),
        "{outcome:?}"
    );
    next_summary(&mut events, &thread, |summary| {
        summary.status == ThreadStatus::Idle
    })
    .await;

    call(&client, methods::ThreadDelete { id: thread.clone() }).await;
    next_matching(&mut events, |event| {
        (event == Event::ThreadRemoved { id: thread.clone() }).then_some(())
    })
    .await;
    server.shutdown().await;
}

#[tokio::test]
async fn presence_tracks_the_harness_session_on_detail_and_live_events() {
    let daemon = Daemon::new(&echo_harness(""));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work");
    let (server, client) = daemon.start().await;
    let thread = launch(&client, &work).await;
    let baseline = call(&client, methods::ThreadSubscribe { id: thread.clone() }).await;
    assert_eq!(baseline.detail.presence, HarnessPresence::Closed);
    assert!(baseline.overlay.is_none());
    let mut events = client.subscribe_events().expect("events");

    let turn = common::send(&client, &thread, "hello").await;
    wait_turn(&client, &thread, &turn, 20_000).await;
    let mut presences = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let Event::Thread {
            change: ThreadEvent::Live { presence, .. },
            ..
        } = event
        {
            presences.push(presence);
        }
    }
    assert_eq!(
        presences.last(),
        Some(&HarnessPresence::Ready),
        "{presences:?}"
    );
    assert_eq!(
        common::thread_detail(&client, &thread).await.presence,
        HarnessPresence::Ready
    );
    server.shutdown().await;
}

#[tokio::test]
async fn harnesses_refresh_returns_and_broadcasts_the_catalog() {
    let daemon = Daemon::new(&echo_harness(""));
    let (server, client) = daemon.start().await;
    let mut events = client.subscribe_events().expect("events");
    let harnesses = call(&client, methods::HarnessesRefresh).await;
    assert_eq!(
        harnesses
            .iter()
            .map(|harness| (harness.id.as_str(), &harness.probe_state))
            .collect::<Vec<_>>(),
        vec![("echo", &HarnessProbeState::Ready)]
    );
    let broadcast = next_matching(&mut events, |event| match event {
        Event::HarnessesChanged { harnesses } => Some(harnesses),
        _ => None,
    })
    .await;
    assert_eq!(broadcast, harnesses);
    server.shutdown().await;
}

#[tokio::test]
async fn thread_send_with_turn_id_is_idempotent_per_thread() {
    let daemon = Daemon::new(&echo_harness(""));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work");
    let (server, client) = daemon.start().await;
    let thread = launch(&client, &work).await;
    let other = launch(&client, &work).await;
    let turn_id = TurnId::new();
    let send = |id: &ThreadId| methods::ThreadSend {
        id: id.clone(),
        text: "only once".into(),
        attachments: Vec::new(),
        turn_id: Some(turn_id.clone()),
    };

    let first = call(&client, send(&thread)).await;
    assert_eq!(first.id, turn_id);
    let retried = call(&client, send(&thread)).await;
    assert_eq!(retried.id, turn_id, "a retry returns the existing turn");
    wait_turn(&client, &thread, &turn_id, 20_000).await;
    let prompts = entries(&client, &thread)
        .await
        .into_iter()
        .filter(
            |entry| matches!(&entry.data, EntryData::Prompt { text, .. } if text == "only once"),
        )
        .count();
    assert_eq!(prompts, 1, "the retried send enqueued no second turn");
    let detail = common::thread_detail(&client, &thread).await;
    assert_eq!(detail.queued_turns.len(), 0);
    assert!(detail.running_turn.is_none());

    let conflict = rpc_err(&client, Request::from(send(&other))).await;
    assert_eq!(conflict.code, ErrorCode::Conflict, "{conflict}");
    assert_eq!(entries(&client, &other).await.len(), 0);
    server.shutdown().await;
}
