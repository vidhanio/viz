//! Multi-environment `FleetClient` integration tests over in-process daemons.

mod support;

use std::{fs, time::Duration};

use support::{
    ServerData, TestServer, fast_options, sample_detail, sample_entry, sample_thread, sample_turn,
};
use tokio::sync::mpsc;
use viz_client::{
    ConfiguredEndpoint, ConnectionStatus, Endpoint, EnvId, EnvState, FleetClient, FleetState,
    PromptSubmission, ThreadKey,
    protocol::{
        DeltaKind, EntryData, EntryId, Event, NoticeLevel, Request, RpcError, SendOutcome,
        ThreadEvent, ThreadId, TurnId, TurnStatus, methods,
    },
};

async fn wait_fleet<F>(fleet: &FleetClient, predicate: F) -> std::sync::Arc<FleetState>
where
    F: Fn(&FleetState) -> bool,
{
    let mut state = fleet.subscribe();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let matched = {
            let current = state.borrow();
            predicate(current.as_ref())
        };
        if matched {
            return state.borrow().clone();
        }
        let now = tokio::time::Instant::now();
        assert!(
            now < deadline,
            "fleet condition was not reached before timeout"
        );
        tokio::time::timeout(deadline - now, state.changed())
            .await
            .expect("fleet state change before timeout")
            .expect("fleet task alive");
    }
}

fn env_key(env: &EnvId, thread: &ThreadId) -> ThreadKey {
    ThreadKey::new(env.clone(), thread.clone())
}

