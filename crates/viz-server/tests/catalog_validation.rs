#![expect(
    clippy::wildcard_enum_match_arm,
    clippy::too_many_lines,
    reason = "black-box catalog validation tests read as ordered scenarios"
)]

//! Black-box coverage for catalog admission validation, clearing settings,
//! metadata-only updates, idempotent retries, boolean options, and harness ID
//! validation.

mod catalog_support;
mod common;

use std::{collections::BTreeMap, fs, time::Duration};

use catalog_support::{
    FAST, Fixture, assert_no_prompt_logged, assert_worktrees_empty, find_harness, launch_ok,
    launch_request, model_log_lines, workspace_snapshot,
};
use common::{
    completed_answer_from, init_home_repo, rpc_err, rpc_ok, send_turn, thread_detail, wait_turn,
};
use viz_protocol::{
    ErrorCode, Event, HarnessProbeState, OptionKind, OptionValue, Patch, Request, Response,
    SendOutcome, ThreadEvent, ThreadSettings, TurnStatus, WorktreeMode, methods,
};
use viz_server::Server;
use viz_testkit::mock_acp_harness;

type InvalidCase<'a> = (&'a str, Option<&'a str>, ThreadSettings, Option<&'a str>);

#[tokio::test]
async fn invalid_admissions_create_no_rows_worktrees_or_sessions() {
    let fixture = Fixture::new();
    let prompt_log = fixture.root.join("prompts.jsonl");
    let prompt_log_path = fixture.secret("prompt-log-path", &prompt_log.to_string_lossy());
    let model_log = fixture.root.join("models.log");
    let model_log_path = fixture.secret("model-log-path", &model_log.to_string_lossy());
    let pid_file = fixture.root.join("probe.pid");
    let pid_path = fixture.secret("pid-path", &pid_file.to_string_lossy());
    let needs_auth = fixture.secret("needs-auth", "0");
    let echo = mock_acp_harness("echo", "Echo fixture", &[]);
    let env = Fixture::env_block(
        "echo",
        &[
            ("VIZ_MOCK_ACP_PROMPT_LOG", &prompt_log_path),
            ("VIZ_MOCK_ACP_MODEL_LOG", &model_log_path),
            ("VIZ_MOCK_ACP_PID_FILE", &pid_path),
            ("VIZ_MOCK_ACP_NEEDS_AUTH", &needs_auth),
        ],
    );
    fixture.configure(&[echo], &env, FAST);
    let repo = fixture.root.join("repo");
    fs::create_dir_all(&repo).expect("create repo directory");
    init_home_repo(&repo);
    fs::write(repo.join("README.md"), "hello\n").expect("write readme");
    common::git(&repo, &["add", "README.md"]);
    common::git(&repo, &["commit", "--quiet", "-m", "initial"]);
    let (server, client) = fixture.start().await;

    // Warm deep's thinking knowledge with one valid catalog probe, then
    // remove that thread and clear observation logs so the rejected requests
    // below must not create rows, worktrees, or harness processes.
    let warm = launch_ok(
        &client,
        launch_request(
            &repo,
            Some("echo"),
            ThreadSettings {
                model: Some("deep".to_owned()),
                thinking: Some("low".to_owned()),
                ..ThreadSettings::default()
            },
            None,
            None,
        ),
    )
    .await;
    assert_eq!(model_log_lines(&model_log), ["deep", "echo"]);
    let warmed = workspace_snapshot(&client).await;
    assert!(matches!(
        find_harness(&warmed.harnesses, "echo")
            .model_thinking
            .get("deep"),
        Some(viz_protocol::Knowledge::Known(_))
    ));
    rpc_ok(
        &client,
        Request::ThreadDelete(methods::ThreadDelete {
            id: warm.summary.id,
        }),
    )
    .await;
    drop(fs::remove_file(&prompt_log));
    drop(fs::remove_file(&model_log));
    drop(fs::remove_file(&pid_file));

    let cases: Vec<InvalidCase<'_>> = vec![
        (
            "invalid harness",
            Some("nope"),
            ThreadSettings::default(),
            Some("unknown harness"),
        ),
        (
            "invalid model",
            Some("echo"),
            ThreadSettings {
                model: Some("nope".to_owned()),
                ..ThreadSettings::default()
            },
            Some("unknown model"),
        ),
        (
            "unsupported thinking",
            Some("echo"),
            ThreadSettings {
                model: Some("echo".to_owned()),
                thinking: Some("high".to_owned()),
                ..ThreadSettings::default()
            },
            Some("does not offer thinking"),
        ),
        (
            "invalid thinking level",
            Some("echo"),
            ThreadSettings {
                model: Some("deep".to_owned()),
                thinking: Some("bogus".to_owned()),
                ..ThreadSettings::default()
            },
            Some("unknown thinking level"),
        ),
        (
            "invalid option name",
            Some("echo"),
            ThreadSettings {
                options: BTreeMap::from([("nope".to_owned(), OptionValue::Boolean(true))]),
                ..ThreadSettings::default()
            },
            Some("does not offer option"),
        ),
        (
            "invalid option value",
            Some("echo"),
            ThreadSettings {
                options: BTreeMap::from([(
                    "speed".to_owned(),
                    OptionValue::Select("warp".to_owned()),
                )]),
                ..ThreadSettings::default()
            },
            Some("unknown value"),
        ),
    ];

    for (label, harness_id, settings, message) in &cases {
        let error = rpc_err(
            &client,
            Request::ThreadLaunch(launch_request(
                &repo,
                *harness_id,
                settings.clone(),
                None,
                Some("must-not-create"),
            )),
        )
        .await;
        assert_eq!(error.code, ErrorCode::InvalidInput, "{label}: {error}");
        if let Some(message) = message {
            assert!(
                error.message.contains(*message),
                "{label}: {}",
                error.message
            );
        }
        let snapshot = workspace_snapshot(&client).await;
        assert!(snapshot.threads.is_empty(), "{label} created a thread");
        assert_worktrees_empty(&fixture);
        assert_no_prompt_logged(&prompt_log);
        assert!(!model_log.exists(), "{label} spawned a probe");
        assert!(!pid_file.exists(), "{label} spawned a harness");
    }

    // thread.update validates the target harness/settings before SQLite.
    let parent = launch_ok(
        &client,
        launch_request(&repo, Some("echo"), ThreadSettings::default(), None, None),
    )
    .await;
    let parent_id = parent.summary.id.clone();
    for (label, harness_id, settings, _) in &cases {
        let harness_id = *harness_id;
        let patch = if harness_id == Some("nope") {
            Patch::Set("nope".to_owned())
        } else {
            Patch::Unchanged
        };
        let settings = if patch == Patch::Unchanged {
            Some(settings.clone())
        } else {
            Some(ThreadSettings::default())
        };
        let error = rpc_err(
            &client,
            Request::ThreadUpdate(methods::ThreadUpdate {
                id: parent_id.clone(),
                title: Some("Should not rename".to_owned()),
                archived: None,
                unread: None,
                harness: patch,
                settings,
            }),
        )
        .await;
        assert_eq!(error.code, ErrorCode::InvalidInput, "{label}: {error}");
        let detail = thread_detail(&client, &parent_id).await;
        assert_eq!(detail.summary.title, "Catalog test", "{label}");
        assert_eq!(detail.summary.harness.as_deref(), Some("echo"), "{label}");
        assert_eq!(
            detail.summary.settings,
            ThreadSettings::default(),
            "{label}"
        );
        assert_eq!(
            workspace_snapshot(&client).await.threads.len(),
            1,
            "{label}"
        );
        assert_worktrees_empty(&fixture);
        assert_no_prompt_logged(&prompt_log);
        assert!(!model_log.exists(), "{label} spawned a probe");
        assert!(!pid_file.exists(), "{label} spawned a harness");
    }

    // agent.spawn validates the local child before rows/worktrees exist.
    for (label, harness_id, settings, _) in &cases {
        let error = rpc_err(
            &client,
            Request::AgentSpawn(methods::AgentSpawn {
                parent_id: parent_id.clone(),
                prompt: "task".to_owned(),
                title: Some("Should not spawn".to_owned()),
                env: None,
                worktree: WorktreeMode::Isolated,
                harness: (*harness_id).map(str::to_owned),
                settings: settings.clone(),
                dedup_key: None,
            }),
        )
        .await;
        assert_eq!(error.code, ErrorCode::InvalidInput, "{label}: {error}");
        let children = match rpc_ok(
            &client,
            Request::AgentList(methods::AgentList {
                parent_id: parent_id.clone(),
            }),
        )
        .await
        {
            Response::Children { children } => children,
            other => panic!("expected children, got {other:?}"),
        };
        assert!(children.is_empty(), "{label} created a child");
        assert_eq!(
            workspace_snapshot(&client).await.threads.len(),
            1,
            "{label}"
        );
        assert_worktrees_empty(&fixture);
        assert_no_prompt_logged(&prompt_log);
        assert!(!model_log.exists(), "{label} spawned a probe");
        assert!(!pid_file.exists(), "{label} spawned a harness");
    }

    // thread.fork resolves the inherited harness/settings before rows or
    // worktrees; once the harness requires auth, the fork is rejected.
    let source = launch_ok(
        &client,
        launch_request(&repo, Some("echo"), ThreadSettings::default(), None, None),
    )
    .await;
    let before = workspace_snapshot(&client).await.threads.len();
    fs::write(&needs_auth, "1").expect("require auth on re-probe");
    rpc_ok(
        &client,
        Request::HarnessesRefresh(methods::HarnessesRefresh),
    )
    .await;
    let refreshed = workspace_snapshot(&client).await;
    assert!(matches!(
        find_harness(&refreshed.harnesses, "echo").probe_state,
        HarnessProbeState::NeedsAuth { .. }
    ));
    drop(fs::remove_file(&pid_file));
    drop(fs::remove_file(&model_log));
    let error = rpc_err(
        &client,
        Request::ThreadFork(methods::ThreadFork {
            id: source.summary.id.clone(),
            up_to_seq: None,
            title: Some("Should not fork".to_owned()),
            worktree_branch: Some("must-not-create".to_owned()),
        }),
    )
    .await;
    assert_eq!(error.code, ErrorCode::Unavailable, "{error}");
    assert!(error.message.contains("authentication"), "{error}");
    assert_eq!(workspace_snapshot(&client).await.threads.len(), before);
    assert_worktrees_empty(&fixture);
    assert_no_prompt_logged(&prompt_log);
    assert!(!model_log.exists());
    assert!(!pid_file.exists());
    server.shutdown().await;
}

