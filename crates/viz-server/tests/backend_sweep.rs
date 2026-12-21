//! Black-box regressions for the backend sweep fixes.

mod catalog_support;
mod common;

use std::{collections::BTreeMap, fs, path::PathBuf, time::Duration};

use catalog_support::{
    FAST, Fixture, find_harness, launch_ok, launch_request, model_log_lines, wait_for_log_line,
    workspace_snapshot,
};
use common::{
    Daemon, call, completed_answer_from, echo_harness, entries, launch, rpc_err, send_turn,
    wait_for_file, wait_turn,
};
use viz_protocol::{
    AttachmentInput, ErrorCode, Event, Patch, Request, Response, ThreadSettings, ThreadStatus,
    TurnOutcome, WaitOutcome, methods,
};
use viz_rpc::RawClient;

#[tokio::test]
async fn initial_prompt_launch_publishes_working_summary() {
    let fixture = Fixture::new();
    let echo = viz_testkit::mock_acp_harness("echo", "Echo fixture", &[]);
    fixture.configure(&[echo], "", FAST);
    let (server, client) = fixture.start().await;
    let events = client.subscribe_events().expect("events");
    let work = fixture.root.join("work");
    fs::create_dir_all(&work).expect("work dir");
    let detail = launch_ok(
        &client,
        launch_request(
            &work,
            Some("echo"),
            ThreadSettings::default(),
            Some("quick"),
            None,
        ),
    )
    .await;
    assert_eq!(
        detail.summary.status,
        ThreadStatus::Working,
        "an initial-prompt thread starts Working"
    );
    let mut events = events;
    let mut saw_working = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !saw_working {
        let event = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("summary event before timeout")
            .expect("event stream open");
        if let Event::ThreadSummaryUpserted(summary) = event
            && summary.id == detail.summary.id
            && summary.status == ThreadStatus::Working
        {
            saw_working = true;
        }
    }
    server.shutdown().await;
}

#[tokio::test]
async fn invalid_attachment_on_send_returns_invalid_input() {
    let daemon = Daemon::new(&echo_harness(""));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work dir");
    let (server, client) = daemon.start().await;
    let thread = launch(&client, &work).await;
    let error = rpc_err(
        &client,
        Request::ThreadSend(methods::ThreadSend {
            id: thread.clone(),
            text: "bad attachment".to_owned(),
            attachments: vec![AttachmentInput {
                name: "bad.txt".to_owned(),
                mime: "text/plain".to_owned(),
                data_base64: "not base64".to_owned(),
            }],
            turn_id: None,
        }),
    )
    .await;
    assert_eq!(error.code, ErrorCode::InvalidInput, "{error}");
    assert_eq!(entries(&client, &thread).await.len(), 0);
    server.shutdown().await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one ordered scenario proves active events flow while discovery resolves"
)]
async fn catalog_resolve_does_not_block_an_active_actor() {
    let fixture = Fixture::new();
    let config_gate = fixture.root.join("config-gate");
    let config_started = PathBuf::from(format!("{}.started", config_gate.display()));
    fs::write(&config_gate, "").expect("allow first-turn config changes");
    let config_gate_value = fixture.secret("config-gate-path", &config_gate.to_string_lossy());
    let echo = viz_testkit::mock_acp_harness("echo", "Echo fixture", &[]);
    let env = Fixture::env_block("echo", &[("VIZ_MOCK_ACP_CONFIG_GATE", &config_gate_value)]);
    fixture.configure(&[echo], &env, FAST);
    let (server, client) = fixture.start().await;
    let detail = launch_ok(
        &client,
        launch_request(
            &fixture.root,
            Some("echo"),
            ThreadSettings::default(),
            Some("settings"),
            None,
        ),
    )
    .await;
    let thread = detail.summary.id.clone();
    let first = detail.running_turn.expect("running turn");
    assert_eq!(
        completed_answer_from(wait_turn(&client, &thread, &first.id, 20_000).await),
        "echo: mode=full-access model=echo thinking=-"
    );
    fs::remove_file(&config_gate).expect("block future config mutations");
    let hold = fixture.root.join("resolve-hold");
    let done = fixture.root.join("resolve-flood-done");
    let flood = send_turn(
        &client,
        &thread,
        &format!("paced-flood {} 80 5 {}", hold.display(), done.display()),
        Vec::new(),
    )
    .await;
    wait_for_file(
        &PathBuf::from(format!("{}.started", hold.display())),
        Duration::from_secs(10),
    )
    .await;
    let update_client = client.clone();
    let update_thread = thread.clone();
    let update = tokio::spawn(async move {
        update_client
            .call_raw(Request::ThreadUpdate(methods::ThreadUpdate {
                id: update_thread,
                title: None,
                archived: None,
                unread: None,
                harness: Patch::Unchanged,
                settings: Some(ThreadSettings {
                    model: Some("deep".to_owned()),
                    thinking: Some("high".to_owned()),
                    options: BTreeMap::new(),
                }),
            }))
            .await
    });
    wait_for_file(&config_started, Duration::from_secs(10)).await;
    fs::write(&hold, "go").expect("release paced flood");
    wait_for_file(&done, Duration::from_secs(10)).await;
    let outcome = wait_turn(&client, &thread, &flood.id, 20_000).await;
    let answer = completed_answer_from(outcome);
    assert!(answer.contains("p79"), "flood completed: {answer}");
    fs::write(&config_gate, "go").expect("release targeted discovery");
    let updated = tokio::time::timeout(Duration::from_secs(10), update)
        .await
        .expect("update finished after discovery")
        .expect("join update")
        .expect("update rpc");
    let Response::Thread(updated) = updated else {
        panic!("expected thread detail, got {updated:?}");
    };
    assert_eq!(updated.summary.settings.model.as_deref(), Some("deep"));
    assert_eq!(updated.summary.settings.thinking.as_deref(), Some("high"));
    server.shutdown().await;
}