fn drain_requests(receiver: &mut mpsc::UnboundedReceiver<Request>) -> Vec<Request> {
    let mut requests = Vec::new();
    while let Ok(request) = receiver.try_recv() {
        requests.push(request);
    }
    requests
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one fleet workflow verifies merge, routing, and revision stamps in order"
)]
async fn fleet_merges_envs_and_routes_monotonically() {
    let local_thread_id = ThreadId::new();
    let peer_thread_id = ThreadId::new();
    let local_turn = sample_turn(
        &local_thread_id,
        TurnId::new(),
        2,
        TurnStatus::Running,
        "local prompt",
    );
    let peer_turn = sample_turn(
        &peer_thread_id,
        TurnId::new(),
        1,
        TurnStatus::Running,
        "peer prompt",
    );
    let mut local_data = ServerData::new(sample_thread(local_thread_id.clone(), "Local thread"));
    local_data.environment = "local".into();
    local_data.send_result = Ok(SendOutcome::Started(local_turn.clone()));
    let (local_log_tx, mut local_log_rx) = mpsc::unbounded_channel();
    local_data.log = Some(local_log_tx);
    let mut peer_data = ServerData::new(sample_thread(peer_thread_id.clone(), "Peer thread"));
    peer_data.environment = "peer".into();
    peer_data.send_result = Ok(SendOutcome::Started(peer_turn.clone()));
    let (peer_log_tx, mut peer_log_rx) = mpsc::unbounded_channel();
    peer_data.log = Some(peer_log_tx);
    let mut local_server = TestServer::start(local_data);
    let mut peer_server = TestServer::start(peer_data);
    let local_env = EnvId::local();
    let peer_env = EnvId::parse("peer").expect("peer env");
    let endpoints = vec![
        ConfiguredEndpoint {
            id: local_env.clone(),
            endpoint: local_server.endpoint(),
            local: true,
        },
        ConfiguredEndpoint {
            id: peer_env.clone(),
            endpoint: peer_server.endpoint(),
            local: false,
        },
    ];
    let fleet = FleetClient::connect(endpoints, local_env.clone(), fast_options());
    let local_control = local_server.next_connection().await;
    let _peer_control = peer_server.next_connection().await;
    let local_key = env_key(&local_env, &local_thread_id);
    let peer_key = env_key(&peer_env, &peer_thread_id);
    let connected = wait_fleet(&fleet, |state| {
        state.env(&local_env).is_some_and(EnvState::is_connected)
            && state.env(&peer_env).is_some_and(EnvState::is_connected)
            && state.summary(&local_key).is_some()
            && state.summary(&peer_key).is_some()
    })
    .await;
    assert_eq!(connected.default_env(), &local_env);
    assert_eq!(
        connected
            .envs()
            .iter()
            .map(|env| env.id.as_str())
            .collect::<Vec<_>>(),
        vec!["local", "peer"]
    );
    assert_eq!(
        connected
            .env(&local_env)
            .and_then(|env| env.hello())
            .map(|hello| hello.environment.as_str()),
        Some("local")
    );
    assert_eq!(
        connected
            .env(&peer_env)
            .and_then(|env| env.hello())
            .map(|hello| hello.environment.as_str()),
        Some("peer")
    );
    let local_rev = connected.env(&local_env).expect("local env").workspace_rev;
    let peer_rev = connected.env(&peer_env).expect("peer env").workspace_rev;
    let fleet_rev = connected.fleet_rev();

    fleet
        .open_thread(&local_key)
        .await
        .expect("open local thread");
    let after_local = wait_fleet(&fleet, |state| state.thread(&local_key).is_some()).await;
    assert!(after_local.fleet_rev() > fleet_rev);
    let local_after = after_local.env(&local_env).expect("local env");
    assert!(local_after.workspace_rev > local_rev);
    assert_eq!(
        after_local.env(&peer_env).expect("peer env").workspace_rev,
        peer_rev
    );
    let local_thread_rev = local_after
        .workspace
        .thread(&local_thread_id)
        .expect("local view")
        .thread_rev();
    assert!(local_after.workspace.thread(&peer_thread_id).is_none());

    fleet
        .open_thread(&peer_key)
        .await
        .expect("open peer thread");
    let after_peer = wait_fleet(&fleet, |state| state.thread(&peer_key).is_some()).await;
    assert!(after_peer.fleet_rev() > after_local.fleet_rev());
    let peer_after = after_peer.env(&peer_env).expect("peer env");
    assert!(peer_after.workspace_rev > peer_rev);
    assert!(after_peer.thread(&peer_key).is_some());
    assert!(after_peer.thread(&local_key).is_some());
    assert_eq!(
        after_peer.env(&local_env).expect("local env").workspace_rev,
        local_after.workspace_rev,
        "opening a peer thread must not touch local"
    );

    let before_send = fleet.state();
    let outcome = fleet
        .send(
            &local_env,
            PromptSubmission::new(local_thread_id.clone(), "local prompt"),
        )
        .await
        .expect("send local");
    assert_eq!(outcome.turn_id(), &local_turn.id);
    let after_send = wait_fleet(&fleet, |state| {
        state.thread(&local_key).is_some_and(|view| {
            view.turns()
                .iter()
                .any(|turn| turn.id == local_turn.id && turn.status == TurnStatus::Running)
        })
    })
    .await;
    assert!(after_send.fleet_rev() > before_send.fleet_rev());
    assert!(
        after_send
            .thread(&local_key)
            .expect("local view")
            .thread_rev()
            > local_thread_rev
    );
    assert_eq!(
        after_send
            .thread(&peer_key)
            .expect("peer view")
            .thread_rev(),
        before_send
            .thread(&peer_key)
            .expect("peer view")
            .thread_rev()
    );
    let local_requests = drain_requests(&mut local_log_rx);
    assert!(local_requests.iter().any(|request| matches!(
        request,
        Request::ThreadSend(methods::ThreadSend { id, .. }) if id == &local_thread_id
    )));
    let peer_requests = drain_requests(&mut peer_log_rx);
    assert!(
        !peer_requests
            .iter()
            .any(|request| matches!(request, Request::ThreadSend(_)))
    );

    let detail = fleet
        .call(
            &peer_env,
            methods::ThreadGet {
                id: peer_thread_id.clone(),
            },
        )
        .await
        .expect("peer thread get");
    assert_eq!(detail.summary.title, "Peer thread");
    let harnesses = fleet
        .refresh_harnesses(&peer_env)
        .await
        .expect("refresh peer harnesses");
    assert_eq!(harnesses.len(), 1);
    assert_eq!(harnesses[0].id, "echo");
    assert!(fleet.client(&peer_env).is_some());
    let missing = EnvId::parse("missing").expect("missing env");
    assert!(fleet.client(&missing).is_none());
    assert!(matches!(
        fleet
            .call(&missing, methods::SubscriptionsRefresh)
            .await,
        Err(viz_client::Error::UnknownEnv(env)) if env == missing
    ));

    let before_delta = fleet.state();
    let live_id = EntryId::new();
    local_control
        .push_thread(
            &local_thread_id,
            ThreadEvent::StreamDelta {
                entry_id: live_id.clone(),
                kind: DeltaKind::Text,
                chunk: "live".into(),
            },
        )
        .await;
    let after_delta = wait_fleet(&fleet, |state| {
        state
            .thread(&local_key)
            .is_some_and(|view| view.overlay().get(&live_id).is_some())
    })
    .await;
    assert!(
        after_delta
            .thread(&local_key)
            .expect("local view")
            .thread_rev()
            > before_delta
                .thread(&local_key)
                .expect("local view")
                .thread_rev()
    );

    let before_close = fleet.state();
    fleet
        .close_thread(&local_key)
        .await
        .expect("close local thread");
    let after_close = wait_fleet(&fleet, |state| state.thread(&local_key).is_none()).await;
    assert!(
        after_close
            .env(&local_env)
            .expect("local env")
            .workspace_rev
            > before_close
                .env(&local_env)
                .expect("local env")
                .workspace_rev
    );
    assert!(after_close.thread(&peer_key).is_some());
    let local_requests = drain_requests(&mut local_log_rx);
    assert!(local_requests.iter().any(|request| matches!(
        request,
        Request::ThreadUnsubscribe(methods::ThreadUnsubscribe { id }) if id == &local_thread_id
    )));
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one isolation workflow stops, uses, and restarts a peer daemon in order"
)]
async fn offline_peer_does_not_disturb_healthy_local_env() {
    let local_thread_id = ThreadId::new();
    let peer_thread_id = ThreadId::new();
    let local_turn = sample_turn(
        &local_thread_id,
        TurnId::new(),
        1,
        TurnStatus::Running,
        "while peer down",
    );
    let mut local_data = ServerData::new(sample_thread(local_thread_id.clone(), "Local"));
    local_data.environment = "local".into();
    local_data.send_result = Ok(SendOutcome::Started(local_turn.clone()));
    let mut peer_data = ServerData::new(sample_thread(peer_thread_id.clone(), "Peer"));
    peer_data.environment = "peer".into();
    let mut peer_data_restart = peer_data.clone();
    let refreshed_peer = sample_thread(peer_thread_id.clone(), "Peer refreshed");
    peer_data_restart.snapshot.threads = vec![refreshed_peer.clone()];
    peer_data_restart.thread_mut(&peer_thread_id).detail = sample_detail(refreshed_peer);
    let refreshed_entry = sample_entry(
        1,
        EntryId::new(),
        peer_thread_id.clone(),
        None,
        EntryData::Text {
            text: "resubscribed".into(),
        },
    );
    peer_data_restart.set_page(&peer_thread_id, vec![refreshed_entry.clone()], Vec::new());
    let mut local_server = TestServer::start(local_data);
    let mut peer_server = TestServer::start(peer_data);
    let local_env = EnvId::local();
    let peer_env = EnvId::parse("peer").expect("peer env");
    let fleet = FleetClient::connect(
        vec![
            ConfiguredEndpoint {
                id: local_env.clone(),
                endpoint: local_server.endpoint(),
                local: true,
            },
            ConfiguredEndpoint {
                id: peer_env.clone(),
                endpoint: peer_server.endpoint(),
                local: false,
            },
        ],
        local_env.clone(),
        fast_options(),
    );
    let local_control = local_server.next_connection().await;
    let _peer_control = peer_server.next_connection().await;
    let local_key = env_key(&local_env, &local_thread_id);
    let peer_key = env_key(&peer_env, &peer_thread_id);
    wait_fleet(&fleet, |state| {
        state.env(&local_env).is_some_and(EnvState::is_connected)
            && state.env(&peer_env).is_some_and(EnvState::is_connected)
    })
    .await;
    fleet
        .open_thread(&local_key)
        .await
        .expect("open local thread");
    fleet
        .open_thread(&peer_key)
        .await
        .expect("open peer thread");
    wait_fleet(&fleet, |state| {
        state.thread(&local_key).is_some() && state.thread(&peer_key).is_some()
    })
    .await;

    peer_server.stop().await;
    fleet.reconnect(&peer_env).expect("trigger peer retry");
    let during_outage = wait_fleet(&fleet, |state| {
        state
            .env(&peer_env)
            .is_some_and(|env| matches!(env.status, ConnectionStatus::Reconnecting { .. }))
            && state.env(&local_env).is_some_and(EnvState::is_connected)
    })
    .await;
    assert!(during_outage.thread(&local_key).is_some());

    let live_id = EntryId::new();
    local_control
        .push_thread(
            &local_thread_id,
            ThreadEvent::StreamDelta {
                entry_id: live_id.clone(),
                kind: DeltaKind::Text,
                chunk: "still healthy".into(),
            },
        )
        .await;
    wait_fleet(&fleet, |state| {
        state
            .thread(&local_key)
            .is_some_and(|view| view.overlay().get(&live_id).is_some())
    })
    .await;
    let outcome = fleet
        .send(
            &local_env,
            PromptSubmission::new(local_thread_id.clone(), "while peer down"),
        )
        .await
        .expect("local send during peer outage");
    assert_eq!(outcome.turn_id(), &local_turn.id);
    wait_fleet(&fleet, |state| {
        state
            .thread(&local_key)
            .is_some_and(|view| view.turns().iter().any(|turn| turn.id == local_turn.id))
    })
    .await;

    let local_before_restart = fleet
        .state()
        .thread(&local_key)
        .expect("local view")
        .thread_rev();
    peer_server.update(peer_data_restart);
    peer_server.restart();
    let new_peer_control = peer_server.next_connection().await;
    let after_restart = wait_fleet(&fleet, |state| {
        state
            .env(&peer_env)
            .is_some_and(|env| env.is_connected() && env.hello().is_some())
            && state.thread(&peer_key).is_some_and(|view| {
                view.detail().summary.title == "Peer refreshed"
                    && view
                        .entries()
                        .iter()
                        .any(|entry| entry.id == refreshed_entry.id)
            })
    })
    .await;
    assert!(
        after_restart
            .env(&local_env)
            .is_some_and(EnvState::is_connected)
    );
    assert!(after_restart.thread(&local_key).is_some());
    assert_eq!(
        after_restart
            .thread(&local_key)
            .expect("local view")
            .thread_rev(),
        local_before_restart,
        "peer reconnect must not disturb local thread state"
    );

    let peer_live = EntryId::new();
    new_peer_control
        .push_thread(
            &peer_thread_id,
            ThreadEvent::StreamDelta {
                entry_id: peer_live.clone(),
                kind: DeltaKind::Text,
                chunk: "peer back".into(),
            },
        )
        .await;
    let after_peer_live = wait_fleet(&fleet, |state| {
        state
            .thread(&peer_key)
            .is_some_and(|view| view.overlay().get(&peer_live).is_some())
    })
    .await;
    assert!(
        after_peer_live
            .thread(&local_key)
            .is_some_and(|view| view.overlay().get(&live_id).is_some()),
        "local overlay remains independent of peer reconnect"
    );
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one resubscribe workflow deletes one thread across a reconnect in order"
)]
async fn reconnect_resubscribes_open_threads_independently() {
    let first_id = ThreadId::new();
    let second_id = ThreadId::new();
    let first = sample_thread(first_id.clone(), "First");
    let second = sample_thread(second_id.clone(), "Second");
    let mut data = ServerData::new(first);
    data.add_thread(second);
    let mut server = TestServer::start(data.clone());
    let local_env = EnvId::local();
    let fleet = FleetClient::connect(
        vec![ConfiguredEndpoint {
            id: local_env.clone(),
            endpoint: server.endpoint(),
            local: true,
        }],
        local_env.clone(),
        fast_options(),
    );
    let control = server.next_connection().await;
    let first_key = env_key(&local_env, &first_id);
    let second_key = env_key(&local_env, &second_id);
    wait_fleet(&fleet, |state| {
        state.env(&local_env).is_some_and(EnvState::is_connected)
            && state.summary(&first_key).is_some()
            && state.summary(&second_key).is_some()
    })
    .await;
    fleet
        .open_thread(&first_key)
        .await
        .expect("open first thread");
    fleet
        .open_thread(&second_key)
        .await
        .expect("open second thread");
    wait_fleet(&fleet, |state| {
        state.thread(&first_key).is_some() && state.thread(&second_key).is_some()
    })
    .await;

    let mut updated = data;
    updated
        .subscribe_errors
        .insert(first_id.clone(), RpcError::not_found("thread was deleted"));
    let refreshed_second = sample_thread(second_id.clone(), "Second refreshed");
    updated.thread_mut(&second_id).detail = sample_detail(refreshed_second);
    updated.set_page(
        &second_id,
        vec![sample_entry(
            1,
            EntryId::new(),
            second_id.clone(),
            None,
            EntryData::Text {
                text: "kept".into(),
            },
        )],
        Vec::new(),
    );
    server.update(updated);
    control.disconnect();
    let new_control = server.next_connection().await;

    let state = wait_fleet(&fleet, |state| {
        state.env(&local_env).is_some_and(EnvState::is_connected)
            && state.thread(&first_key).is_none()
            && state
                .thread(&second_key)
                .is_some_and(|view| view.detail().summary.title == "Second refreshed")
    })
    .await;
    assert!(state.thread(&first_key).is_none());
    assert!(state.thread(&second_key).is_some());

    let live = sample_entry(
        2,
        EntryId::new(),
        second_id.clone(),
        None,
        EntryData::Text {
            text: "live".into(),
        },
    );
    new_control
        .push_thread(
            &second_id,
            ThreadEvent::EntryUpserted {
                entry: live.clone(),
            },
        )
        .await;
    let state = wait_fleet(&fleet, |state| {
        state
            .thread(&second_key)
            .is_some_and(|view| view.entries().iter().any(|entry| entry.id == live.id))
    })
    .await;
    assert!(state.thread(&first_key).is_none());
    assert!(state.env(&local_env).is_some_and(EnvState::is_connected));
}

