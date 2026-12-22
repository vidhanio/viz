#![expect(
    clippy::too_many_lines,
    reason = "black-box catalog probe tests read as ordered scenarios"
)]

//! Black-box coverage for startup probing, lazy thinking discovery, live
//! observations racing refresh, late settle windows, and loud reconcile
//! failures.

mod catalog_support;
mod common;

use std::{collections::BTreeMap, fs, path::PathBuf, time::Duration};

use catalog_support::{
    FAST, Fixture, Timing, assert_no_prompt_logged, assert_reaped, find_harness, launch_ok,
    launch_request, model_log_lines, next_harnesses_changed, wait_for_harness, wait_for_log_line,
    workspace_snapshot,
};
use common::{rpc_err, rpc_ok, wait_for_file, wait_turn};
use viz_protocol::{
    ErrorCode, HarnessCapabilities, HarnessProbeState, Knowledge, OptionKind, OptionValue, Patch,
    Request, Response, SendOutcome, ThreadSettings, TurnOutcome, WaitOutcome, methods,
};
use viz_testkit::{HarnessConfig, NamedHarness, mock_acp_harness};

#[tokio::test]
async fn startup_probe_populates_catalog_and_reaps_cleanly() {
    let fixture = Fixture::new();
    let delete_log = fixture.root.join("delete.log");
    let delete_log_path = fixture.secret("delete-log-path", &delete_log.to_string_lossy());
    let delete_flag = fixture.secret("delete-flag", "1");
    // A late update 200ms into a 600ms window must be captured: the settle
    // window is honored instead of exiting after a short fixed quiet period.
    let late_ms = fixture.secret("late-ms", "200");
    let pid_file = fixture.root.join("probe.pid");
    let pid_path = fixture.secret("pid-path", &pid_file.to_string_lossy());
    let echo = mock_acp_harness("echo", "Echo fixture", &[]);
    let env = Fixture::env_block(
        "echo",
        &[
            ("VIZ_MOCK_ACP_DELETE_SESSION", &delete_flag),
            ("VIZ_MOCK_ACP_DELETE_LOG", &delete_log_path),
            ("VIZ_MOCK_ACP_LATE_OPTIONS_MS", &late_ms),
            ("VIZ_MOCK_ACP_PID_FILE", &pid_path),
        ],
    );
    fixture.configure(
        &[echo],
        &env,
        Timing {
            harness_wait_ms: 2_000,
            probe_settle_ms: 600,
        },
    );
    let (server, client) = fixture.start().await;

    let echo = wait_for_harness(&client, "echo", |echo| {
        echo.probe_state == HarnessProbeState::Ready
    })
    .await;
    assert_eq!(
        echo.capabilities,
        HarnessCapabilities {
            load_session: true,
            delete_session: true,
            images: true,
            active_steer: false,
        }
    );
    assert_eq!(
        echo.model_thinking.get("echo"),
        Some(&Knowledge::Unsupported),
        "echo has no thought-level option"
    );

    let model = echo
        .options
        .iter()
        .find(|option| option.category == Some(viz_protocol::OptionCategory::Model))
        .expect("model option");
    let OptionKind::Select { value, choices } = &model.kind else {
        panic!("model must be a select option");
    };
    assert_eq!(value, "echo");
    let model_choices: Vec<&str> = choices.iter().map(|choice| choice.value.as_str()).collect();
    assert_eq!(model_choices, ["echo", "deep"]);

    let speed = echo
        .options
        .iter()
        .find(|option| option.id == "speed")
        .expect("speed option");
    assert!(
        matches!(&speed.kind, OptionKind::Select { value, .. } if value == "fast"),
        "late config_option_update replaces the initial options: {:?}",
        speed.kind
    );
    let verbose = echo
        .options
        .iter()
        .find(|option| option.id == "verbose")
        .expect("boolean option");
    assert!(
        matches!(&verbose.kind, OptionKind::Boolean { value: false }),
        "boolean option is advertised: {:?}",
        verbose.kind
    );
    let commands: Vec<&str> = echo
        .commands
        .iter()
        .map(|command| command.name.as_str())
        .collect();
    assert!(
        commands.contains(&"compact") && commands.contains(&"late-command"),
        "late available_commands_update is captured: {commands:?}"
    );

    let deleted = fs::read_to_string(&delete_log).expect("delete log written");
    let deleted: Vec<&str> = deleted.lines().filter(|line| !line.is_empty()).collect();
    assert_eq!(
        deleted.len(),
        1,
        "one probe session was deleted: {deleted:?}"
    );
    assert!(deleted[0].starts_with("echo-"), "{deleted:?}");

    let pid: u32 = fs::read_to_string(&pid_file)
        .expect("probe pid file")
        .trim()
        .parse()
        .expect("probe pid");
    assert_reaped(pid);
    assert!(fixture.state.join("probe").join("echo").is_dir());
    server.shutdown().await;
}

