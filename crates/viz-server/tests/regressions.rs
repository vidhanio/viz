#![expect(
    clippy::panic,
    clippy::wildcard_enum_match_arm,
    reason = "black-box assertions extract expected wire variants"
)]

//! Black-box daemon regression tests over the RPC socket and echo fixture.

use std::{
    collections::BTreeMap,
    fmt::Write as _,
    fs,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use tempfile::TempDir;
use viz_protocol::{
    AttachmentInput, EntryCursor, EntryData, ErrorCode, Event, OptionValue, Patch, Request,
    Response, RpcError, SendOutcome, SubscriptionProvider, SubscriptionUsage, ThreadId,
    ThreadSettings, TurnId, UsageStatus, WaitOutcome, methods,
};
use viz_rpc::Client;
use viz_server::Server;

const SENTINEL: &str = "DO-NOT-LEAK-BEARER-SENTINEL";

fn harness_toml(id: &str) -> String {
    viz_testkit::mock_acp_harness(id, "Echo fixture", &[])
        .to_toml()
        .expect("serialize echo harness")
}

struct Daemon {
    _dir: TempDir,
    root: PathBuf,
    config: PathBuf,
    socket: PathBuf,
    state: PathBuf,
}

impl Daemon {
    fn new(extra: &str) -> Self {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path().to_path_buf();
        let socket = root.join("run/rpc.sock");
        let state = root.join("state");
        let config = root.join("config.toml");
        let text = format!(
            "[server]\nenvironment = \"test\"\nsocket = {:?}\nstate_dir = {:?}\nprobe_settle_ms = 20\n{extra}",
            socket.to_str().expect("socket UTF-8"),
            state.to_str().expect("state UTF-8"),
        );
        fs::write(&config, text).expect("write config");
        Self {
            _dir: dir,
            root,
            config,
            socket,
            state,
        }
    }

    async fn start(&self) -> (Server, Client) {
        let server = Server::start(Some(&self.config))
            .await
            .expect("start server");
        let client = viz_rpc::RawClient::connect_unix(&self.socket)
            .await
            .expect("connect client")
            .negotiate()
            .await
            .expect("negotiate hello");
        (server, client)
    }
}

fn secret_file(path: &Path, value: &str) -> PathBuf {
    fs::write(path, value).expect("write secret fixture");
    path.to_path_buf()
}

fn secret_entry(name: &str, path: &Path) -> String {
    format!(
        "{name} = {{ file = {} }}",
        serde_json::to_string(path.to_str().expect("path UTF-8")).expect("json")
    )
}

async fn rpc_ok(client: &Client, request: Request) -> Response {
    let label = format!("{request:?}");
    client
        .call_raw(request)
        .await
        .unwrap_or_else(|error| panic!("RPC failed for {label}: {error:?}"))
}

async fn rpc_err(client: &Client, request: Request) -> RpcError {
    match client.call_raw(request).await {
        Ok(response) => panic!("RPC unexpectedly succeeded: {response:?}"),
        Err(viz_rpc::Error::Rpc(error)) => error,
        Err(error) => panic!("unexpected transport error: {error:?}"),
    }
}

fn launch_request(cwd: &Path) -> Request {
    Request::ThreadLaunch(methods::ThreadLaunch {
        cwd: cwd.to_string_lossy().into_owned(),
        parent: None,
        thread_id: None,
        turn_id: None,
        title: Some("Regression".to_owned()),
        worktree_branch: None,
        harness: Some("echo".to_owned()),
        settings: ThreadSettings::default(),
        prompt: None,
        attachments: Vec::new(),
    })
}

async fn launch(client: &Client, cwd: &Path) -> ThreadId {
    let response = rpc_ok(client, launch_request(cwd)).await;
    let Response::Thread(detail) = response else {
        panic!("expected thread detail, got {response:?}");
    };
    detail.summary.id
}

async fn send(client: &Client, id: &ThreadId, text: &str) -> TurnId {
    let response = rpc_ok(
        client,
        Request::ThreadSend(methods::ThreadSend {
            id: id.clone(),
            text: text.to_owned(),
            attachments: Vec::<AttachmentInput>::new(),
            turn_id: None,
        }),
    )
    .await;
    let Response::Send(outcome) = response else {
        panic!("expected send outcome, got {response:?}");
    };
    match outcome {
        SendOutcome::Started(turn) => turn.id,
        SendOutcome::Steering { turn_id } => turn_id,
    }
}

async fn wait_outcome(client: &Client, id: &ThreadId) -> WaitOutcome {
    let response = rpc_ok(
        client,
        Request::ThreadWait(methods::ThreadWait {
            id: id.clone(),
            timeout_ms: Some(20_000),
        }),
    )
    .await;
    let Response::Wait { outcome } = response else {
        panic!("expected wait, got {response:?}");
    };
    outcome
}

async fn completed_answer(client: &Client, id: &ThreadId, text: &str) -> String {
    let _turn = send(client, id, text).await;
    match wait_outcome(client, id).await {
        WaitOutcome::Completed {
            status: viz_protocol::TurnOutcome::Completed,
            answer,
            error: None,
        } => answer.expect("answer"),
        other => panic!("expected completed turn, got {other:?}"),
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

fn wait_for_file(path: &Path) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !path.exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "file did not appear: {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

async fn wait_for_file_async(path: &Path) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !path.exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "file did not appear: {}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one mid-turn settings and harness-switch workflow reads in order"
)]
async fn settings_change_mid_turn_and_apply_next_turn_but_harness_switches_wait() {
    let extra = format!("{}{}", harness_toml("echo"), harness_toml("other"));
    let daemon = Daemon::new(&extra);
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work dir");
    let (server, client) = daemon.start().await;
    let thread = launch(&client, &work).await;
    let first_session = session_id(&completed_answer(&client, &thread, "session-id").await);
    let gate = daemon.root.join("active-gate");
    let _held = send(&client, &thread, &format!("hold {}", gate.display())).await;
    wait_for_file(&PathBuf::from(format!("{}.started", gate.display())));
    let steered = send(&client, &thread, "settings").await;

    let settings = ThreadSettings {
        model: Some("deep".to_owned()),
        thinking: Some("low".to_owned()),
        options: BTreeMap::from([("speed".to_owned(), OptionValue::Select("fast".to_owned()))]),
    };
    let updated = match rpc_ok(
        &client,
        Request::ThreadUpdate(methods::ThreadUpdate {
            id: thread.clone(),
            title: None,
            archived: None,
            unread: None,
            harness: Patch::Unchanged,
            settings: Some(settings.clone()),
        }),
    )
    .await
    {
        Response::Thread(detail) => *detail,
        other => panic!("expected update result: {other:?}"),
    };
    assert_eq!(updated.summary.settings, settings, "accepted mid-turn");

    let error = rpc_err(
        &client,
        Request::ThreadUpdate(methods::ThreadUpdate {
            id: thread.clone(),
            title: None,
            archived: None,
            unread: None,
            harness: Patch::Set("other".to_owned()),
            settings: None,
        }),
    )
    .await;
    assert_eq!(error.code, ErrorCode::Conflict);
    assert!(error.message.contains("switch harness"), "{error:?}");

    fs::write(&gate, "go").expect("release gate");
    let response = rpc_ok(
        &client,
        Request::ThreadWaitTurn(methods::ThreadWaitTurn {
            id: thread.clone(),
            turn_id: steered,
            timeout_ms: Some(20_000),
        }),
    )
    .await;
    let Response::Wait {
        outcome: WaitOutcome::Completed {
            answer: Some(answer),
            ..
        },
    } = response
    else {
        panic!("expected the steered turn to complete: {response:?}");
    };
    assert!(
        answer.ends_with("mode=full-access model=deep thinking=low"),
        "the steered turn runs with the new settings: {answer}"
    );
    let kept_session = session_id(&completed_answer(&client, &thread, "session-id").await);
    assert_eq!(
        kept_session, first_session,
        "settings never reopen the session"
    );

    match rpc_ok(
        &client,
        Request::ThreadUpdate(methods::ThreadUpdate {
            id: thread.clone(),
            title: None,
            archived: None,
            unread: None,
            harness: Patch::Set("other".to_owned()),
            settings: None,
        }),
    )
    .await
    {
        Response::Thread(detail) => {
            assert_eq!(detail.summary.harness.as_deref(), Some("other"));
            assert_eq!(
                detail.summary.settings, settings,
                "settings survive a switch"
            );
        }
        other => panic!("expected update result: {other:?}"),
    }
    let fresh_session = session_id(&completed_answer(&client, &thread, "session-id").await);
    assert_ne!(
        fresh_session, first_session,
        "an idle harness switch reopens"
    );
    server.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
#[expect(
    clippy::too_many_lines,
    reason = "one controlled-time idle harness expiry workflow reads in order"
)]
async fn idle_waits_do_not_retain_the_harness() {
    let dir = tempfile::tempdir().expect("temp");
    let resume = secret_file(&dir.path().join("resume"), "load");
    let extra = format!(
        "{}[server.harnesses.echo.env]\n{}\n",
        harness_toml("echo"),
        secret_entry("VIZ_MOCK_ACP_RESUME", &resume)
    );
    let daemon = Daemon::new(&extra);
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work dir");
    let (server, client) = daemon.start().await;
    let thread = launch(&client, &work).await;
    let before = session_id(&completed_answer(&client, &thread, "session-id").await);

    tokio::time::pause();
    let busy = tokio::spawn(async {
        loop {
            tokio::task::yield_now().await;
        }
    });
    for _ in 0..4 {
        let response = rpc_ok(
            &client,
            Request::ThreadWait(methods::ThreadWait {
                id: thread.clone(),
                timeout_ms: None,
            }),
        )
        .await;
        let Response::Wait { outcome } = response else {
            panic!("expected wait response: {response:?}");
        };
        assert!(
            matches!(outcome, WaitOutcome::Completed { .. }),
            "idle wait outcome: {outcome:?}"
        );
        tokio::time::advance(Duration::from_secs(90)).await;
        tokio::task::yield_now().await;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    loop {
        let Response::Thread(detail) = rpc_ok(
            &client,
            Request::ThreadGet(methods::ThreadGet { id: thread.clone() }),
        )
        .await
        else {
            panic!("expected detail");
        };
        if detail.available_options.is_empty() && detail.commands.is_empty() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "idle harness was not dropped: {detail:?}"
        );
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
    }
    let _turn = send(&client, &thread, "restored-by").await;
    let restored = match rpc_ok(
        &client,
        Request::ThreadWait(methods::ThreadWait {
            id: thread.clone(),
            timeout_ms: None,
        }),
    )
    .await
    {
        Response::Wait {
            outcome:
                WaitOutcome::Completed {
                    status: viz_protocol::TurnOutcome::Completed,
                    answer,
                    error: None,
                },
        } => answer.expect("restored answer"),
        other => panic!("expected restored completion: {other:?}"),
    };
    assert!(
        restored.contains("restored=load"),
        "restored answer: {restored}"
    );
    let _turn = send(&client, &thread, "session-id").await;
    let after = match rpc_ok(
        &client,
        Request::ThreadWait(methods::ThreadWait {
            id: thread.clone(),
            timeout_ms: None,
        }),
    )
    .await
    {
        Response::Wait {
            outcome:
                WaitOutcome::Completed {
                    status: viz_protocol::TurnOutcome::Completed,
                    answer,
                    error: None,
                },
        } => session_id(&answer.expect("session answer")),
        other => panic!("expected session completion: {other:?}"),
    };
    assert_eq!(after, before, "resumed session id changed");
    busy.abort();
    server.shutdown().await;
}