#[tokio::test]
async fn thread_notice_preserves_thread_id_and_env() {
    let thread_id = ThreadId::new();
    let mut data = ServerData::new(sample_thread(thread_id.clone(), "Noticed"));
    data.environment = "peer".into();
    let mut server = TestServer::start(data);
    let peer_env = EnvId::parse("peer").expect("peer env");
    let fleet = FleetClient::connect(
        vec![ConfiguredEndpoint {
            id: peer_env.clone(),
            endpoint: server.endpoint(),
            local: false,
        }],
        peer_env.clone(),
        fast_options(),
    );
    let control = server.next_connection().await;
    let key = env_key(&peer_env, &thread_id);
    wait_fleet(&fleet, |state| {
        state.env(&peer_env).is_some_and(EnvState::is_connected)
    })
    .await;
    fleet.open_thread(&key).await.expect("open thread");
    wait_fleet(&fleet, |state| state.thread(&key).is_some()).await;
    let mut notices = fleet.subscribe_notices();
    control
        .push_thread(
            &thread_id,
            ThreadEvent::Notice {
                level: NoticeLevel::Warning,
                message: "heads up".into(),
            },
        )
        .await;
    let received_notice = tokio::time::timeout(Duration::from_secs(2), notices.recv())
        .await
        .expect("fleet notice before timeout")
        .expect("fleet notices open");
    assert_eq!(received_notice.env, peer_env);
    assert_eq!(received_notice.notice.thread_id, Some(thread_id));
    assert_eq!(received_notice.notice.level, NoticeLevel::Warning);
    assert_eq!(received_notice.notice.message, "heads up");
}