#[tokio::test]
async fn startup_probe_classifies_missing_auth_and_healthy_harnesses() {
    let fixture = Fixture::new();
    let auth_flag = fixture.secret("auth-flag", "1");
    let missing = NamedHarness::new(
        "missing",
        HarnessConfig::new("/nonexistent/viz-missing-harness").with_name("Missing fixture"),
    );
    let auth = mock_acp_harness("auth", "Auth fixture", &[]);
    let echo = mock_acp_harness("echo", "Echo fixture", &[]);
    let env = Fixture::env_block("auth", &[("VIZ_MOCK_ACP_NEEDS_AUTH", &auth_flag)]);
    fixture.configure(&[missing, auth, echo], &env, FAST);
    let (server, client) = fixture.start().await;

    let settled = |harness: &viz_protocol::HarnessInfo| {
        !matches!(
            harness.probe_state,
            HarnessProbeState::Probing | HarnessProbeState::Unprobed
        )
    };
    let missing = wait_for_harness(&client, "missing", settled).await;
    assert!(
        matches!(
            &missing.probe_state,
            HarnessProbeState::Unavailable { message }
                if message.contains("could not start harness")
        ),
        "{:?}",
        missing.probe_state
    );
    let auth = wait_for_harness(&client, "auth", settled).await;
    assert!(
        matches!(
            &auth.probe_state,
            HarnessProbeState::NeedsAuth { message }
                if message.to_ascii_lowercase().contains("auth")
        ),
        "{:?}",
        auth.probe_state
    );
    let echo = wait_for_harness(&client, "echo", settled).await;
    assert_eq!(echo.probe_state, HarnessProbeState::Ready);
    assert_ne!(echo.options.len(), 0);
    server.shutdown().await;
}

#[tokio::test]
async fn lazy_targeted_thinking_discovery_is_single_flight_and_restores_model() {
    let fixture = Fixture::new();
    let model_log = fixture.root.join("models.log");
    let model_log_path = fixture.secret("model-log-path", &model_log.to_string_lossy());
    let open_gate = fixture.root.join("open-gate");
    let open_gate_value = fixture.secret("open-gate-path", &open_gate.to_string_lossy());
    // Let the startup probe pass immediately, then remove the gate so the
    // targeted thinking probe blocks deterministically.
    fs::write(&open_gate, "").expect("open startup gate");
    let echo = mock_acp_harness("echo", "Echo fixture", &[]);
    let env = Fixture::env_block(
        "echo",
        &[
            ("VIZ_MOCK_ACP_MODEL_LOG", &model_log_path),
            ("VIZ_MOCK_ACP_NEW_SESSION_GATE", &open_gate_value),
        ],
    );
    fixture.configure(
        &[echo],
        &env,
        Timing {
            harness_wait_ms: 2_000,
            probe_settle_ms: 20,
        },
    );
    let (server, client) = fixture.start().await;
    assert!(
        model_log_lines(&model_log).is_empty(),
        "startup sets no model"
    );
    let started_gate = format!("{}.started", open_gate.display());
    fs::remove_file(&open_gate).expect("close targeted probe gate");
    let _removed = fs::remove_file(&started_gate);

    let high = launch_request(
        &fixture.root,
        Some("echo"),
        ThreadSettings {
            model: Some("deep".to_owned()),
            thinking: Some("high".to_owned()),
            ..ThreadSettings::default()
        },
        None,
        None,
    );
    let low = launch_request(
        &fixture.root,
        Some("echo"),
        ThreadSettings {
            model: Some("deep".to_owned()),
            thinking: Some("low".to_owned()),
            ..ThreadSettings::default()
        },
        None,
        None,
    );
    let first_client = client.clone();
    let first = tokio::spawn(async move { first_client.call(high).await });
    wait_for_file(&PathBuf::from(&started_gate), Duration::from_secs(5)).await;
    let second_client = client.clone();
    let second = tokio::spawn(async move { second_client.call(low).await });
    fs::write(&open_gate, "").expect("release targeted probe gate");
    let first = first.await.expect("join first").expect("first launch");
    let second = second.await.expect("join second").expect("second launch");
    assert_ne!(first.summary.id, second.summary.id);
    assert_eq!(
        model_log_lines(&model_log),
        ["deep", "echo"],
        "one single-flight probe switches to deep and restores echo"
    );
    let snapshot = workspace_snapshot(&client).await;
    let echo = find_harness(&snapshot.harnesses, "echo");
    let deep = echo.model_thinking.get("deep").expect("deep knowledge");
    let Knowledge::Known(choices) = deep else {
        panic!("expected known deep thinking choices, got {deep:?}");
    };
    let values: Vec<&str> = choices.iter().map(|choice| choice.value.as_str()).collect();
    assert_eq!(values, ["low", "high"]);
    assert_eq!(
        echo.model_thinking.get("echo"),
        Some(&Knowledge::Unsupported)
    );
    assert_eq!(snapshot.threads.len(), 2);

    let third = launch_ok(
        &client,
        launch_request(
            &fixture.root,
            Some("echo"),
            ThreadSettings {
                model: Some("deep".to_owned()),
                thinking: Some("high".to_owned()),
                ..ThreadSettings::default()
            },
            None,
            None,
        ),
    )
    .await;
    assert_eq!(third.summary.settings.model.as_deref(), Some("deep"));
    assert_eq!(
        model_log_lines(&model_log),
        ["deep", "echo"],
        "cached knowledge avoids another probe"
    );
    assert_eq!(workspace_snapshot(&client).await.threads.len(), 3);
    server.shutdown().await;
}