#[tokio::test]
async fn oversized_subscribe_baseline_does_not_start_forwarding() {
    let extra = harness_toml("echo");
    let daemon = Daemon::new(&extra);
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work dir");
    let (server, client) = daemon.start().await;
    let thread = launch(&client, &work).await;
    // `entries` tool output is capped at 64 KiB per entry, so `churn`
    // accumulates a single oversized assistant text baseline instead.
    let _turn = send(&client, &thread, "churn 210 180000").await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let Response::Thread(detail) = rpc_ok(
            &client,
            Request::ThreadGet(methods::ThreadGet { id: thread.clone() }),
        )
        .await
        else {
            panic!("expected detail");
        };
        if detail.running_turn.is_none() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "churn never finished"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut events = client.subscribe_events().expect("events");
    let error = rpc_err(
        &client,
        Request::ThreadSubscribe(methods::ThreadSubscribe { id: thread.clone() }),
    )
    .await;
    assert_eq!(error.code, ErrorCode::Internal);
    assert!(
        error.message.contains("response could not be sent"),
        "{error}"
    );
    let _ = send(&client, &thread, "after oversized baseline").await;
    let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        let Ok(event) = tokio::time::timeout(remaining, events.recv()).await else {
            break;
        };
        let event = event.expect("event stream");
        assert!(
            !matches!(event, Event::Thread { .. }),
            "thread event forwarded after oversized baseline: {event:?}"
        );
    }
    server.shutdown().await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one timer tick workflow covers firing, cancellation, and rollback eligibility"
)]
async fn timers_fire_cancel_and_retry_after_failed_enqueue() {
    let extra = format!(
        "{}[bots.one]\nharness = \"echo\"\n\
         [bots.two]\nharness = \"echo\"\n",
        harness_toml("echo"),
    );
    let daemon = Daemon::new(&extra);
    let (server, client) = daemon.start().await;
    let Response::WorkspaceSnapshot(snapshot) = rpc_ok(
        &client,
        Request::WorkspaceSnapshot(methods::WorkspaceSnapshot),
    )
    .await
    else {
        panic!("expected snapshot");
    };
    let home = |handle: &str| {
        snapshot
            .bots
            .iter()
            .find(|bot| bot.handle == handle)
            .expect("configured bot")
            .home_thread
            .clone()
    };
    let one = home("one");
    let two = home("two");
    tokio::time::pause();
    let busy = tokio::spawn(async {
        loop {
            tokio::task::yield_now().await;
        }
    });
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    let now_ms = i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_millis(),
    )
    .expect("timestamp");
    let remind = |bot: &str, due_at: i64, prompt: &str| {
        Request::BotRemind(methods::BotRemind {
            bot: bot.to_owned(),
            due_at,
            recurrence: None,
            prompt: prompt.to_owned(),
            reply_to: None,
        })
    };
    let Response::Timer(failing) = rpc_ok(&client, remind("one", now_ms - 3_000, "retry me")).await
    else {
        panic!("expected timer");
    };
    let Response::Timer(canceled) =
        rpc_ok(&client, remind("one", now_ms - 2_000, "cancel me")).await
    else {
        panic!("expected timer");
    };
    rpc_ok(
        &client,
        Request::BotCancelReminder(methods::BotCancelReminder {
            id: canceled.id.clone(),
        }),
    )
    .await;
    let Response::Timer(trigger) =
        rpc_ok(&client, remind("two", now_ms - 1_000, "tick probe")).await
    else {
        panic!("expected timer");
    };

    let _ = rpc_ok(
        &client,
        Request::ThreadGet(methods::ThreadGet { id: one.clone() }),
    )
    .await;
    let db = daemon.state.join("test/viz.sqlite");
    let mut conn = {
        use sqlx::Connection as _;
        sqlx::SqliteConnection::connect(&format!("sqlite:{}", db.display()))
            .await
            .expect("open db")
    };
    #[expect(
        clippy::disallowed_methods,
        reason = "black-box timer rollback test corrupts the sandbox SQLite database to simulate a hidden home row"
    )]
    sqlx::query("PRAGMA foreign_keys = OFF")
        .execute(&mut conn)
        .await
        .expect("disable fk");
    let hidden = format!("{one}-hidden");
    #[expect(
        clippy::disallowed_methods,
        reason = "black-box timer rollback test corrupts the sandbox SQLite database to simulate a hidden home row"
    )]
    let hidden_rows = sqlx::query("UPDATE threads SET id = ?1 WHERE id = ?2")
        .bind(&hidden)
        .bind(one.as_str())
        .execute(&mut conn)
        .await
        .expect("hide home")
        .rows_affected();
    assert_eq!(hidden_rows, 1, "hidden home row");
    let error = rpc_err(
        &client,
        Request::ThreadGet(methods::ThreadGet { id: one.clone() }),
    )
    .await;
    assert_eq!(
        error.code,
        ErrorCode::NotFound,
        "hidden home visible: {error}"
    );
    tokio::time::advance(Duration::from_secs(30)).await;
    let mut saw_probe = false;
    for _ in 0..2_000 {
        if prompt_present(&client, &two, "tick probe").await {
            saw_probe = true;
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(saw_probe, "healthy timer did not fire");
    let mut timers = Vec::new();
    for _ in 0..500 {
        let Response::Timers { timers: current } = rpc_ok(
            &client,
            Request::BotReminders(methods::BotReminders {
                bot: Some("one".to_owned()),
            }),
        )
        .await
        else {
            panic!("expected timers");
        };
        if current.iter().any(|timer| timer.id == failing.id) {
            timers = current;
            break;
        }
        timers = current;
        tokio::task::yield_now().await;
    }
    if !timers.iter().any(|timer| timer.id == failing.id) {
        let Response::Timers { timers: all } = rpc_ok(
            &client,
            Request::BotReminders(methods::BotReminders { bot: None }),
        )
        .await
        else {
            panic!("expected all timers");
        };
        panic!(
            "failed timer was consumed despite rolled-back enqueue: bot_one={timers:?} all={all:?} retry_prompt={}",
            prompt_present(&client, &one, "retry me").await
        );
    }
    assert!(
        !timers.iter().any(|timer| timer.id == canceled.id),
        "canceled timer is still listed"
    );
    #[expect(
        clippy::disallowed_methods,
        reason = "black-box timer rollback test restores the sandbox SQLite database after simulating a hidden home row"
    )]
    let restored_rows = sqlx::query("UPDATE threads SET id = ?2 WHERE id = ?1")
        .bind(&hidden)
        .bind(one.as_str())
        .execute(&mut conn)
        .await
        .expect("restore home")
        .rows_affected();
    assert_eq!(restored_rows, 1, "restored home row");
    drop(conn);
    tokio::time::advance(Duration::from_secs(30)).await;
    let mut saw_retry = false;
    for _ in 0..2_000 {
        if prompt_present(&client, &one, "retry me").await {
            saw_retry = true;
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(saw_retry, "failed timer was not retried after rollback");
    let Response::Timers { timers } = rpc_ok(
        &client,
        Request::BotReminders(methods::BotReminders {
            bot: Some("one".to_owned()),
        }),
    )
    .await
    else {
        panic!("expected timers");
    };
    assert!(
        !timers
            .iter()
            .any(|timer| timer.id == failing.id || timer.id == trigger.id),
        "one-shot timers should be consumed: {timers:?}"
    );
    assert!(!prompt_present(&client, &one, "cancel me").await);
    busy.abort();
    server.shutdown().await;
}

async fn prompt_present(client: &Client, id: &ThreadId, text: &str) -> bool {
    let Ok(Response::Entries(viz_protocol::EntryPage { entries, .. })) = client
        .call_raw(Request::ThreadEntries(methods::ThreadEntries {
            id: id.clone(),
            cursor: EntryCursor::Latest,
            limit: Some(50),
        }))
        .await
    else {
        return false;
    };
    entries.iter().any(
        |entry| matches!(&entry.data, EntryData::Prompt { text: prompt, .. } if prompt == text),
    )
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one stalled-actor cancellation workflow reads in order"
)]
async fn canceled_keyed_spawn_releases_reservation_for_retry() {
    let extra = format!(
        "{}[bots.keeper]\nharness = \"echo\"\n",
        harness_toml("echo"),
    );
    let daemon = Daemon::new(&extra);
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work dir");
    let (server, client) = daemon.start().await;
    let Response::WorkspaceSnapshot(snapshot) = rpc_ok(
        &client,
        Request::WorkspaceSnapshot(methods::WorkspaceSnapshot),
    )
    .await
    else {
        panic!("expected snapshot");
    };
    let home = snapshot
        .bots
        .iter()
        .find(|bot| bot.handle == "keeper")
        .expect("keeper bot")
        .home_thread
        .clone();
    let home_path = daemon.state.join("bots/keeper");
    for args in [
        vec![
            "init".to_owned(),
            "--quiet".to_owned(),
            "--initial-branch=main".to_owned(),
        ],
        vec![
            "config".to_owned(),
            "user.name".to_owned(),
            "Test".to_owned(),
        ],
        vec![
            "config".to_owned(),
            "user.email".to_owned(),
            "test@example.com".to_owned(),
        ],
    ] {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(&home_path)
            .args(&args)
            .status()
            .expect("git command");
        assert!(status.success(), "git {args:?}");
    }
    let commit_gate = daemon.root.join("commit-gate");
    let commit_started = daemon.root.join("commit-started");
    let filter = daemon.root.join("stall-filter.sh");
    fs::write(
        &filter,
        format!(
            "#!/bin/sh\ntouch {commit_started:?}\nwhile [ ! -f {commit_gate:?} ]; \
             do sleep 0.01; done\ncat\n"
        ),
    )
    .expect("write filter");
    fs::set_permissions(&filter, fs::Permissions::from_mode(0o755)).expect("chmod filter");
    let status = std::process::Command::new("git")
        .arg("-C")
        .arg(&home_path)
        .args(["config", "filter.stall.clean"])
        .arg(&filter)
        .status()
        .expect("configure filter");
    assert!(status.success());
    fs::write(home_path.join(".gitattributes"), "MEMORY.md filter=stall\n").expect("gitattributes");
    let _ = send(&client, &home, "remember blocked").await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !commit_started.exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "commit did not start"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let first_socket = daemon.socket.clone();
    let parent_for_first = home.clone();
    let first = tokio::spawn(async move {
        let first_client = viz_rpc::RawClient::connect_unix(&first_socket)
            .await
            .expect("first connect")
            .negotiate()
            .await
            .expect("negotiate hello");
        let _first_result = first_client
            .call_raw(Request::AgentSpawn(methods::AgentSpawn {
                parent_id: parent_for_first,
                prompt: "retry task".to_owned(),
                title: Some("Retried".to_owned()),
                env: None,
                worktree: viz_protocol::WorktreeMode::Inherit,
                harness: None,
                settings: ThreadSettings::default(),
                dedup_key: Some("cancel-key".to_owned()),
            }))
            .await;
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    first.abort();
    let _aborted = first.await;

    let retry_socket = daemon.socket.clone();
    let parent_for_retry = home.clone();
    let retry = tokio::spawn(async move {
        let retry_client = viz_rpc::RawClient::connect_unix(&retry_socket)
            .await
            .expect("retry connect")
            .negotiate()
            .await
            .expect("negotiate hello");
        retry_client
            .call_raw(Request::AgentSpawn(methods::AgentSpawn {
                parent_id: parent_for_retry,
                prompt: "retry task".to_owned(),
                title: Some("Retried".to_owned()),
                env: None,
                worktree: viz_protocol::WorktreeMode::Inherit,
                harness: None,
                settings: ThreadSettings::default(),
                dedup_key: Some("cancel-key".to_owned()),
            }))
            .await
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    fs::write(&commit_gate, "go").expect("release commit");
    let spawned = tokio::time::timeout(Duration::from_secs(15), retry)
        .await
        .expect("retry did not finish")
        .expect("retry task");
    let spawned = spawned.unwrap_or_else(|error| panic!("retry failed: {error:?}"));
    let Response::Child(child) = spawned else {
        panic!("expected child response: {spawned:?}");
    };
    let child_id = child.child.thread_id;
    let Response::Wait { outcome } = rpc_ok(
        &client,
        Request::ThreadWait(methods::ThreadWait {
            id: child_id.clone(),
            timeout_ms: Some(20_000),
        }),
    )
    .await
    else {
        panic!("expected wait response");
    };
    assert!(
        matches!(
            outcome,
            WaitOutcome::Completed {
                status: viz_protocol::TurnOutcome::Completed,
                ..
            }
        ),
        "child outcome: {outcome:?}"
    );
    let Response::Children { children } = rpc_ok(
        &client,
        Request::AgentList(methods::AgentList {
            parent_id: home.clone(),
        }),
    )
    .await
    else {
        panic!("expected children response");
    };
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].child.thread_id, child_id);
    server.shutdown().await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one stalled bot completion workflow reads in order"
)]
async fn stalled_bot_home_does_not_delay_other_bot_child_wakeup() {
    let extra = format!(
        "{}[bots.alpha]\nharness = \"echo\"\n\
         [bots.beta]\nharness = \"echo\"\n",
        harness_toml("echo"),
    );
    let daemon = Daemon::new(&extra);
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work");
    let (server, client) = daemon.start().await;
    let Response::WorkspaceSnapshot(snapshot) = rpc_ok(
        &client,
        Request::WorkspaceSnapshot(methods::WorkspaceSnapshot),
    )
    .await
    else {
        panic!("expected snapshot");
    };
    let home = |handle: &str| {
        snapshot
            .bots
            .iter()
            .find(|bot| bot.handle == handle)
            .expect("bot")
            .home_thread
            .clone()
    };
    let alpha = home("alpha");
    let beta = home("beta");
    let alpha_path = daemon.state.join("bots/alpha");
    for args in [
        vec![
            "init".to_owned(),
            "--quiet".to_owned(),
            "--initial-branch=main".to_owned(),
        ],
        vec![
            "config".to_owned(),
            "user.name".to_owned(),
            "Test".to_owned(),
        ],
        vec![
            "config".to_owned(),
            "user.email".to_owned(),
            "test@example.com".to_owned(),
        ],
    ] {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(&alpha_path)
            .args(&args)
            .status()
            .expect("git command");
        assert!(status.success(), "git {args:?}");
    }
    let gate = daemon.root.join("alpha-gate");
    let started = daemon.root.join("alpha-started");
    let filter = daemon.root.join("alpha-filter.sh");
    fs::write(
        &filter,
        format!(
            "#!/bin/sh\ntouch {}\nwhile [ ! -f {} ]; \
             do sleep 0.01; done\ncat\n",
            started.display(),
            gate.display()
        ),
    )
    .expect("filter");
    fs::set_permissions(&filter, fs::Permissions::from_mode(0o755)).expect("chmod");
    let status = std::process::Command::new("git")
        .arg("-C")
        .arg(&alpha_path)
        .args(["config", "filter.stall.clean"])
        .arg(&filter)
        .status()
        .expect("git config");
    assert!(status.success());
    fs::write(
        alpha_path.join(".gitattributes"),
        "MEMORY.md filter=stall\n",
    )
    .expect("gitattributes");
    let _ = send(&client, &alpha, "remember blocked").await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !started.exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "commit did not start"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let child = |parent: ThreadId, prompt: &'static str| {
        Request::AgentSpawn(methods::AgentSpawn {
            parent_id: parent,
            prompt: prompt.to_owned(),
            title: Some(prompt.to_owned()),
            env: None,
            worktree: viz_protocol::WorktreeMode::Inherit,
            harness: Some("echo".to_owned()),
            settings: ThreadSettings::default(),
            dedup_key: None,
        })
    };
    for (parent, prompt) in [(&alpha, "alpha child"), (&beta, "beta child")] {
        let Response::Child(child) = rpc_ok(&client, child(parent.clone(), prompt)).await else {
            panic!("expected child");
        };
        let Response::Wait { outcome } = rpc_ok(
            &client,
            Request::ThreadWait(methods::ThreadWait {
                id: child.child.thread_id,
                timeout_ms: Some(10_000),
            }),
        )
        .await
        else {
            panic!("expected wait");
        };
        assert!(
            matches!(outcome, WaitOutcome::Completed { .. }),
            "child outcome: {outcome:?}"
        );
    }
    let beta_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if task_result_present(&client, &beta).await {
            break;
        }
        assert!(!gate.exists(), "test gate must stay closed");
        assert!(
            tokio::time::Instant::now() < beta_deadline,
            "stalled alpha home delayed beta child completion"
        );
        assert!(
            !wakeup_prompt_present(&client, &alpha).await,
            "alpha child wakeup must remain blocked until its commit finishes"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(task_result_present(&client, &beta).await);
    fs::write(&gate, "go").expect("release alpha commit");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if wakeup_prompt_present(&client, &alpha).await {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "alpha wakeup never resumed"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    server.shutdown().await;
}

async fn task_result_present(client: &Client, id: &ThreadId) -> bool {
    let Ok(Response::Entries(viz_protocol::EntryPage { entries, .. })) = client
        .call_raw(Request::ThreadEntries(methods::ThreadEntries {
            id: id.clone(),
            cursor: EntryCursor::Latest,
            limit: Some(50),
        }))
        .await
    else {
        return false;
    };
    entries.iter().any(|entry| {
        matches!(
            &entry.data,
            EntryData::TaskResult { child, .. } if !child.thread_id.as_str().is_empty()
        )
    })
}

async fn wakeup_prompt_present(client: &Client, id: &ThreadId) -> bool {
    let Ok(Response::Entries(viz_protocol::EntryPage { entries, .. })) = client
        .call_raw(Request::ThreadEntries(methods::ThreadEntries {
            id: id.clone(),
            cursor: EntryCursor::Latest,
            limit: Some(50),
        }))
        .await
    else {
        return false;
    };
    entries.iter().any(|entry| {
        matches!(
            &entry.data,
            EntryData::Prompt { text, .. } if text.starts_with("Subagent ")
        )
    })
}

fn find_usage(
    snapshot: &[SubscriptionUsage],
    provider: SubscriptionProvider,
) -> &SubscriptionUsage {
    snapshot
        .iter()
        .find(|entry| entry.provider == provider)
        .expect("provider snapshot")
}

async fn refresh(client: &Client) -> Vec<SubscriptionUsage> {
    match rpc_ok(
        client,
        Request::SubscriptionsRefresh(methods::SubscriptionsRefresh),
    )
    .await
    {
        Response::Subscriptions { subscriptions } => subscriptions,
        other => panic!("expected subscriptions: {other:?}"),
    }
}

async fn refresh_event(
    client: &Client,
    events: &mut tokio::sync::broadcast::Receiver<Event>,
) -> Vec<SubscriptionUsage> {
    let refreshed = refresh(client).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "no matching subscriptions event");
        let event = tokio::time::timeout(remaining, events.recv())
            .await
            .expect("event before timeout")
            .expect("event channel open");
        if let Event::SubscriptionsChanged { subscriptions } = event
            && serde_json::to_value(&subscriptions).expect("json")
                == serde_json::to_value(&refreshed).expect("json")
        {
            assert!(
                !serde_json::to_string(&subscriptions)
                    .expect("json")
                    .contains(SENTINEL),
                "sentinel leaked in subscription event"
            );
            return subscriptions;
        }
    }
}