#[tokio::test]
async fn connect_config_resolves_environments_and_default() {
    let thread_id = ThreadId::new();
    let data = ServerData::new(sample_thread(thread_id, "Configured"));
    let server = TestServer::start(data);
    let directory = tempfile::tempdir().expect("temporary directory");
    let config = directory.path().join("config.toml");
    let socket = directory.path().join("local.sock");
    let text = format!(
        r#"
[server]
socket = {:?}

[client]
environment = "peer"

[environments.peer]
endpoint = {:?}
"#,
        socket.to_string_lossy(),
        server.endpoint().to_string(),
    );
    fs::write(&config, text).expect("write config");
    let fleet = FleetClient::connect_config(Some(&config), fast_options()).expect("connect config");
    assert_eq!(
        fleet.default_env(),
        &EnvId::parse("peer").expect("peer env")
    );
    let state = wait_fleet(&fleet, |state| {
        state
            .env(&EnvId::parse("peer").expect("peer env"))
            .is_some_and(EnvState::is_connected)
    })
    .await;
    let envs: Vec<&str> = state.envs().iter().map(|env| env.id.as_str()).collect();
    assert_eq!(envs, vec!["local", "peer"]);
    assert!(
        !state
            .env(&EnvId::parse("peer").expect("peer env"))
            .expect("peer")
            .local
    );
}

