#![expect(
    clippy::panic,
    clippy::wildcard_enum_match_arm,
    clippy::too_many_lines,
    reason = "black-box catalog tests read as ordered scenarios and extract expected wire variants"
)]

//! Black-box coverage for startup probing, lazy thinking discovery, refresh,
//! admission validation, and loud live reconciliation.

mod common;

use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use common::{completed_answer_from, harness_env, init_home_repo, rpc_err, rpc_ok, wait_turn};
use viz_protocol::{
    ErrorCode, Event, HarnessCapabilities, HarnessInfo, HarnessProbeState, Knowledge, OptionKind,
    OptionValue, Patch, Request, Response, ThreadDetail, ThreadSettings, TurnOutcome, WaitOutcome,
    WorktreeMode, methods,
};
use viz_rpc::Client;
use viz_server::Server;
use viz_testkit::{HarnessConfig, NamedHarness, SandboxDir, mock_acp_binary, mock_acp_harness};

#[derive(Debug, Clone, Copy)]
#[expect(
    clippy::struct_field_names,
    reason = "all three timing knobs are expressed in milliseconds"
)]
struct Timing {
    boot_grace_ms: u64,
    harness_wait_ms: u64,
    probe_settle_ms: u64,
}

const FAST: Timing = Timing {
    boot_grace_ms: 1_000,
    harness_wait_ms: 1_000,
    probe_settle_ms: 20,
};

type InvalidCase<'a> = (&'a str, Option<&'a str>, ThreadSettings, Option<&'a str>);

struct Fixture {
    _dir: SandboxDir,
    root: PathBuf,
    config: PathBuf,
    socket: PathBuf,
    state: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = SandboxDir::ephemeral().expect("create sandbox");
        let root = dir.path().to_path_buf();
        let config = root.join("config.toml");
        let socket = root.join("run/rpc.sock");
        let state = root.join("state");
        Self {
            _dir: dir,
            root,
            config,
            socket,
            state,
        }
    }

    fn secret(&self, name: &str, value: &str) -> PathBuf {
        let path = self.root.join(name);
        fs::write(&path, value).expect("write secret fixture");
        path
    }

    fn env_block(harness: &str, vars: &[(&str, &Path)]) -> String {
        format!("[server.harnesses.{harness}.env]\n{}", harness_env(vars))
    }

    fn configure(&self, harnesses: &[NamedHarness], env_blocks: &str, timing: Timing) {
        let mut text = format!(
            "[server]\nenvironment = \"test\"\nsocket = {:?}\nstate_dir = {:?}\n\
             boot_grace_ms = {}\nharness_wait_ms = {}\nprobe_settle_ms = {}\n",
            self.socket.to_string_lossy(),
            self.state.to_string_lossy(),
            timing.boot_grace_ms,
            timing.harness_wait_ms,
            timing.probe_settle_ms,
        );
        for harness in harnesses {
            text.push_str(&harness.to_toml().expect("serialize harness"));
        }
        text.push_str(env_blocks);
        fs::write(&self.config, text).expect("write config");
    }

    async fn start_server(&self) -> Server {
        Server::start(Some(&self.config))
            .await
            .expect("start server")
    }

    async fn connect(&self) -> Client {
        let socket = viz_rpc::SocketPath::new(self.socket.clone()).expect("socket path");
        Client::connect(&viz_rpc::Endpoint::Unix(socket))
            .await
            .expect("connect client")
    }

    async fn start(&self) -> (Server, Client) {
        let server = self.start_server().await;
        let client = self.connect().await;
        (server, client)
    }
}

async fn workspace_snapshot(client: &Client) -> viz_protocol::WorkspaceSnapshot {
    match rpc_ok(
        client,
        Request::WorkspaceSnapshot(methods::WorkspaceSnapshot),
    )
    .await
    {
        Response::WorkspaceSnapshot(snapshot) => snapshot,
        other => panic!("expected snapshot, got {other:?}"),
    }
}