const CODEX_SEL: &str = r#"
MODE=__MODE__
mode=$(tr -d '[:space:]' < "$MODE" 2>/dev/null || true)
if [ ! -f "$HOME/.codex/fixture-credentials" ]; then
    printf 'fixture credentials missing\n' >&2
    exit 2
fi
while IFS= read -r raw || [ -n "$raw" ]; do
    id=$(printf '%s\n' "$raw" | sed -n 's/.*"id"[[:space:]]*:[[:space:]]*\([^,}[:space:]]*\).*/\1/p' | head -n 1)
    method=$(printf '%s\n' "$raw" | sed -n 's/.*"method"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)
    [ -n "$id" ] || continue
    [ -n "$method" ] || continue
    case "$method" in
        initialize)
            cat <<EOF
{"jsonrpc":"2.0","id":$id,"result":{}}
EOF
            ;;
        account/read)
            if [ "$mode" = missing ]; then
                result='{}'
            elif [ "$mode" = null ]; then
                result='{"account":null}'
            elif [ "$mode" = api_key ]; then
                result='{"account":{"type":"apiKey"}}'
            else
                result='{"account":{"type":"chatgpt"}}'
            fi
            cat <<EOF
{"jsonrpc":"2.0","id":$id,"result":$result}
EOF
            ;;
        account/rateLimits/read)
            if [ "$mode" = rpc_error ]; then
                cat <<EOF
{"jsonrpc":"2.0","id":$id,"error":{"code":-32603,"message":"Bearer __SENTINEL__"}}
EOF
            elif [ "$mode" = bad_limits ]; then
                cat <<EOF
{"jsonrpc":"2.0","id":$id,"result":{"rateLimits":{}}}
EOF
            else
                cat <<EOF
{"jsonrpc":"2.0","id":$id,"result":{"rateLimits":{"planType":"plus","primary":{"usedPercent":25.0,"windowDurationMins":300,"resetsAt":1234567890}}}}
EOF
            fi
            ;;
    esac