#[tokio::test]
async fn harnesses_thinking_learns_a_non_default_model_once() {
    let fixture = Fixture::new();
    let model_log = fixture.root.join("models.log");
    let model_log_path = fixture.secret("model-log-path", &model_log.to_string_lossy());
    let echo = mock_acp_harness("echo", "Echo fixture", &[]);
    let env = Fixture::env_block("echo", &[("VIZ_MOCK_ACP_MODEL_LOG", &model_log_path)]);
    fixture.configure(
        &[echo],
        &env,
        Timing {
            harness_wait_ms: 2_000,
            probe_settle_ms: 20,
        },
    );
    let (server, client) = fixture.start().await;
    let request = |model: &str| methods::HarnessesThinking {
        harness: "echo".to_owned(),
        model: model.to_owned(),
    };
    for _ in 0..2 {
        let harnesses = client.call(request("deep")).await.expect("learn thinking");
        let known = find_harness(&harnesses, "echo").model_thinking.get("deep");
        assert!(
            matches!(known, Some(Knowledge::Known(choices)) if choices.len() == 2),
            "{known:?}"
        );
    }
    assert_eq!(
        model_log_lines(&model_log),
        ["deep", "echo"],
        "known levels are not probed again"
    );
    client
        .call(request("missing"))
        .await
        .expect_err("a model the harness does not offer is rejected");
    server.shutdown().await;
}

#[tokio::test]
async fn slow_startup_probe_admits_after_discovery_and_bounds_waits() {
    let fixture = Fixture::new();
    let open_gate = fixture.root.join("open-gate");
    let open_gate_value = fixture.secret("open-gate-path", &open_gate.to_string_lossy());
    let echo = mock_acp_harness("echo", "Slow fixture", &[]);
    let env = Fixture::env_block(
        "echo",
        &[("VIZ_MOCK_ACP_NEW_SESSION_GATE", &open_gate_value)],
    );
    fixture.configure(
        &[echo],
        &env,
        Timing {
            harness_wait_ms: 2_000,
            probe_settle_ms: 20,
        },
    );
    let server = fixture.start_server().await;
    let client = fixture.connect().await;
    let started_gate = PathBuf::from(format!("{}.started", open_gate.display()));
    wait_for_file(&started_gate, Duration::from_secs(5)).await;
    let initial = workspace_snapshot(&client).await;
    assert!(
        matches!(
            find_harness(&initial.harnesses, "echo").probe_state,
            HarnessProbeState::Probing
        ),
        "startup returned while the probe is gated: {:?}",
        find_harness(&initial.harnesses, "echo").probe_state
    );

    let launch_client = client.clone();
    let launch_fixture_root = fixture.root.clone();
    let mut launch = tokio::spawn(async move {
        launch_client
            .call(launch_request(
                &launch_fixture_root,
                Some("echo"),
                ThreadSettings::default(),
                None,
                None,
            ))
            .await
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut launch)
            .await
            .is_err(),
        "launch cannot finish while the probe gate is closed"
    );
    fs::write(&open_gate, "").expect("release startup probe");
    let launched = launch.await.expect("join launch").expect("launch");
    assert_eq!(launched.summary.harness.as_deref(), Some("echo"));
    let ready = workspace_snapshot(&client).await;
    assert_eq!(
        find_harness(&ready.harnesses, "echo").probe_state,
        HarnessProbeState::Ready
    );
    server.shutdown().await;

    // A bounded admission wait times out with a retryable unavailable error.
    let timeout_fixture = Fixture::new();
    let open_gate = timeout_fixture.root.join("open-gate");
    let open_gate_value = timeout_fixture.secret("open-gate-path", &open_gate.to_string_lossy());
    let pid_file = timeout_fixture.root.join("probe.pid");
    let pid_path = timeout_fixture.secret("pid-path", &pid_file.to_string_lossy());
    let echo = mock_acp_harness("echo", "Slow fixture", &[]);
    let env = Fixture::env_block(
        "echo",
        &[
            ("VIZ_MOCK_ACP_NEW_SESSION_GATE", &open_gate_value),
            ("VIZ_MOCK_ACP_PID_FILE", &pid_path),
        ],
    );
    timeout_fixture.configure(
        &[echo],
        &env,
        Timing {
            harness_wait_ms: 100,
            probe_settle_ms: 20,
        },
    );
    let server = timeout_fixture.start_server().await;
    let client = timeout_fixture.connect().await;
    let error = rpc_err(
        &client,
        Request::ThreadLaunch(launch_request(
            &timeout_fixture.root,
            Some("echo"),
            ThreadSettings::default(),
            None,
            None,
        )),
    )
    .await;
    assert_eq!(error.code, ErrorCode::Unavailable, "{error}");
    assert!(
        error
            .message
            .contains("still discovering capabilities; retry shortly"),
        "{}",
        error.message
    );
    assert_eq!(workspace_snapshot(&client).await.threads.len(), 0);
    wait_for_file(&pid_file, Duration::from_secs(2)).await;
    let pid: u32 = fs::read_to_string(&pid_file)
        .expect("probe pid")
        .trim()
        .parse()
        .expect("parse pid");
    fs::write(&open_gate, "").expect("release startup probe");
    server.shutdown().await;
    assert_reaped(pid);
}