#[tokio::test]
async fn background_refresh_serves_last_known_state() {
    let fixture = Fixture::new();
    let spawn_log = fixture.root.join("spawn.log");
    let gate = fixture.root.join("gate");
    let release = fixture.root.join("release");
    let down = fixture.root.join("down");
    let harness =
        fixture.gated_script_harness("echo", "Script fixture", &spawn_log, &gate, &release, &down);
    fixture.configure(&[harness], "", FAST);
    let (server, client) = fixture.start().await;
    let ready = workspace_snapshot(&client).await;
    assert_eq!(
        find_harness(&ready.harnesses, "echo").probe_state,
        viz_protocol::HarnessProbeState::Ready
    );
    let initial_spawns = model_log_lines(&spawn_log).len();
    fs::write(&gate, "hold").expect("hold refresh probe");
    let refresh_client = client.clone();
    let refresh = tokio::spawn(async move { refresh_client.call(methods::HarnessesRefresh).await });
    wait_for_log_line(&spawn_log, initial_spawns + 1).await;
    let detail = tokio::time::timeout(
        Duration::from_secs(2),
        call(
            &client,
            launch_request(
                &fixture.root,
                Some("echo"),
                ThreadSettings::default(),
                None,
                None,
            ),
        ),
    )
    .await
    .expect("launch must not block on background refresh");
    assert_eq!(detail.summary.harness.as_deref(), Some("echo"));
    let snapshot = workspace_snapshot(&client).await;
    assert_eq!(
        find_harness(&snapshot.harnesses, "echo").probe_state,
        viz_protocol::HarnessProbeState::Ready,
        "last-known catalog state stays visible while refreshing"
    );
    fs::write(&release, "go").expect("release refresh probe");
    let refreshed = refresh.await.expect("join refresh").expect("refresh");
    assert!(refreshed.iter().any(|harness| harness.id == "echo"
        && harness.probe_state == viz_protocol::HarnessProbeState::Ready));
    server.shutdown().await;
}

#[tokio::test]
async fn shutdown_is_not_stalled_by_catalog_discovery() {
    let fixture = Fixture::new();
    let config_gate = fixture.root.join("shutdown-config-gate");
    let config_started = PathBuf::from(format!("{}.started", config_gate.display()));
    let config_gate_value = fixture.secret("config-gate-path", &config_gate.to_string_lossy());
    let echo = viz_testkit::mock_acp_harness("echo", "Echo fixture", &[]);
    let env = Fixture::env_block("echo", &[("VIZ_MOCK_ACP_CONFIG_GATE", &config_gate_value)]);
    fixture.configure(&[echo], &env, FAST);
    let (server, client) = fixture.start().await;
    let launch_client = client.clone();
    let launch_root = fixture.root.clone();
    let launch = tokio::spawn(async move {
        launch_client
            .call(launch_request(
                &launch_root,
                Some("echo"),
                ThreadSettings {
                    model: Some("deep".to_owned()),
                    thinking: Some("high".to_owned()),
                    ..ThreadSettings::default()
                },
                Some("blocked"),
                None,
            ))
            .await
    });
    wait_for_file(&config_started, Duration::from_secs(10)).await;
    tokio::time::timeout(Duration::from_secs(5), server.shutdown())
        .await
        .expect("server shutdown must not wait for catalog discovery");
    launch.abort();
    let _launch_result = launch.await;
}