done
"#;

const AGY_SEL: &str = r#"
MODE=__MODE__
mode=$(tr -d '[:space:]' < "$MODE" 2>/dev/null || true)
if [ ! -f "$HOME/.agy/fixture-credentials" ]; then
    printf 'fixture credentials missing\n' >&2
    exit 2
fi
case "$mode" in
    success)
        cat <<'EOF'
{"status":"SUCCESS","command":{"data":{"groups":[{"name":"Gemini","buckets":[{"window":"5h","remaining_fraction":0.75,"reset_time":"2026-12-16T12:00:00Z"}]}]}}}
EOF
        ;;
    malformed)
        cat <<'EOF'
{"status":"SUCCESS"}
EOF
        ;;
    signed_out)
        cat <<EOF
{"status":"UNAUTHENTICATED Bearer __SENTINEL__"}
EOF
        exit 1
        ;;
    text_signed_out)
        printf 'not signed in __SENTINEL__\n' >&2
        exit 1
        ;;
    failed_authenticated)
        printf 'FAILED authenticated Bearer __SENTINEL__\n' >&2
        exit 1
        ;;
    failed_json)
        cat <<EOF
{"status":"FAILED authenticated Bearer __SENTINEL__"}
EOF
        ;;
esac
"#;

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn script(path: &Path, body: &str, mode: &Path) {
    let body = format!(
        "#!/bin/sh\n{}",
        body.replace("__MODE__", &shell_quote(mode.to_str().expect("mode UTF-8")))
            .replace("__SENTINEL__", SENTINEL)
    );
    fs::write(path, body).expect("write script");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod script");
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "fixture PATH providers exercise redaction, stale preservation, and classification"
)]
async fn usage_redaction_last_good_and_provider_classifications() {
    let dir = tempfile::tempdir().expect("temp");
    let root = dir.path();
    let bin = root.join("bin");
    let home = root.join("home");
    fs::create_dir_all(&bin).expect("bin");
    fs::create_dir_all(home.join(".codex")).expect("codex home");
    fs::create_dir_all(home.join(".agy")).expect("agy home");
    fs::create_dir_all(home.join(".local/share/opencode")).expect("opencode home");
    fs::write(home.join(".codex/fixture-credentials"), "fixture-codex").expect("codex cred");
    fs::write(home.join(".agy/fixture-credentials"), "fixture-agy").expect("agy cred");
    let codex_mode = root.join("codex-mode");
    let agy_mode = root.join("agy-mode");
    fs::write(&codex_mode, "success").expect("codex mode");
    fs::write(&agy_mode, "success").expect("agy mode");
    let opencode_auth = home.join(".local/share/opencode/auth.json");
    fs::write(&opencode_auth, "{not-json").expect("opencode auth");
    script(&bin.join("codex"), CODEX_SEL, &codex_mode);
    script(&bin.join("agy"), AGY_SEL, &agy_mode);
    let path_value = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let path_file = secret_file(&root.join("path"), &path_value);
    let home_file = secret_file(&root.join("home-file"), home.to_str().expect("home UTF-8"));
    let xdg_file = secret_file(
        &root.join("xdg"),
        home.join(".local/share").to_str().expect("xdg UTF-8"),
    );
    let env_config = format!(
        "{}\n{}\n{}\n",
        secret_entry("HOME", &home_file),
        secret_entry("PATH", &path_file),
        secret_entry("XDG_DATA_HOME", &xdg_file),
    );
    let mut extra = String::new();
    for harness in ["codex", "agy", "opencode"] {
        write!(
            extra,
            "[server.harnesses.{harness}]\ncommand = \"{harness}\"\nargs = []\n\
             [server.harnesses.{harness}.env]\n{env_config}\n"
        )
        .expect("format config");
    }
    let daemon = Daemon::new(&extra);
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work");
    let (server, client) = daemon.start().await;
    let mut events = client.subscribe_events().expect("events");

    let initial = refresh_event(&client, &mut events).await;
    let codex = find_usage(&initial, SubscriptionProvider::OpenAi);
    assert_eq!(codex.status, UsageStatus::Available);
    assert_eq!(codex.windows.len(), 1);
    let codex_windows = codex.windows.clone();
    let agy = find_usage(&initial, SubscriptionProvider::Antigravity);
    assert_eq!(agy.status, UsageStatus::Available);
    assert_eq!(agy.windows.len(), 1);
    let agy_windows = agy.windows.clone();
    let opencode = find_usage(&initial, SubscriptionProvider::OpenCode);
    assert!(
        matches!(&opencode.status, UsageStatus::Unavailable { message } if message.contains("OpenCode: credentials unreadable")),
        "opencode invalid credentials: {:?}",
        opencode.status
    );

    fs::write(&opencode_auth, "{}").expect("opencode empty auth");
    fs::write(&codex_mode, "rpc_error").expect("codex mode");
    fs::write(&agy_mode, "failed_authenticated").expect("agy mode");
    let failed = refresh_event(&client, &mut events).await;
    let codex = find_usage(&failed, SubscriptionProvider::OpenAi);
    assert!(
        matches!(&codex.status, UsageStatus::Stale { message } if message.contains("OpenAI: RPC -32603")),
        "codex stale: {:?}",
        codex.status
    );
    assert_eq!(codex.windows, codex_windows);
    let agy = find_usage(&failed, SubscriptionProvider::Antigravity);
    assert!(
        matches!(&agy.status, UsageStatus::Stale { message } if message.contains("Antigravity: CLI failed")),
        "agy stale: {:?}",
        agy.status
    );
    assert_eq!(agy.windows, agy_windows);
    let opencode = find_usage(&failed, SubscriptionProvider::OpenCode);
    assert!(
        matches!(&opencode.status, UsageStatus::Unsupported { message: Some(message) } if message.contains("OpenCode: credentials were not found")),
        "opencode unsupported: {:?}",
        opencode.status
    );
    let serialized = serde_json::to_string(&failed).expect("json");
    assert!(
        !serialized.contains(SENTINEL),
        "sentinel leaked: {serialized}"
    );
    let Response::WorkspaceSnapshot(snapshot) = rpc_ok(
        &client,
        Request::WorkspaceSnapshot(methods::WorkspaceSnapshot),
    )
    .await
    else {
        panic!("expected snapshot");
    };
    assert!(
        !serde_json::to_string(&snapshot)
            .expect("json")
            .contains(SENTINEL),
        "sentinel leaked in snapshot"
    );

    fs::write(&codex_mode, "missing").expect("codex mode");
    fs::write(&agy_mode, "signed_out").expect("agy mode");
    let classified = refresh(&client).await;
    let codex = find_usage(&classified, SubscriptionProvider::OpenAi);
    assert!(
        matches!(&codex.status, UsageStatus::Stale { message } if message.contains("OpenAI: unrecognized response")),
        "missing account must be an error: {:?}",
        codex.status
    );
    let agy = find_usage(&classified, SubscriptionProvider::Antigravity);
    assert!(
        matches!(&agy.status, UsageStatus::Unsupported { message: Some(message) } if message.contains("sign in with the CLI") && !message.contains(SENTINEL)),
        "signed out agy: {:?}",
        agy.status
    );

    fs::write(&agy_mode, "failed_json").expect("agy mode");
    fs::write(&codex_mode, "null").expect("codex mode");
    let classified = refresh(&client).await;
    let agy = find_usage(&classified, SubscriptionProvider::Antigravity);
    assert!(
        matches!(&agy.status, UsageStatus::Unavailable { message } if message.contains("Antigravity: unrecognized response"))
            || matches!(&agy.status, UsageStatus::Stale { .. }),
        "failed status containing authenticated must not be unsupported: {:?}",
        agy.status
    );
    assert!(!matches!(&agy.status, UsageStatus::Unsupported { .. }));
    let codex = find_usage(&classified, SubscriptionProvider::OpenAi);
    assert!(
        matches!(&codex.status, UsageStatus::Unsupported { message: Some(message) } if message.contains("is not signed in")),
        "null account: {:?}",
        codex.status
    );
    server.shutdown().await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one overlapping parent, child, and new-send workflow reads in order"
)]
async fn overlapping_child_parent_completion_and_new_send_do_not_deadlock() {
    let extra = format!(
        "{}[bots.keeper]\nharness = \"echo\"\n",
        harness_toml("echo"),
    );
    let daemon = Daemon::new(&extra);
    let (server, client) = daemon.start().await;
    let Response::WorkspaceSnapshot(snapshot) = rpc_ok(
        &client,
        Request::WorkspaceSnapshot(methods::WorkspaceSnapshot),
    )
    .await
    else {
        panic!("expected snapshot");
    };
    let home = snapshot
        .bots
        .iter()
        .find(|bot| bot.handle == "keeper")
        .expect("keeper")
        .home_thread
        .clone();
    let parent_gate = daemon.root.join("overlap-parent");
    let child_gate = daemon.root.join("overlap-child");
    let parent_prompt = format!("hold {}", parent_gate.display());
    let parent_turn = send(&client, &home, &parent_prompt).await;
    wait_for_file_async(&PathBuf::from(format!("{}.started", parent_gate.display()))).await;
    let Response::Child(child) = rpc_ok(
        &client,
        Request::AgentSpawn(methods::AgentSpawn {
            parent_id: home.clone(),
            prompt: format!("hold {}", child_gate.display()),
            title: Some("Overlap Child".to_owned()),
            env: None,
            worktree: viz_protocol::WorktreeMode::Inherit,
            harness: Some("echo".to_owned()),
            settings: ThreadSettings::default(),
            dedup_key: None,
        }),
    )
    .await
    else {
        panic!("expected child");
    };
    wait_for_file_async(&PathBuf::from(format!("{}.started", child_gate.display()))).await;

    fs::write(&parent_gate, "go").expect("release parent");
    fs::write(&child_gate, "go").expect("release child");
    let response = tokio::time::timeout(
        Duration::from_secs(20),
        client.call_raw(Request::ThreadSend(methods::ThreadSend {
            id: home.clone(),
            text: "overlap send".to_owned(),
            attachments: Vec::<AttachmentInput>::new(),
            turn_id: None,
        })),
    )
    .await
    .expect("new send did not deadlock")
    .expect("new send response");
    let Response::Send(outcome) = response else {
        panic!("expected send response: {response:?}");
    };
    let new_turn = match outcome {
        SendOutcome::Started(turn) => turn.id,
        SendOutcome::Steering { turn_id } => turn_id,
    };
    let parent_outcome = tokio::time::timeout(
        Duration::from_secs(20),
        client.call_raw(Request::ThreadWaitTurn(methods::ThreadWaitTurn {
            id: home.clone(),
            turn_id: parent_turn,
            timeout_ms: Some(20_000),
        })),
    )
    .await
    .expect("parent wait did not deadlock")
    .expect("parent wait response");
    let Response::Wait {
        outcome: parent_outcome,
    } = parent_outcome
    else {
        panic!("expected parent wait: {parent_outcome:?}");
    };
    assert!(
        matches!(
            parent_outcome,
            WaitOutcome::Completed {
                status: viz_protocol::TurnOutcome::Completed | viz_protocol::TurnOutcome::Cancelled,
                ..
            }
        ),
        "parent outcome: {parent_outcome:?}"
    );
    let child_outcome = rpc_ok(
        &client,
        Request::ThreadWait(methods::ThreadWait {
            id: child.child.thread_id,
            timeout_ms: Some(20_000),
        }),
    )
    .await;
    assert!(
        matches!(
            child_outcome,
            Response::Wait {
                outcome: WaitOutcome::Completed {
                    status: viz_protocol::TurnOutcome::Completed,
                    ..
                }
            }
        ),
        "child outcome: {child_outcome:?}"
    );
    let Response::Wait {
        outcome: new_outcome,
    } = rpc_ok(
        &client,
        Request::ThreadWaitTurn(methods::ThreadWaitTurn {
            id: home.clone(),
            turn_id: new_turn,
            timeout_ms: Some(20_000),
        }),
    )
    .await
    else {
        panic!("expected new turn wait");
    };
    assert!(
        matches!(
            new_outcome,
            WaitOutcome::Completed {
                status: viz_protocol::TurnOutcome::Completed,
                answer: Some(ref answer),
                ..
            } if answer.ends_with("overlap send")
        ),
        "new turn outcome: {new_outcome:?}"
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let entries = match rpc_ok(
            &client,
            Request::ThreadEntries(methods::ThreadEntries {
                id: home.clone(),
                cursor: EntryCursor::Latest,
                limit: Some(100),
            }),
        )
        .await
        {
            Response::Entries(page) => page.entries,
            other => panic!("expected entries: {other:?}"),
        };
        if entries.iter().any(|entry| {
            matches!(
                &entry.data,
                EntryData::Text { text } if text.contains("Overlap Child")
            )
        }) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "child wakeup never completed on the bot home"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    server.shutdown().await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one controlled settlement window exercises wait, update, and harness exit"
)]
async fn warm_pending_settlement_holds_wait_and_update_and_settles_on_exit() {
    let extra = format!(
        "{}[bots.keeper]\nharness = \"echo\"\n",
        harness_toml("echo"),
    );
    let daemon = Daemon::new(&extra);
    let (server, client) = daemon.start().await;
    let Response::WorkspaceSnapshot(snapshot) = rpc_ok(
        &client,
        Request::WorkspaceSnapshot(methods::WorkspaceSnapshot),
    )
    .await
    else {
        panic!("expected snapshot");
    };
    let home = snapshot
        .bots
        .iter()
        .find(|bot| bot.handle == "keeper")
        .expect("keeper")
        .home_thread
        .clone();
    let initial = completed_answer(&client, &home, "session-id").await;
    let session = session_id(&initial);
    let pid: u32 = session
        .strip_prefix("echo-")
        .and_then(|rest| rest.split('-').next())
        .and_then(|pid| pid.parse().ok())
        .expect("harness pid in session id");
    let home_path = daemon.state.join("bots/keeper");
    for args in [
        vec![
            "init".to_owned(),
            "--quiet".to_owned(),
            "--initial-branch=main".to_owned(),
        ],
        vec![
            "config".to_owned(),
            "user.name".to_owned(),
            "Test".to_owned(),
        ],
        vec![
            "config".to_owned(),
            "user.email".to_owned(),
            "test@example.com".to_owned(),
        ],
    ] {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(&home_path)
            .args(&args)
            .status()
            .expect("git command");
        assert!(status.success(), "git {args:?}");
    }
    let gate = daemon.root.join("settlement-gate");
    let started = daemon.root.join("settlement-started");
    let filter = daemon.root.join("settlement-filter.sh");
    fs::write(
        &filter,
        format!(
            "#!/bin/sh\ntouch {}\nwhile [ ! -f {} ]; \
             do sleep 0.01; done\ncat\n",
            started.display(),
            gate.display()
        ),
    )
    .expect("filter");
    fs::set_permissions(&filter, fs::Permissions::from_mode(0o755)).expect("chmod");
    let status = std::process::Command::new("git")
        .arg("-C")
        .arg(&home_path)
        .args(["config", "filter.stall.clean"])
        .arg(&filter)
        .status()
        .expect("git config");
    assert!(status.success());
    fs::write(home_path.join(".gitattributes"), "MEMORY.md filter=stall\n").expect("gitattributes");

    let hold = daemon.root.join("settlement-hold");
    let parent_turn = send(&client, &home, &format!("hold {}", hold.display())).await;
    wait_for_file_async(&PathBuf::from(format!("{}.started", hold.display()))).await;
    fs::write(home_path.join("MEMORY.md"), "settlement memory\n").expect("memory write");
    let steer_id = TurnId::new();
    let pending = rpc_ok(
        &client,
        Request::ThreadSend(methods::ThreadSend {
            id: home.clone(),
            text: "pending settlement".to_owned(),
            attachments: Vec::new(),
            turn_id: Some(steer_id.clone()),
        }),
    )
    .await;
    assert_eq!(
        pending,
        Response::Send(SendOutcome::Steering {
            turn_id: steer_id.clone()
        })
    );
    fs::write(&hold, "go").expect("release hold");
    let Response::Wait {
        outcome: parent_outcome,
    } = rpc_ok(
        &client,
        Request::ThreadWaitTurn(methods::ThreadWaitTurn {
            id: home.clone(),
            turn_id: parent_turn,
            timeout_ms: Some(20_000),
        }),
    )
    .await
    else {
        panic!("expected parent turn wait");
    };
    assert!(matches!(
        parent_outcome,
        WaitOutcome::Completed {
            status: viz_protocol::TurnOutcome::Completed,
            ..
        }
    ));
    wait_for_file_async(&started).await;

    let wait_client = client.clone();
    let wait_home = home.clone();
    let mut thread_wait = tokio::spawn(async move {
        wait_client
            .call_raw(Request::ThreadWait(methods::ThreadWait {
                id: wait_home,
                timeout_ms: Some(20_000),
            }))
            .await
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(150), &mut thread_wait)
            .await
            .is_err(),
        "thread.wait must stay pending while a deferred steer is settling"
    );
    let denied = rpc_err(
        &client,
        Request::ThreadUpdate(methods::ThreadUpdate {
            id: home.clone(),
            title: None,
            archived: None,
            unread: None,
            harness: Patch::Set("other".to_owned()),
            settings: None,
        }),
    )
    .await;
    assert_eq!(denied.code, ErrorCode::Conflict, "{denied}");

    let steer_client = client.clone();
    let steer_home = home.clone();
    let steer_turn = steer_id.clone();
    let steer_wait = tokio::spawn(async move {
        steer_client
            .call_raw(Request::ThreadWaitTurn(methods::ThreadWaitTurn {
                id: steer_home,
                turn_id: steer_turn,
                timeout_ms: Some(20_000),
            }))
            .await
    });
    let status = std::process::Command::new("kill")
        .arg("-9")
        .arg(pid.to_string())
        .status()
        .expect("kill harness");
    assert!(status.success());
    fs::write(&gate, "go").expect("release home commit");
    let steer_response = tokio::time::timeout(Duration::from_secs(10), steer_wait)
        .await
        .expect("pending steer waiter woke after harness exit")
        .expect("join steer waiter")
        .expect("steer wait rpc");
    assert!(
        matches!(
            &steer_response,
            Response::Wait {
                outcome: WaitOutcome::Completed {
                    status: viz_protocol::TurnOutcome::Completed,
                    answer: Some(answer),
                    ..
                }
            } if answer.ends_with("pending settlement")
        ),
        "pending steer outcome after exit: {steer_response:?}"
    );
    let wait_response = tokio::time::timeout(Duration::from_secs(10), thread_wait)
        .await
        .expect("thread waiter woke after harness exit")
        .expect("join thread waiter")
        .expect("thread wait rpc");
    assert!(
        matches!(
            wait_response,
            Response::Wait {
                outcome: WaitOutcome::Completed {
                    status: viz_protocol::TurnOutcome::Completed,
                    ..
                }
            }
        ),
        "thread waiter outcome after exit: {wait_response:?}"
    );
    server.shutdown().await;
}