#[tokio::test]
async fn refresh_is_single_flight_and_keeps_stale_catalog_facts() {
    let fixture = Fixture::new();
    let spawn_log = fixture.root.join("spawn.log");
    let gate = fixture.root.join("gate");
    let release = fixture.root.join("release");
    let down = fixture.root.join("down");
    let harness =
        fixture.gated_script_harness("echo", "Script fixture", &spawn_log, &gate, &release, &down);
    fixture.configure(&[harness], "", FAST);
    let (server, client) = fixture.start().await;
    let ready = wait_for_harness(&client, "echo", |harness| {
        harness.probe_state == HarnessProbeState::Ready
    })
    .await;
    let initial_options = ready.options;
    assert_ne!(initial_options.len(), 0);
    let initial_spawns = model_log_lines(&spawn_log).len();
    assert_eq!(initial_spawns, 1, "startup probed once");

    let mut events = client.subscribe_events().expect("events");
    fs::write(&down, "down").expect("fail re-probe");
    fs::write(&gate, "hold").expect("hold re-probe");
    let left = client.clone();
    let first = tokio::spawn(async move { left.call(methods::HarnessesRefresh).await });
    wait_for_log_line(&spawn_log, initial_spawns + 1).await;
    let right = client.clone();
    let mut second_task = Box::pin(tokio::spawn(async move {
        right.call(methods::HarnessesRefresh).await
    }));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut second_task)
            .await
            .is_err(),
        "the second refresh remains pending while the first probe is gated"
    );
    fs::write(&release, "go").expect("release re-probe");
    let first = first.await.expect("join first").expect("first refresh");
    let second = second_task
        .await
        .expect("join second")
        .expect("second refresh");
    assert_eq!(first, second, "concurrent refreshes share one result");
    assert_eq!(
        model_log_lines(&spawn_log).len(),
        initial_spawns + 1,
        "concurrent refreshes share one re-probe"
    );
    let stale = find_harness(&first, "echo");
    assert!(
        matches!(&stale.probe_state, HarnessProbeState::Stale { message } if !message.is_empty()),
        "{:?}",
        stale.probe_state
    );
    assert_eq!(stale.options, initial_options, "stale retains options");
    assert_eq!(
        stale.model_thinking.get("echo"),
        Some(&Knowledge::Unsupported)
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "no stale harness catalog event");
        let changed = next_harnesses_changed(&mut events, remaining).await;
        if matches!(
            find_harness(&changed, "echo").probe_state,
            HarnessProbeState::Stale { .. }
        ) {
            break;
        }
    }

    fs::remove_file(&down).expect("allow re-probe");
    fs::remove_file(&gate).expect("no gate on recovery");
    let recovered = rpc_ok(
        &client,
        Request::HarnessesRefresh(methods::HarnessesRefresh),
    )
    .await;
    let Response::Harnesses { harnesses } = recovered else {
        panic!("expected harnesses response, got {recovered:?}");
    };
    assert_eq!(
        find_harness(&harnesses, "echo").probe_state,
        HarnessProbeState::Ready
    );
    assert_ne!(find_harness(&harnesses, "echo").options.len(), 0);
    assert_eq!(model_log_lines(&spawn_log).len(), initial_spawns + 2);
    let _recovered_event = next_harnesses_changed(&mut events, Duration::from_secs(5)).await;
    server.shutdown().await;
}