#[tokio::test]
async fn connect_config_deduplicates_explicit_local_environment() {
    let thread_id = ThreadId::new();
    let data = ServerData::new(sample_thread(thread_id.clone(), "Configured"));
    let mut server = TestServer::start(data);
    let Endpoint::Unix(socket) = server.endpoint() else {
        panic!("test server must listen on a Unix socket");
    };
    let directory = tempfile::tempdir().expect("temporary directory");
    let config = directory.path().join("config.toml");
    let text = format!(
        r#"
[server]
socket = {:?}

[environments.workstation]
endpoint = "local"
"#,
        socket.as_str(),
    );
    fs::write(&config, text).expect("write config");
    let fleet = FleetClient::connect_config(Some(&config), fast_options()).expect("connect config");
    let workstation = EnvId::parse("workstation").expect("workstation env");
    assert_eq!(fleet.default_env(), &workstation);
    let control = server.next_connection().await;
    let state = wait_fleet(&fleet, |state| {
        state.env(&workstation).is_some_and(EnvState::is_connected)
            && state.summary(&env_key(&workstation, &thread_id)).is_some()
    })
    .await;
    assert_eq!(
        state
            .envs()
            .iter()
            .map(|env| env.id.as_str())
            .collect::<Vec<_>>(),
        vec!["workstation"]
    );
    assert!(state.env(&workstation).expect("workstation").local);
    assert_eq!(state.envs()[0].workspace.threads().len(), 1);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(server.active_connection_count(), 1);
    drop(control);
}