#[tokio::test]
async fn conflicting_generic_model_option_is_rejected_without_probing_or_prompting() {
    let fixture = Fixture::new();
    let prompt_log = fixture.root.join("prompts.jsonl");
    let prompt_log_path = fixture.secret("prompt-log-path", &prompt_log.to_string_lossy());
    let model_log = fixture.root.join("models.log");
    let model_log_path = fixture.secret("model-log-path", &model_log.to_string_lossy());
    let echo = mock_acp_harness("echo", "Echo fixture", &[]);
    let env = Fixture::env_block(
        "echo",
        &[
            ("VIZ_MOCK_ACP_PROMPT_LOG", &prompt_log_path),
            ("VIZ_MOCK_ACP_MODEL_LOG", &model_log_path),
        ],
    );
    fixture.configure(&[echo], &env, FAST);
    let (server, client) = fixture.start().await;
    let error = rpc_err(
        &client,
        Request::ThreadLaunch(launch_request(
            &fixture.root,
            Some("echo"),
            ThreadSettings {
                model: Some("deep".to_owned()),
                options: BTreeMap::from([(
                    "model".to_owned(),
                    OptionValue::Select("echo".to_owned()),
                )]),
                ..ThreadSettings::default()
            },
            Some("must not run"),
            Some("must-not-create"),
        )),
    )
    .await;
    assert_eq!(error.code, ErrorCode::InvalidInput, "{error}");
    assert!(
        error.message.contains("options.model") && error.message.contains("generic options"),
        "{}",
        error.message
    );
    assert_eq!(workspace_snapshot(&client).await.threads.len(), 0);
    assert_worktrees_empty(&fixture);
    assert_no_prompt_logged(&prompt_log);
    assert!(!model_log.exists(), "rejection happened before probing");
    server.shutdown().await;
}