#[tokio::test]
async fn live_observation_merges_without_replacing_options_and_races_refresh() {
    let fixture = Fixture::new();
    let spawn_log = fixture.root.join("spawn.log");
    let gate = fixture.root.join("gate");
    let release = fixture.root.join("release");
    let down = fixture.root.join("down");
    let config_gate = fixture.root.join("config-gate");
    let config_gate_value = fixture.secret("config-gate-path", &config_gate.to_string_lossy());
    // The first live turn passes the config gate immediately; it is removed
    // afterward so the next config option mutation blocks until we release it.
    fs::write(&config_gate, "").expect("open config gate");
    let harness =
        fixture.gated_script_harness("echo", "Script fixture", &spawn_log, &gate, &release, &down);
    let env = Fixture::env_block("echo", &[("VIZ_MOCK_ACP_CONFIG_GATE", &config_gate_value)]);
    fixture.configure(&[harness], &env, FAST);
    let (server, client) = fixture.start().await;

    let warm = launch_ok(
        &client,
        launch_request(
            &fixture.root,
            Some("echo"),
            ThreadSettings {
                model: Some("deep".to_owned()),
                ..ThreadSettings::default()
            },
            Some("settings"),
            None,
        ),
    )
    .await;
    let warm_id = warm.summary.id.clone();
    let first = warm.running_turn.expect("running turn");
    assert_eq!(
        common::completed_answer_from(wait_turn(&client, &warm_id, &first.id, 20_000).await),
        "echo: mode=full-access model=deep thinking=high"
    );
    let observed = workspace_snapshot(&client).await;
    let echo = find_harness(&observed.harnesses, "echo");
    let model_option = echo
        .options
        .iter()
        .find(|option| option.id == "model")
        .expect("model option");
    assert!(
        matches!(&model_option.kind, OptionKind::Select { value, .. } if value == "echo"),
        "live deep options must not replace global catalog options: {:?}",
        model_option.kind
    );
    assert!(
        matches!(echo.model_thinking.get("deep"), Some(Knowledge::Known(_))),
        "live observation merged deep thinking knowledge: {:?}",
        echo.model_thinking
    );

    let config_started = PathBuf::from(format!("{}.started", config_gate.display()));
    let _removed = fs::remove_file(&config_gate);
    let _removed = fs::remove_file(&config_started);
    rpc_ok(
        &client,
        Request::ThreadUpdate(methods::ThreadUpdate {
            id: warm_id.clone(),
            title: None,
            archived: None,
            unread: None,
            harness: Patch::Unchanged,
            settings: Some(ThreadSettings {
                model: Some("deep".to_owned()),
                thinking: Some("low".to_owned()),
                ..ThreadSettings::default()
            }),
        }),
    )
    .await;
    let second = common::send_turn(&client, &warm_id, "settings", Vec::new()).await;
    wait_for_file(&config_started, Duration::from_secs(5)).await;

    // Start a refresh while the live session is blocked on a config mutation,
    // then hold the refresh probe on its gate so the live options update
    // lands while the probe is in flight.
    let spawns_before_refresh = model_log_lines(&spawn_log).len();
    fs::write(&gate, "hold").expect("hold refresh probe");
    let refresh_client = client.clone();
    let refresh = tokio::spawn(async move { refresh_client.call(methods::HarnessesRefresh).await });
    wait_for_log_line(&spawn_log, spawns_before_refresh + 1).await;
    fs::write(&config_gate, "").expect("release live config mutation");
    assert_eq!(
        common::completed_answer_from(wait_turn(&client, &warm_id, &second.id, 20_000).await),
        "echo: mode=full-access model=deep thinking=low"
    );
    fs::write(&release, "go").expect("release refresh probe");
    let refreshed = refresh.await.expect("join refresh").expect("refresh");
    let echo = find_harness(&refreshed, "echo");
    assert_eq!(echo.probe_state, HarnessProbeState::Ready);
    assert!(
        !echo.model_thinking.contains_key("deep"),
        "refresh purges stale non-default model_thinking: {:?}",
        echo.model_thinking
    );
    assert_eq!(
        echo.model_thinking.get("echo"),
        Some(&Knowledge::Unsupported)
    );
    let model_option = echo
        .options
        .iter()
        .find(|option| option.id == "model")
        .expect("model option");
    assert!(
        matches!(&model_option.kind, OptionKind::Select { value, .. } if value == "echo"),
        "refresh restored the harness default options: {:?}",
        model_option.kind
    );
    server.shutdown().await;
}

#[tokio::test]
async fn failed_targeted_discovery_is_retried_without_caching_wrong_choices() {
    let fixture = Fixture::new();
    let model_log = fixture.root.join("models.log");
    let model_log_path = fixture.secret("model-log-path", &model_log.to_string_lossy());
    let marker = fixture.root.join("ignore-model-switch-once");
    let marker_path = fixture.secret("ignore-marker-path", &marker.to_string_lossy());
    fs::write(&marker, "").expect("arm ignored switch marker");
    let echo = mock_acp_harness("echo", "Echo fixture", &[]);
    let env = Fixture::env_block(
        "echo",
        &[
            ("VIZ_MOCK_ACP_MODEL_LOG", &model_log_path),
            ("VIZ_MOCK_ACP_IGNORE_MODEL_SWITCH_ONCE", &marker_path),
        ],
    );
    fixture.configure(&[echo], &env, FAST);
    let (server, client) = fixture.start().await;

    let request = |settings: ThreadSettings| {
        launch_request(&fixture.root, Some("echo"), settings, None, None)
    };
    let target = ThreadSettings {
        model: Some("deep".to_owned()),
        thinking: Some("low".to_owned()),
        ..ThreadSettings::default()
    };
    let error = rpc_err(&client, Request::ThreadLaunch(request(target.clone()))).await;
    assert_eq!(error.code, ErrorCode::Unavailable, "{error}");
    assert!(
        error.message.contains("did not activate model") && error.message.contains("retry"),
        "{}",
        error.message
    );
    let after_failure = workspace_snapshot(&client).await;
    assert_eq!(after_failure.threads.len(), 0);
    let echo = find_harness(&after_failure.harnesses, "echo");
    assert!(
        !echo.model_thinking.contains_key("deep"),
        "a failed probe must not cache the wrong model's thinking choices: {:?}",
        echo.model_thinking
    );

    let launched = launch_ok(&client, request(target)).await;
    assert_eq!(launched.summary.settings.model.as_deref(), Some("deep"));
    let after_retry = workspace_snapshot(&client).await;
    assert_eq!(after_retry.threads.len(), 1);
    let echo = find_harness(&after_retry.harnesses, "echo");
    let deep = echo.model_thinking.get("deep").expect("deep knowledge");
    let Knowledge::Known(choices) = deep else {
        panic!("expected known deep choices, got {deep:?}");
    };
    let values: Vec<&str> = choices.iter().map(|choice| choice.value.as_str()).collect();
    assert_eq!(values, ["low", "high"]);
    assert_eq!(
        model_log_lines(&model_log),
        ["deep", "echo", "deep", "echo"]
    );
    server.shutdown().await;
}