#[tokio::test]
async fn invalidate_live_reprobes_in_the_background() {
    let fixture = Fixture::new();
    let reject = fixture.secret("reject-live-model", "deep");
    let echo = viz_testkit::mock_acp_harness("echo", "Echo fixture", &[]);
    let env = Fixture::env_block("echo", &[("VIZ_MOCK_ACP_REJECT_LIVE_MODEL", &reject)]);
    fixture.configure(&[echo], &env, FAST);
    let (server, client) = fixture.start().await;
    let detail = launch_ok(
        &client,
        launch_request(
            &fixture.root,
            Some("echo"),
            ThreadSettings {
                model: Some("deep".to_owned()),
                thinking: Some("low".to_owned()),
                ..ThreadSettings::default()
            },
            Some("must fail"),
            None,
        ),
    )
    .await;
    let turn = detail.running_turn.expect("running turn");
    let outcome = wait_turn(&client, &detail.summary.id, &turn.id, 20_000).await;
    assert!(matches!(
        &outcome,
        WaitOutcome::Completed {
            status: TurnOutcome::Failed,
            ..
        }
    ));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let snapshot = workspace_snapshot(&client).await;
        let echo = find_harness(&snapshot.harnesses, "echo");
        if echo.probe_state == viz_protocol::HarnessProbeState::Ready {
            assert_ne!(echo.options.len(), 0);
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "invalidate_live did not re-probe the stale harness: {:?}",
            echo.probe_state
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    server.shutdown().await;
}

#[tokio::test]
async fn invalid_launch_attachment_returns_invalid_input() {
    let daemon = Daemon::new(&echo_harness(""));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work dir");
    let (server, client) = daemon.start().await;
    let error = rpc_err(
        &client,
        Request::ThreadLaunch(methods::ThreadLaunch {
            cwd: work.to_string_lossy().into_owned(),
            parent: None,
            thread_id: None,
            turn_id: None,
            title: None,
            worktree_branch: None,
            harness: Some("echo".to_owned()),
            settings: ThreadSettings::default(),
            prompt: Some("bad".to_owned()),
            attachments: vec![AttachmentInput {
                name: "bad.txt".to_owned(),
                mime: "text/plain".to_owned(),
                data_base64: "not base64".to_owned(),
            }],
        }),
    )
    .await;
    assert_eq!(error.code, ErrorCode::InvalidInput, "{error}");
    server.shutdown().await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one ordered scenario disconnects mid-launch and verifies durable handoff"
)]
async fn launch_commit_and_handoff_survive_client_disconnect() {
    let fixture = Fixture::new();
    let config_gate = fixture.root.join("disconnect-config-gate");
    let config_started = PathBuf::from(format!("{}.started", config_gate.display()));
    let config_gate_value = fixture.secret("config-gate-path", &config_gate.to_string_lossy());
    let echo = viz_testkit::mock_acp_harness("echo", "Echo fixture", &[]);
    let env = Fixture::env_block("echo", &[("VIZ_MOCK_ACP_CONFIG_GATE", &config_gate_value)]);
    fixture.configure(&[echo], &env, FAST);
    let server = fixture.start_server().await;
    let socket = fixture.socket.clone();
    let root = fixture.root.clone();
    let task = tokio::spawn(async move {
        let raw = RawClient::connect_unix(&socket)
            .await
            .expect("connect raw")
            .negotiate()
            .await
            .expect("negotiate");
        let mut params = launch_request(
            &root,
            Some("echo"),
            ThreadSettings {
                model: Some("deep".to_owned()),
                thinking: Some("high".to_owned()),
                ..ThreadSettings::default()
            },
            Some("survives"),
            None,
        );
        params.title = Some("Disconnected launch".to_owned());
        raw.call_raw(Request::ThreadLaunch(params)).await
    });
    wait_for_file(&config_started, Duration::from_secs(10)).await;
    task.abort();
    assert!(task.await.is_err(), "aborted launch rpc");
    fs::write(&config_gate, "go").expect("release discovery");
    let client = fixture.connect().await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let thread = loop {
        let snapshot = workspace_snapshot(&client).await;
        if let Some(summary) = snapshot
            .threads
            .iter()
            .find(|summary| summary.title == "Disconnected launch")
        {
            break summary.id.clone();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "mutating launch did not survive client disconnect"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let snapshot = workspace_snapshot(&client).await;
        let summary = snapshot
            .threads
            .iter()
            .find(|summary| summary.id == thread)
            .expect("thread summary");
        if summary.status == ThreadStatus::Idle
            && entries(&client, &thread).await.iter().any(|entry| {
                matches!(
                    &entry.data,
                    viz_protocol::EntryData::Text { text } if text.contains("survives")
                )
            })
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "initial turn did not complete after disconnect"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    server.shutdown().await;
}