fn init_stalled_home(home: &Path, gate: &Path, started: &Path, filter: &Path) {
    for args in [
        vec![
            "init".to_owned(),
            "--quiet".to_owned(),
            "--initial-branch=main".to_owned(),
        ],
        vec![
            "config".to_owned(),
            "user.name".to_owned(),
            "Test".to_owned(),
        ],
        vec![
            "config".to_owned(),
            "user.email".to_owned(),
            "test@example.com".to_owned(),
        ],
    ] {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(home)
            .args(&args)
            .status()
            .expect("git command");
        assert!(status.success(), "git {args:?}");
    }
    fs::write(
        filter,
        format!(
            "#!/bin/sh\ntouch {}\nwhile [ ! -f {} ]; \
             do sleep 0.01; done\ncat\n",
            started.display(),
            gate.display()
        ),
    )
    .expect("filter");
    fs::set_permissions(filter, fs::Permissions::from_mode(0o755)).expect("chmod");
    let status = std::process::Command::new("git")
        .arg("-C")
        .arg(home)
        .args(["config", "filter.stall.clean"])
        .arg(filter)
        .status()
        .expect("git config");
    assert!(status.success());
    fs::write(home.join(".gitattributes"), "MEMORY.md filter=stall\n").expect("gitattributes");
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one stalled commit, child completion, same-id retry, and wakeup workflow reads in order"
)]
async fn same_id_retry_after_consuming_settlement_still_starts_deferred_child_wakeup() {
    let extra = format!(
        "{}[bots.keeper]\nharness = \"echo\"\n",
        harness_toml("echo"),
    );
    let daemon = Daemon::new(&extra);
    let (server, client) = daemon.start().await;
    let Response::WorkspaceSnapshot(snapshot) = rpc_ok(
        &client,
        Request::WorkspaceSnapshot(methods::WorkspaceSnapshot),
    )
    .await
    else {
        panic!("expected snapshot");
    };
    let home = snapshot
        .bots
        .iter()
        .find(|bot| bot.handle == "keeper")
        .expect("keeper")
        .home_thread
        .clone();
    let home_path = daemon.state.join("bots/keeper");
    let gate = daemon.root.join("strand-gate");
    let started = daemon.root.join("strand-started");
    let filter = daemon.root.join("strand-filter.sh");
    init_stalled_home(&home_path, &gate, &started, &filter);

    let parent_turn = send(&client, &home, "remember blocked").await;
    let Response::Wait {
        outcome: parent_outcome,
    } = rpc_ok(
        &client,
        Request::ThreadWaitTurn(methods::ThreadWaitTurn {
            id: home.clone(),
            turn_id: parent_turn.clone(),
            timeout_ms: Some(20_000),
        }),
    )
    .await
    else {
        panic!("expected parent turn wait");
    };
    assert!(matches!(
        parent_outcome,
        WaitOutcome::Completed {
            status: viz_protocol::TurnOutcome::Completed,
            ..
        }
    ));
    wait_for_file_async(&started).await;

    let Response::Child(child) = rpc_ok(
        &client,
        Request::AgentSpawn(methods::AgentSpawn {
            parent_id: home.clone(),
            prompt: "child task".to_owned(),
            title: Some("Deferred Child".to_owned()),
            env: None,
            worktree: viz_protocol::WorktreeMode::Inherit,
            harness: Some("echo".to_owned()),
            settings: ThreadSettings::default(),
            dedup_key: None,
        }),
    )
    .await
    else {
        panic!("expected child");
    };
    let Response::Wait {
        outcome: child_outcome,
    } = rpc_ok(
        &client,
        Request::ThreadWait(methods::ThreadWait {
            id: child.child.thread_id,
            timeout_ms: Some(20_000),
        }),
    )
    .await
    else {
        panic!("expected child wait");
    };
    assert!(matches!(
        child_outcome,
        WaitOutcome::Completed {
            status: viz_protocol::TurnOutcome::Completed,
            ..
        }
    ));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if task_result_present(&client, &home).await {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "child task result was not recorded"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !wakeup_prompt_present(&client, &home).await,
        "child wakeup must wait for the stalled home commit"
    );

    let retry_client = client.clone();
    let retry_home = home.clone();
    let retry_turn = parent_turn.clone();
    let mut retry_task = tokio::spawn(async move {
        retry_client
            .call_raw(Request::ThreadSend(methods::ThreadSend {
                id: retry_home,
                text: "retry existing".to_owned(),
                attachments: Vec::new(),
                turn_id: Some(retry_turn),
            }))
            .await
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(150), &mut retry_task)
            .await
            .is_err(),
        "same-id retry must wait for the settlement barrier"
    );
    fs::write(&gate, "go").expect("release home commit");
    let retry_response = tokio::time::timeout(Duration::from_secs(10), retry_task)
        .await
        .expect("retry completed after commit")
        .expect("join retry")
        .expect("retry rpc");
    let Response::Send(SendOutcome::Started(summary)) = retry_response else {
        panic!("expected existing started turn: {retry_response:?}");
    };
    assert_eq!(summary.id, parent_turn);
    assert_eq!(summary.status, viz_protocol::TurnStatus::Completed);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let entries = match rpc_ok(
            &client,
            Request::ThreadEntries(methods::ThreadEntries {
                id: home.clone(),
                cursor: EntryCursor::Latest,
                limit: Some(100),
            }),
        )
        .await
        {
            Response::Entries(page) => page.entries,
            other => panic!("expected entries: {other:?}"),
        };
        let woke = entries.iter().any(|entry| {
            matches!(
                &entry.data,
                EntryData::Prompt { text, .. } if text.starts_with("Subagent \"Deferred Child\"")
            )
        }) && entries.iter().any(|entry| {
            matches!(
                &entry.data,
                EntryData::Text { text } if text.contains("Deferred Child")
            )
        });
        if woke {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "deferred child wakeup did not start after the same-id retry consumed settlement"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    server.shutdown().await;
}