#[tokio::test]
async fn loud_live_reconcile_failure_fails_turn_and_marks_catalog_stale() {
    let fixture = Fixture::new();
    let prompt_log = fixture.root.join("prompts.jsonl");
    let prompt_log_path = fixture.secret("prompt-log-path", &prompt_log.to_string_lossy());
    let model_log = fixture.root.join("models.log");
    let model_log_path = fixture.secret("model-log-path", &model_log.to_string_lossy());
    let reject = fixture.secret("reject-model", "deep");
    let echo = mock_acp_harness("echo", "Echo fixture", &[]);
    let env = Fixture::env_block(
        "echo",
        &[
            ("VIZ_MOCK_ACP_PROMPT_LOG", &prompt_log_path),
            ("VIZ_MOCK_ACP_MODEL_LOG", &model_log_path),
            ("VIZ_MOCK_ACP_REJECT_LIVE_MODEL", &reject),
        ],
    );
    fixture.configure(&[echo], &env, FAST);
    let (server, client) = fixture.start().await;
    let mut events = client.subscribe_events().expect("events");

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
            Some("must not run"),
            None,
        ),
    )
    .await;
    let thread_id = detail.summary.id.clone();
    let running = detail.running_turn.expect("running turn");
    let outcome = wait_turn(&client, &thread_id, &running.id, 20_000).await;
    assert!(
        matches!(
            &outcome,
            WaitOutcome::Completed {
                status: TurnOutcome::Failed,
                error: Some(message),
                ..
            } if message.contains("rejected") && message.contains("deep")
        ),
        "turn must fail loudly: {outcome:?}"
    );
    assert_no_prompt_logged(&prompt_log);
    assert_eq!(
        model_log_lines(&model_log),
        ["deep", "echo", "deep"],
        "catalog discovery restores echo; the live session tries deep and is rejected"
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let stale = loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "no stale harness catalog event");
        let changed = next_harnesses_changed(&mut events, remaining).await;
        let echo = find_harness(&changed, "echo").clone();
        if matches!(&echo.probe_state, HarnessProbeState::Stale { message }
            if message.contains("rejected") && message.contains("deep"))
        {
            break echo;
        }
    };
    assert!(!stale.options.is_empty(), "stale retains observed options");
    assert!(
        !stale.model_thinking.contains_key("deep"),
        "invalidation purges stale non-default model_thinking: {:?}",
        stale.model_thinking
    );
    server.shutdown().await;
}

#[tokio::test]
async fn loud_live_reconcile_failure_on_rejected_option_fails_turn() {
    let fixture = Fixture::new();
    let prompt_log = fixture.root.join("prompts.jsonl");
    let prompt_log_path = fixture.secret("prompt-log-path", &prompt_log.to_string_lossy());
    let reject = fixture.secret("reject-option", "speed");
    let echo = mock_acp_harness("echo", "Echo fixture", &[]);
    let env = Fixture::env_block(
        "echo",
        &[
            ("VIZ_MOCK_ACP_PROMPT_LOG", &prompt_log_path),
            ("VIZ_MOCK_ACP_REJECT_LIVE_OPTION", &reject),
        ],
    );
    fixture.configure(&[echo], &env, FAST);
    let (server, client) = fixture.start().await;

    let detail = launch_ok(
        &client,
        launch_request(
            &fixture.root,
            Some("echo"),
            ThreadSettings {
                options: BTreeMap::from([(
                    "speed".to_owned(),
                    OptionValue::Select("fast".to_owned()),
                )]),
                ..ThreadSettings::default()
            },
            Some("must not run"),
            None,
        ),
    )
    .await;
    let running = detail.running_turn.expect("running turn");
    let outcome = wait_turn(&client, &detail.summary.id, &running.id, 20_000).await;
    assert!(
        matches!(
            &outcome,
            WaitOutcome::Completed {
                status: TurnOutcome::Failed,
                error: Some(message),
                ..
            } if message.contains("rejected") && message.contains("speed")
        ),
        "turn must fail loudly on a rejected option: {outcome:?}"
    );
    assert_no_prompt_logged(&prompt_log);
    let snapshot = workspace_snapshot(&client).await;
    assert!(matches!(
        find_harness(&snapshot.harnesses, "echo").probe_state,
        HarnessProbeState::Stale { .. }
    ));
    server.shutdown().await;
}