fn find_harness<'a>(harnesses: &'a [HarnessInfo], id: &str) -> &'a HarnessInfo {
    harnesses
        .iter()
        .find(|harness| harness.id == id)
        .unwrap_or_else(|| panic!("harness {id} missing: {harnesses:?}"))
}

fn launch_request(
    cwd: &Path,
    harness: Option<&str>,
    settings: ThreadSettings,
    prompt: Option<&str>,
    worktree_branch: Option<&str>,
) -> methods::ThreadLaunch {
    methods::ThreadLaunch {
        cwd: cwd.to_string_lossy().into_owned(),
        parent: None,
        thread_id: None,
        turn_id: None,
        title: Some("Catalog test".to_owned()),
        worktree_branch: worktree_branch.map(str::to_owned),
        harness: harness.map(str::to_owned),
        settings,
        prompt: prompt.map(str::to_owned),
        attachments: Vec::new(),
    }
}

async fn launch_ok(client: &Client, params: methods::ThreadLaunch) -> ThreadDetail {
    match rpc_ok(client, Request::ThreadLaunch(params)).await {
        Response::Thread(detail) => *detail,
        other => panic!("expected thread detail, got {other:?}"),
    }
}

fn assert_worktrees_empty(fixture: &Fixture) {
    let dir = fixture.state.join("worktrees");
    let entries = fs::read_dir(&dir).map_or(0, Iterator::count);
    assert_eq!(entries, 0, "no managed worktree should be created");
}

fn assert_no_prompt_logged(path: &Path) {
    let logged = fs::read_to_string(path).is_ok_and(|text| !text.trim().is_empty());
    assert!(
        !logged,
        "a live prompt reached the harness at {}",
        path.display()
    );
}

fn assert_reaped(pid: u32) {
    let raw = i32::try_from(pid).expect("pid fits i32");
    let pid = rustix::process::Pid::from_raw(raw).expect("nonzero pid");
    let result = rustix::process::test_kill_process(pid);
    assert!(
        matches!(result, Err(rustix::io::Errno::SRCH)),
        "process {raw} was not reaped: {result:?}"
    );
}

fn model_log_lines(path: &Path) -> Vec<String> {
    fs::read_to_string(path).map_or_else(
        |_| Vec::new(),
        |text| {
            text.lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_owned)
                .collect()
        },
    )
}

async fn next_harnesses_changed(
    events: &mut tokio::sync::broadcast::Receiver<Event>,
    timeout: Duration,
) -> Vec<HarnessInfo> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let event = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("harnesses event before timeout")
            .expect("event stream open");
        if let Event::HarnessesChanged { harnesses } = event {
            return harnesses;
        }
    }
}