#[tokio::test]
async fn seeded_snapshot_launch_uses_selected_harness_and_runs_a_valid_turn() {
    let fixture = Fixture::new();
    let echo = mock_acp_harness("echo", "Echo fixture", &[]);
    fixture.configure(&[echo], "", FAST);
    let (server, client) = fixture.start().await;
    let detail = launch_ok(
        &client,
        launch_request(
            &fixture.root,
            Some("echo"),
            ThreadSettings::default(),
            Some("hello"),
            None,
        ),
    )
    .await;
    let turn = detail.running_turn.expect("running turn");
    let outcome = wait_turn(&client, &detail.summary.id, &turn.id, 20_000).await;
    assert_eq!(
        completed_answer_from(outcome),
        "echo: hello",
        "a healthy probed harness still runs turns"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn clearing_settings_restores_the_harness_default_on_a_warm_session() {
    let fixture = Fixture::new();
    let echo = mock_acp_harness("echo", "Echo fixture", &[]);
    fixture.configure(&[echo], "", FAST);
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
            Some("settings"),
            None,
        ),
    )
    .await;
    let thread_id = detail.summary.id.clone();
    let first = detail.running_turn.expect("running turn");
    assert_eq!(
        completed_answer_from(wait_turn(&client, &thread_id, &first.id, 20_000).await),
        "echo: mode=full-access model=deep thinking=low"
    );
    assert_eq!(
        thread_detail(&client, &thread_id).await.presence,
        viz_protocol::HarnessPresence::Ready,
        "the harness session stayed warm"
    );
    let cleared = rpc_ok(
        &client,
        Request::ThreadUpdate(methods::ThreadUpdate {
            id: thread_id.clone(),
            title: None,
            archived: None,
            unread: None,
            harness: Patch::Unchanged,
            settings: Some(ThreadSettings::default()),
        }),
    )
    .await;
    let Response::Thread(cleared) = cleared else {
        panic!("expected thread, got {cleared:?}");
    };
    assert_eq!(cleared.summary.settings, ThreadSettings::default());
    assert_eq!(
        thread_detail(&client, &thread_id).await.presence,
        viz_protocol::HarnessPresence::Ready,
        "clearing settings keeps the warm session"
    );
    let second = send_turn(&client, &thread_id, "settings", Vec::new()).await;
    let answer = completed_answer_from(wait_turn(&client, &thread_id, &second.id, 20_000).await);
    assert!(
        answer.ends_with("mode=full-access model=echo thinking=-"),
        "clearing model rotates the warm session and restores the advertised harness default: {answer}"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn clearing_thinking_restores_the_models_advertised_default_on_a_warm_session() {
    let fixture = Fixture::new();
    let echo = mock_acp_harness("echo", "Echo fixture", &[]);
    fixture.configure(&[echo], "", FAST);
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
            Some("settings"),
            None,
        ),
    )
    .await;
    let thread_id = detail.summary.id.clone();
    let first = detail.running_turn.expect("running turn");
    assert_eq!(
        completed_answer_from(wait_turn(&client, &thread_id, &first.id, 20_000).await),
        "echo: mode=full-access model=deep thinking=low"
    );
    assert_eq!(
        thread_detail(&client, &thread_id).await.presence,
        viz_protocol::HarnessPresence::Ready
    );
    let cleared = rpc_ok(
        &client,
        Request::ThreadUpdate(methods::ThreadUpdate {
            id: thread_id.clone(),
            title: None,
            archived: None,
            unread: None,
            harness: Patch::Unchanged,
            settings: Some(ThreadSettings {
                model: Some("deep".to_owned()),
                thinking: None,
                options: BTreeMap::new(),
            }),
        }),
    )
    .await;
    let Response::Thread(cleared) = cleared else {
        panic!("expected thread, got {cleared:?}");
    };
    assert_eq!(cleared.summary.settings.thinking, None);
    let second = send_turn(&client, &thread_id, "settings", Vec::new()).await;
    assert_eq!(
        completed_answer_from(wait_turn(&client, &thread_id, &second.id, 20_000).await),
        "echo: mode=full-access model=deep thinking=high",
        "clearing thinking restores the model's advertised default on the warm session"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn clearing_thinking_triggers_clean_discovery_after_live_observation() {
    let fixture = Fixture::new();
    let model_log = fixture.root.join("models.log");
    let model_log_path = fixture.secret("model-log-path", &model_log.to_string_lossy());
    let echo = mock_acp_harness("echo", "Echo fixture", &[]);
    let env = Fixture::env_block("echo", &[("VIZ_MOCK_ACP_MODEL_LOG", &model_log_path)]);
    fixture.configure(&[echo], &env, FAST);
    let (server, client) = fixture.start().await;

    let detail = launch_ok(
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
    let thread_id = detail.summary.id.clone();
    let first = detail.running_turn.expect("running turn");
    assert_eq!(
        completed_answer_from(wait_turn(&client, &thread_id, &first.id, 20_000).await),
        "echo: mode=full-access model=deep thinking=high"
    );
    assert_eq!(
        model_log_lines(&model_log),
        ["deep"],
        "launch admitted deep without thinking discovery"
    );

    rpc_ok(
        &client,
        Request::ThreadUpdate(methods::ThreadUpdate {
            id: thread_id.clone(),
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
    let second = send_turn(&client, &thread_id, "settings", Vec::new()).await;
    assert_eq!(
        completed_answer_from(wait_turn(&client, &thread_id, &second.id, 20_000).await),
        "echo: mode=full-access model=deep thinking=low",
        "live session reports deep with thinking low"
    );
    assert_eq!(model_log_lines(&model_log), ["deep"]);

    rpc_ok(
        &client,
        Request::ThreadUpdate(methods::ThreadUpdate {
            id: thread_id.clone(),
            title: None,
            archived: None,
            unread: None,
            harness: Patch::Unchanged,
            settings: Some(ThreadSettings {
                model: Some("deep".to_owned()),
                thinking: None,
                options: BTreeMap::new(),
            }),
        }),
    )
    .await;
    let third = send_turn(&client, &thread_id, "settings", Vec::new()).await;
    assert_eq!(
        completed_answer_from(wait_turn(&client, &thread_id, &third.id, 20_000).await),
        "echo: mode=full-access model=deep thinking=high",
        "clearing thinking learns the clean model default and restores high"
    );
    assert_eq!(
        model_log_lines(&model_log),
        ["deep", "deep", "echo"],
        "clearing thinking ran targeted discovery and restored the original model"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn metadata_only_update_skips_catalog_resolution() {
    let fixture = Fixture::new();
    let needs_auth = fixture.secret("needs-auth", "0");
    let echo = mock_acp_harness("echo", "Echo fixture", &[]);
    let env = Fixture::env_block("echo", &[("VIZ_MOCK_ACP_NEEDS_AUTH", &needs_auth)]);
    fixture.configure(&[echo], &env, FAST);
    let (server, client) = fixture.start().await;
    let thread = launch_ok(
        &client,
        launch_request(
            &fixture.root,
            Some("echo"),
            ThreadSettings::default(),
            None,
            None,
        ),
    )
    .await;
    let id = thread.summary.id.clone();
    fs::write(&needs_auth, "1").expect("require auth");
    rpc_ok(
        &client,
        Request::HarnessesRefresh(methods::HarnessesRefresh),
    )
    .await;
    let snapshot = workspace_snapshot(&client).await;
    assert!(matches!(
        find_harness(&snapshot.harnesses, "echo").probe_state,
        HarnessProbeState::NeedsAuth { .. }
    ));

    let updated = rpc_ok(
        &client,
        Request::ThreadUpdate(methods::ThreadUpdate {
            id: id.clone(),
            title: Some("Renamed while unavailable".to_owned()),
            archived: Some(true),
            unread: Some(true),
            harness: Patch::Unchanged,
            settings: None,
        }),
    )
    .await;
    let Response::Thread(updated) = updated else {
        panic!("expected thread, got {updated:?}");
    };
    assert_eq!(updated.summary.title, "Renamed while unavailable");
    assert!(updated.summary.archived);
    assert!(updated.summary.unread);

    let error = rpc_err(
        &client,
        Request::ThreadUpdate(methods::ThreadUpdate {
            id,
            title: None,
            archived: None,
            unread: None,
            harness: Patch::Unchanged,
            settings: Some(ThreadSettings {
                model: Some("deep".to_owned()),
                ..ThreadSettings::default()
            }),
        }),
    )
    .await;
    assert_eq!(error.code, ErrorCode::Unavailable, "{error}");
    assert!(error.message.contains("authentication"), "{error}");
    server.shutdown().await;
}

#[tokio::test]
async fn retrying_a_completed_turn_is_idempotent_before_catalog_resolution() {
    let fixture = Fixture::new();
    let needs_auth = fixture.secret("needs-auth", "0");
    let echo = mock_acp_harness("echo", "Echo fixture", &[]);
    let env = Fixture::env_block("echo", &[("VIZ_MOCK_ACP_NEEDS_AUTH", &needs_auth)]);
    fixture.configure(&[echo], &env, FAST);
    let (server, client) = fixture.start().await;
    let thread = launch_ok(
        &client,
        launch_request(
            &fixture.root,
            Some("echo"),
            ThreadSettings::default(),
            None,
            None,
        ),
    )
    .await;
    let id = thread.summary.id.clone();
    let turn_id = viz_protocol::TurnId::new();
    let response = rpc_ok(
        &client,
        Request::ThreadSend(methods::ThreadSend {
            id: id.clone(),
            text: "first".to_owned(),
            attachments: Vec::new(),
            turn_id: Some(turn_id.clone()),
        }),
    )
    .await;
    let Response::Send(SendOutcome::Started(turn)) = response else {
        panic!("expected started turn, got {response:?}");
    };
    assert_eq!(turn.id, turn_id);
    assert_eq!(
        completed_answer_from(wait_turn(&client, &id, &turn_id, 20_000).await),
        "echo: first"
    );

    fs::write(&needs_auth, "1").expect("require auth");
    rpc_ok(
        &client,
        Request::HarnessesRefresh(methods::HarnessesRefresh),
    )
    .await;
    let snapshot = workspace_snapshot(&client).await;
    assert!(matches!(
        find_harness(&snapshot.harnesses, "echo").probe_state,
        HarnessProbeState::NeedsAuth { .. }
    ));
    let retried = rpc_ok(
        &client,
        Request::ThreadSend(methods::ThreadSend {
            id: id.clone(),
            text: "retry".to_owned(),
            attachments: Vec::new(),
            turn_id: Some(turn_id.clone()),
        }),
    )
    .await;
    let Response::Send(SendOutcome::Started(retried)) = retried else {
        panic!("expected existing turn, got {retried:?}");
    };
    assert_eq!(retried.id, turn_id);
    assert_eq!(retried.status, TurnStatus::Completed);
    assert!(common::prompt_present(&client, &id, "first").await);
    assert!(
        !common::prompt_present(&client, &id, "retry").await,
        "the retried request did not create a new turn"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn boolean_option_round_trips_through_launch_and_live_reconcile() {
    let fixture = Fixture::new();
    let echo = mock_acp_harness("echo", "Echo fixture", &[]);
    fixture.configure(&[echo], "", FAST);
    let (server, client) = fixture.start().await;
    let detail = launch_ok(
        &client,
        launch_request(
            &fixture.root,
            Some("echo"),
            ThreadSettings {
                options: BTreeMap::from([("verbose".to_owned(), OptionValue::Boolean(true))]),
                ..ThreadSettings::default()
            },
            None,
            None,
        ),
    )
    .await;
    let id = detail.summary.id.clone();
    let mut events = client.subscribe_events().expect("events");
    rpc_ok(
        &client,
        Request::ThreadSubscribe(methods::ThreadSubscribe { id: id.clone() }),
    )
    .await;
    let turn = send_turn(&client, &id, "settings", Vec::new()).await;
    assert_eq!(
        completed_answer_from(wait_turn(&client, &id, &turn.id, 20_000).await),
        "echo: mode=full-access model=echo thinking=-"
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut observed = false;
    while !observed {
        let event = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("live option event before timeout")
            .expect("event stream open");
        if let Event::Thread {
            thread_id,
            change:
                ThreadEvent::Live {
                    available_options: Some(options),
                    ..
                },
            ..
        } = event
            && thread_id == id
        {
            observed = options.iter().any(|option| {
                option.id == "verbose" && matches!(option.kind, OptionKind::Boolean { value: true })
            });
        }
    }
    server.shutdown().await;
}

#[tokio::test]
async fn invalid_harness_ids_are_refused_before_any_probe_directory() {
    let fixture = Fixture::new();
    let config = format!(
        "[server]\nenvironment = \"test\"\nsocket = {:?}\nstate_dir = {:?}\n\
         [server.harnesses.\"../escape\"]\ncommand = \"true\"\n",
        fixture.socket.to_string_lossy(),
        fixture.state.to_string_lossy(),
    );
    fs::write(&fixture.config, config).expect("write config");
    let error = Server::start(Some(&fixture.config))
        .await
        .expect_err("unsafe harness id must refuse startup");
    assert!(
        matches!(&error, viz_server::ServeError::Refused(message) if message.contains("invalid harness ID")),
        "{error}"
    );
    assert!(!fixture.state.exists(), "no state directory was created");
}