#[tokio::test]
async fn slow_probing_bot_home_is_created_without_waiting_for_probe() {
    let fixture = Fixture::new();
    let open_gate = fixture.root.join("open-gate");
    let open_gate_value = fixture.secret("open-gate-path", &open_gate.to_string_lossy());
    let echo = mock_acp_harness("echo", "Slow fixture", &[]);
    let env = Fixture::env_block(
        "echo",
        &[("VIZ_MOCK_ACP_NEW_SESSION_GATE", &open_gate_value)],
    );
    fixture.configure(
        &[echo],
        &env,
        Timing {
            harness_wait_ms: 5_000,
            probe_settle_ms: 20,
        },
    );
    let mut config = fs::read_to_string(&fixture.config).expect("read config");
    config.push_str("[bots.ghost]\nharness = \"echo\"\n");
    fs::write(&fixture.config, config).expect("write bot config");

    let server = tokio::time::timeout(Duration::from_secs(1), fixture.start_server())
        .await
        .expect("bot startup does not wait for probes");
    let client = fixture.connect().await;
    let snapshot = workspace_snapshot(&client).await;
    assert_eq!(
        snapshot
            .threads
            .iter()
            .filter(|thread| thread.bot.as_deref() == Some("ghost"))
            .count(),
        1,
        "bot home row is created without waiting for the probe"
    );
    let bot = snapshot
        .bots
        .iter()
        .find(|bot| bot.handle == "ghost")
        .expect("bot is admitted while its harness is still probing");
    assert!(
        snapshot
            .threads
            .iter()
            .any(|thread| thread.id == bot.home_thread)
    );
    assert!(
        fixture.state.join("bots/ghost").is_dir(),
        "bot home directory is created without waiting for the probe"
    );
    fs::write(&open_gate, "").expect("release startup probe");
    server.shutdown().await;
}