#[tokio::test]
async fn fleet_state_snapshot_and_event_shapes_are_consistent() {
    let thread_id = ThreadId::new();
    let data = ServerData::new(sample_thread(thread_id.clone(), "Shape"));
    let mut server = TestServer::start(data);
    let local_env = EnvId::local();
    let fleet = FleetClient::connect(
        vec![ConfiguredEndpoint {
            id: local_env.clone(),
            endpoint: server.endpoint(),
            local: true,
        }],
        local_env.clone(),
        fast_options(),
    );
    let control = server.next_connection().await;
    let key = env_key(&local_env, &thread_id);
    wait_fleet(&fleet, |state| {
        state.env(&local_env).is_some_and(EnvState::is_connected)
    })
    .await;
    fleet.open_thread(&key).await.expect("open");
    let opened = wait_fleet(&fleet, |state| state.thread(&key).is_some()).await;
    let thread_rev = opened.thread(&key).expect("view").thread_rev();
    let workspace_rev = opened.env(&local_env).expect("env").workspace_rev;
    let fleet_rev = opened.fleet_rev();
    let renamed = sample_thread(thread_id.clone(), "Renamed");
    control
        .push(Event::ThreadSummaryUpserted(renamed.clone()))
        .await;
    let updated = wait_fleet(&fleet, |state| {
        state
            .summary(&key)
            .is_some_and(|summary| summary.title == "Renamed")
    })
    .await;
    assert!(updated.fleet_rev() > fleet_rev);
    assert!(updated.env(&local_env).expect("env").workspace_rev > workspace_rev);
    assert!(updated.thread(&key).expect("view").thread_rev() > thread_rev);
    assert_eq!(updated.summary(&key), Some(&renamed));
    assert_eq!(
        updated
            .env(&local_env)
            .expect("env")
            .workspace
            .threads()
            .len(),
        1
    );
    assert!(matches!(
        updated.env(&local_env).expect("env").status,
        ConnectionStatus::Connected { .. }
    ));
}