#[tokio::test]
async fn startup_probe_populates_catalog_and_reaps_cleanly() {
    let fixture = Fixture::new();
    let delete_log = fixture.root.join("delete.log");
    let delete_log_path = fixture.secret("delete-log-path", &delete_log.to_string_lossy());
    let delete_flag = fixture.secret("delete-flag", "1");
    let late_ms = fixture.secret("late-ms", "80");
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
            boot_grace_ms: 2_000,
            harness_wait_ms: 2_000,
            probe_settle_ms: 500,
        },
    );
    let (server, client) = fixture.start().await;

    let snapshot = workspace_snapshot(&client).await;
    let echo = find_harness(&snapshot.harnesses, "echo");
    assert_eq!(echo.probe_state, HarnessProbeState::Ready);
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

    let snapshot = workspace_snapshot(&client).await;
    let missing = find_harness(&snapshot.harnesses, "missing");
    assert!(
        matches!(
            &missing.probe_state,
            HarnessProbeState::Unavailable { message }
                if message.contains("could not start harness")
        ),
        "{:?}",
        missing.probe_state
    );
    let auth = find_harness(&snapshot.harnesses, "auth");
    assert!(
        matches!(
            &auth.probe_state,
            HarnessProbeState::NeedsAuth { message }
                if message.to_ascii_lowercase().contains("auth")
        ),
        "{:?}",
        auth.probe_state
    );
    let echo = find_harness(&snapshot.harnesses, "echo");
    assert_eq!(echo.probe_state, HarnessProbeState::Ready);
    assert_ne!(echo.options.len(), 0);
    server.shutdown().await;
}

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
        Some(Knowledge::Known(_))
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
        let detail = common::thread_detail(&client, &parent_id).await;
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
async fn lazy_targeted_thinking_discovery_is_single_flight_and_restores_model() {
    let fixture = Fixture::new();
    let model_log = fixture.root.join("models.log");
    let model_log_path = fixture.secret("model-log-path", &model_log.to_string_lossy());
    let slow_ms = fixture.secret("slow-ms", "150");
    let echo = mock_acp_harness("echo", "Echo fixture", &[]);
    let env = Fixture::env_block(
        "echo",
        &[
            ("VIZ_MOCK_ACP_MODEL_LOG", &model_log_path),
            ("VIZ_MOCK_ACP_SLOW_PROBE_MS", &slow_ms),
        ],
    );
    fixture.configure(
        &[echo],
        &env,
        Timing {
            boot_grace_ms: 2_000,
            harness_wait_ms: 2_000,
            probe_settle_ms: 20,
        },
    );
    let (server, client) = fixture.start().await;
    assert!(
        model_log_lines(&model_log).is_empty(),
        "startup sets no model"
    );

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
    let second_client = client.clone();
    let first = tokio::spawn(async move { first_client.call(high).await });
    let second = tokio::spawn(async move { second_client.call(low).await });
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
async fn slow_startup_probe_admits_after_discovery_and_bounds_waits() {
    let fixture = Fixture::new();
    let slow_ms = fixture.secret("slow-ms", "500");
    let echo = mock_acp_harness("echo", "Slow fixture", &[]);
    let env = Fixture::env_block("echo", &[("VIZ_MOCK_ACP_SLOW_PROBE_MS", &slow_ms)]);
    fixture.configure(
        &[echo],
        &env,
        Timing {
            boot_grace_ms: 50,
            harness_wait_ms: 2_000,
            probe_settle_ms: 20,
        },
    );
    let started = Instant::now();
    let server = fixture.start_server().await;
    assert!(
        started.elapsed() < Duration::from_millis(350),
        "boot grace returns while the slow probe runs: {:?}",
        started.elapsed()
    );
    let client = fixture.connect().await;
    let mut events = client.subscribe_events().expect("events");
    let initial = workspace_snapshot(&client).await;
    assert!(matches!(
        find_harness(&initial.harnesses, "echo").probe_state,
        HarnessProbeState::Probing
    ));

    let wait_started = Instant::now();
    let launched = launch_ok(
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
    assert!(
        wait_started.elapsed() >= Duration::from_millis(100),
        "launch awaited the still-probing harness"
    );
    assert_eq!(launched.summary.harness.as_deref(), Some("echo"));
    let ready = next_harnesses_changed(&mut events, Duration::from_secs(5)).await;
    assert_eq!(
        find_harness(&ready, "echo").probe_state,
        HarnessProbeState::Ready
    );
    assert_eq!(
        find_harness(&workspace_snapshot(&client).await.harnesses, "echo").probe_state,
        HarnessProbeState::Ready
    );
    server.shutdown().await;

    // A bounded admission wait times out with a retryable unavailable error.
    let timeout_fixture = Fixture::new();
    let slow_ms = timeout_fixture.secret("slow-ms", "1500");
    let pid_file = timeout_fixture.root.join("probe.pid");
    let pid_path = timeout_fixture.secret("pid-path", &pid_file.to_string_lossy());
    let echo = mock_acp_harness("echo", "Slow fixture", &[]);
    let env = Fixture::env_block(
        "echo",
        &[
            ("VIZ_MOCK_ACP_SLOW_PROBE_MS", &slow_ms),
            ("VIZ_MOCK_ACP_PID_FILE", &pid_path),
        ],
    );
    timeout_fixture.configure(
        &[echo],
        &env,
        Timing {
            boot_grace_ms: 50,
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
    common::wait_for_file(&pid_file, Duration::from_secs(2)).await;
    let pid: u32 = fs::read_to_string(&pid_file)
        .expect("probe pid")
        .trim()
        .parse()
        .expect("parse pid");
    server.shutdown().await;
    assert_reaped(pid);
}

#[tokio::test]
async fn refresh_is_single_flight_and_keeps_stale_catalog_facts() {
    let fixture = Fixture::new();
    let script = fixture.root.join("harness.sh");
    let spawn_log = fixture.root.join("spawn.log");
    let down_gate = fixture.root.join("down");
    let mock = mock_acp_binary();
    let quote = |path: &Path| format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"));
    let body = format!(
        "#!/bin/sh\nprintf 'x\\n' >> {}\nif [ -e {} ]; then\n  printf 'simulated failure\\n' >&2\n  exit 7\nfi\nexec {} \"$@\"\n",
        quote(&spawn_log),
        quote(&down_gate),
        quote(&mock),
    );
    fs::write(&script, body).expect("write harness script");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod script");
    let harness = NamedHarness::new(
        "echo",
        HarnessConfig::new(script.to_string_lossy().into_owned()).with_name("Script fixture"),
    );
    fixture.configure(&[harness], "", FAST);
    let (server, client) = fixture.start().await;
    let ready = workspace_snapshot(&client).await;
    let initial_options = find_harness(&ready.harnesses, "echo").options.clone();
    assert_eq!(
        find_harness(&ready.harnesses, "echo").probe_state,
        HarnessProbeState::Ready
    );
    assert_ne!(initial_options.len(), 0);
    let initial_spawns = model_log_lines(&spawn_log).len();
    assert_eq!(initial_spawns, 1, "startup probed once");

    let mut events = client.subscribe_events().expect("events");
    fs::write(&down_gate, "down").expect("fail re-probe");
    let left = client.clone();
    let right = client.clone();
    let first = tokio::spawn(async move { left.call(methods::HarnessesRefresh).await });
    let second = tokio::spawn(async move { right.call(methods::HarnessesRefresh).await });
    let first = first.await.expect("join first").expect("first refresh");
    let second = second.await.expect("join second").expect("second refresh");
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

    fs::remove_file(&down_gate).expect("allow re-probe");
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

    let snapshot = workspace_snapshot(&client).await;
    let echo = find_harness(&snapshot.harnesses, "echo");
    assert!(
        matches!(&echo.probe_state, HarnessProbeState::Stale { message }
            if message.contains("rejected") && message.contains("deep")),
        "{:?}",
        echo.probe_state
    );
    assert!(!echo.options.is_empty(), "stale retains observed options");
    assert!(matches!(
        echo.model_thinking.get("deep"),
        Some(Knowledge::Known(_))
    ));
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
async fn targeted_thinking_probe_restores_the_model_after_a_switch_error() {
    let cwd = tempfile::tempdir().expect("temp dir");
    let log = cwd.path().join("models.log");
    let log_arg = format!("VIZ_MOCK_ACP_MODEL_LOG={}", log.to_string_lossy());
    let config = viz_acp::HarnessConfig {
        name: None,
        command: "env".to_owned(),
        args: vec![log_arg, mock_acp_binary().to_string_lossy().into_owned()],
        env: BTreeMap::new(),
        idle_timeout_secs: None,
        settings: ThreadSettings::default(),
    };
    let tracker = viz_acp::ProcessTracker::new();
    let error = tokio::time::timeout(
        Duration::from_secs(20),
        viz_acp::probe_model_thinking(&config, cwd.path(), &tracker, "nope"),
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