#[tokio::test]
async fn bot_home_is_created_synchronously_and_first_turn_validates_settings() {
    let fixture = Fixture::new();
    let config_gate = fixture.root.join("config-gate");
    let config_gate_value = fixture.secret("config-gate-path", &config_gate.to_string_lossy());
    let echo = mock_acp_harness("echo", "Echo fixture", &[]);
    let env = Fixture::env_block("echo", &[("VIZ_MOCK_ACP_CONFIG_GATE", &config_gate_value)]);
    fixture.configure(
        &[echo],
        &env,
        Timing {
            harness_wait_ms: 2_000,
            probe_settle_ms: 200,
        },
    );
    let mut config = fs::read_to_string(&fixture.config).expect("read config");
    config.push_str(
        "[bots.ghost]\nharness = \"echo\"\n\
         [bots.ghost.settings]\nmodel = \"deep\"\nthinking = \"low\"\n",
    );
    fs::write(&fixture.config, config).expect("write bot config");

    let started = tokio::time::Instant::now();
    let server = fixture.start_server().await;
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(600),
        "startup must return without awaiting discovery: {elapsed:?}"
    );
    let client = fixture.connect().await;
    let snapshot = workspace_snapshot(&client).await;
    let bot = snapshot
        .bots
        .iter()
        .find(|bot| bot.handle == "ghost")
        .expect("bot in connected client's catalog");
    let thread = snapshot
        .threads
        .iter()
        .find(|thread| thread.id == bot.home_thread)
        .expect("bot home thread");
    assert_eq!(thread.bot.as_deref(), Some("ghost"));
    assert_eq!(thread.settings.model.as_deref(), Some("deep"));
    assert_eq!(thread.settings.thinking.as_deref(), Some("low"));
    assert!(
        fixture.state.join("bots/ghost").is_dir(),
        "bot home directory was created"
    );
    let config_started = PathBuf::from(format!("{}.started", config_gate.display()));
    assert!(
        !config_started.exists(),
        "startup does not run targeted discovery for bot declaration defaults"
    );

    let home = bot.home_thread.clone();
    let send_client = client.clone();
    let send_home = home.clone();
    let send = tokio::spawn(async move {
        send_client
            .call(methods::ThreadSend {
                id: send_home,
                text: "hello".to_owned(),
                attachments: Vec::new(),
                turn_id: None,
            })
            .await
    });
    wait_for_file(&config_started, Duration::from_secs(5)).await;
    fs::write(&config_gate, "").expect("release targeted probe");
    let SendOutcome::Started(turn) = send
        .await
        .expect("join send")
        .expect("first bot home turn resolves settings")
    else {
        panic!("expected a started turn");
    };
    let outcome = wait_turn(&client, &home, &turn.id, 20_000).await;
    assert!(
        matches!(
            outcome,
            WaitOutcome::Completed {
                status: TurnOutcome::Completed,
                ..
            }
        ),
        "bot home first turn validates settings and runs: {outcome:?}"
    );
    let snapshot = workspace_snapshot(&client).await;
    assert!(
        matches!(
            find_harness(&snapshot.harnesses, "echo")
                .model_thinking
                .get("deep"),
            Some(Knowledge::Known(_))
        ),
        "first turn triggered targeted discovery"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn malformed_bot_schedules_fail_startup_without_creating_homes() {
    let malformed = [
        "[[bots.ghost.schedule]]\nname = \"bad\"\ncron = \"not cron\"\nprompt = \"x\"\n",
        "[[bots.ghost.schedule]]\nname = \"dup\"\ncron = \"* * * * *\"\nprompt = \"x\"\n\
         [[bots.ghost.schedule]]\nname = \"dup\"\ncron = \"* * * * *\"\nprompt = \"y\"\n",
    ];
    for extra in malformed {
        let fixture = Fixture::new();
        let open_gate = fixture.root.join("open-gate");
        let open_gate_value = fixture.secret("open-gate-path", &open_gate.to_string_lossy());
        let echo = mock_acp_harness("echo", "Slow fixture", &[]);
        let env = Fixture::env_block(
            "echo",
            &[("VIZ_MOCK_ACP_NEW_SESSION_GATE", &open_gate_value)],
        );
        fixture.configure(
            &[echo],
            &env,
            Timing {
                harness_wait_ms: 5_000,
                probe_settle_ms: 20,
            },
        );
        let mut config = fs::read_to_string(&fixture.config).expect("read config");
        config.push_str("[bots.ghost]\nharness = \"echo\"\n");
        config.push_str(extra);
        fs::write(&fixture.config, config).expect("write config");

        let error = tokio::time::timeout(
            Duration::from_secs(3),
            viz_server::Server::start(Some(&fixture.config)),
        )
        .await
        .expect("startup rejects malformed schedules before timeout")
        .expect_err("malformed schedule must fail startup");
        assert!(
            error.to_string().contains("schedule"),
            "unexpected startup error: {error}"
        );
        assert!(
            !fixture.state.join("bots/ghost").exists(),
            "no bot home is created when declared schedules are invalid"
        );
        fs::write(&open_gate, "").expect("release startup probe");
    }
}

#[tokio::test]
async fn epoch_discarded_thinking_discovery_is_not_minted_as_resolved_settings() {
    let fixture = Fixture::new();
    let config_gate = fixture.root.join("config-gate");
    let config_gate_value = fixture.secret("config-gate-path", &config_gate.to_string_lossy());
    let echo = mock_acp_harness("echo", "Echo fixture", &[]);
    let env = Fixture::env_block("echo", &[("VIZ_MOCK_ACP_CONFIG_GATE", &config_gate_value)]);
    fixture.configure(&[echo], &env, FAST);
    let (server, client) = fixture.start().await;
    let settings = ThreadSettings {
        model: Some("deep".to_owned()),
        thinking: Some("high".to_owned()),
        ..ThreadSettings::default()
    };
    let launch_client = client.clone();
    let launch_settings = settings.clone();
    let launch_root = fixture.root.clone();
    let launch = tokio::spawn(async move {
        launch_client
            .call(launch_request(
                &launch_root,
                Some("echo"),
                launch_settings,
                None,
                None,
            ))
            .await
    });
    wait_for_file(
        &PathBuf::from(format!("{}.started", config_gate.display())),
        Duration::from_secs(5),
    )
    .await;
    rpc_ok(
        &client,
        Request::HarnessesRefresh(methods::HarnessesRefresh),
    )
    .await;
    fs::write(&config_gate, "").expect("release targeted probe switch");
    let error = launch
        .await
        .expect("join launch")
        .expect_err("stale discovery must not mint settings");
    let viz_rpc::Error::Rpc(error) = error else {
        panic!("expected RPC error, got {error:?}");
    };
    assert_eq!(error.code, ErrorCode::Unavailable, "{error}");
    assert!(
        error.message.contains("catalog changed") && error.message.contains("retry"),
        "{}",
        error.message
    );
    let after_failure = workspace_snapshot(&client).await;
    assert_eq!(after_failure.threads.len(), 0);
    assert!(
        !find_harness(&after_failure.harnesses, "echo")
            .model_thinking
            .contains_key("deep")
    );

    let retried = launch_ok(
        &client,
        launch_request(&fixture.root, Some("echo"), settings, None, None),
    )
    .await;
    assert_eq!(retried.summary.settings.model.as_deref(), Some("deep"));
    let after_retry = workspace_snapshot(&client).await;
    assert_eq!(after_retry.threads.len(), 1);
    assert!(matches!(
        find_harness(&after_retry.harnesses, "echo")
            .model_thinking
            .get("deep"),
        Some(Knowledge::Known(_))
    ));
    server.shutdown().await;
}

#[tokio::test]
async fn targeted_thinking_probe_restores_the_model_after_a_switch_error() {
    let cwd = tempfile::tempdir().expect("temp dir");
    let log = cwd.path().join("models.log");
    let log_arg = format!("VIZ_MOCK_ACP_MODEL_LOG={}", log.to_string_lossy());
    let config = viz_acp::HarnessConfig {
        name: None,
        command: "env".to_owned(),
        args: vec![
            log_arg,
            viz_testkit::mock_acp_binary()
                .to_string_lossy()
                .into_owned(),
        ],
        env: BTreeMap::new(),
        idle_timeout_secs: None,
        settings: ThreadSettings::default(),
    };
    let tracker = viz_acp::ProcessTracker::new();
    let cancel = tokio_util::sync::CancellationToken::new();
    let error = tokio::time::timeout(
        Duration::from_secs(20),
        viz_acp::probe_model_thinking(
            &config,
            cwd.path(),
            &tracker,
            "nope",
            Duration::from_millis(20),
            &cancel,
        ),
    )
    .await
    .expect("probe before timeout")
    .expect_err("unknown model switch fails");
    assert!(
        matches!(error, viz_acp::ProbeError::Unavailable(_)),
        "{error:?}"
    );
    assert_eq!(
        model_log_lines(&log),
        ["nope", "echo"],
        "the probe restores the original model even after a switch error"
    );
    tracker.shutdown(Duration::from_secs(3)).await;
}