#[tokio::test]
async fn shutdown_resolves_outstanding_calls() {
    let thread_id = ThreadId::new();
    let mut data = ServerData::new(sample_thread(thread_id.clone(), "Shutdown"));
    let (wait_gate_tx, wait_gate_rx) = tokio::sync::watch::channel(false);
    data.wait_gate = Some(wait_gate_rx);
    let (log_tx, mut log_rx) = mpsc::unbounded_channel();
    data.log = Some(log_tx);
    let server = TestServer::start(data);
    let local_env = EnvId::local();
    let fleet = FleetClient::connect(
        vec![ConfiguredEndpoint {
            id: local_env.clone(),
            endpoint: server.endpoint(),
            local: true,
        }],
        local_env.clone(),
        fast_options(),
    );
    wait_fleet(&fleet, |state| {
        state.env(&local_env).is_some_and(EnvState::is_connected)
    })
    .await;
    let call_fleet = fleet.clone();
    let call_env = local_env.clone();
    let call_thread = thread_id;
    let call_task = tokio::spawn(async move {
        call_fleet
            .call(
                &call_env,
                methods::ThreadWait {
                    id: call_thread,
                    timeout_ms: None,
                },
            )
            .await
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let found = drain_requests(&mut log_rx)
            .iter()
            .any(|request| matches!(request, Request::ThreadWait(methods::ThreadWait { .. })));
        if found {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "wait request logged"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    fleet.shutdown();
    let result = tokio::time::timeout(Duration::from_secs(2), call_task)
        .await
        .expect("outstanding call returns")
        .expect("call join");
    let _error = result.expect_err("outstanding call must fail after shutdown");
    let _sent = wait_gate_tx.send(true);
}

#[tokio::test]
async fn dropping_last_fleet_handle_closes_connections() {
    let thread_id = ThreadId::new();
    let data = ServerData::new(sample_thread(thread_id, "Drop"));
    let server = TestServer::start(data);
    let local_env = EnvId::local();
    let fleet = FleetClient::connect(
        vec![ConfiguredEndpoint {
            id: local_env.clone(),
            endpoint: server.endpoint(),
            local: true,
        }],
        local_env.clone(),
        fast_options(),
    );
    wait_fleet(&fleet, |state| {
        state.env(&local_env).is_some_and(EnvState::is_connected)
    })
    .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while server.active_connection_count() == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "connection was not accepted"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    drop(fleet);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while server.active_connection_count() > 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "dropping the last fleet handle did not close its connections"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        server.active_connection_count(),
        0,
        "dropped fleet handle must not reconnect"
    );
}
