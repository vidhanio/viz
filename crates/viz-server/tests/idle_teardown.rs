#![expect(
    clippy::panic,
    clippy::too_many_lines,
    reason = "black-box test assertions extract expected wire variants and scenarios read in order"
)]

//! Black-box idle LRU, idle timeout, immediate idle release, and tracked ACP
//! process-group teardown coverage.

mod common;

use std::{
    fmt::Write as _,
    fs,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    time::Duration,
};

use common::{
    Daemon, call, completed_answer, echo_harness, init_home_repo, launch, rpc_ok, secret_file,
    send_turn, thread_detail, wait_for_file, wait_turn,
};
use tokio::sync::broadcast;
use viz_protocol::{
    Event, HarnessOption, HarnessPresence, Patch, Request, Response, SlashCommand, ThreadEvent,
    ThreadId, ThreadSettings, methods,
};
use viz_rpc::Client;

const PATIENCE: Duration = Duration::from_secs(20);

fn harness_toml(id: &str, idle_timeout_secs: Option<u64>) -> String {
    let mut harness = viz_testkit::mock_acp_harness(id, "Fixture", &[]);
    harness.config.idle_timeout_secs = idle_timeout_secs;
    harness.to_toml().expect("serialize harness")
}

async fn launch_harness(client: &Client, cwd: &Path, harness: &str) -> ThreadId {
    call(
        client,
        methods::ThreadLaunch {
            cwd: cwd.to_string_lossy().into_owned(),
            parent: None,
            thread_id: None,
            turn_id: None,
            title: Some("Idle".to_owned()),
            worktree_branch: None,
            harness: Some(harness.to_owned()),
            settings: ThreadSettings::default(),
            prompt: None,
            attachments: Vec::new(),
        },
    )
    .await
    .summary
    .id
}

async fn wait_for_presence(client: &Client, id: &ThreadId, want: HarnessPresence) {
    let deadline = tokio::time::Instant::now() + PATIENCE;
    loop {
        if thread_detail(client, id).await.presence == want {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "thread {id} did not reach {want:?}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn subscribe_thread(client: &Client, id: &ThreadId) {
    call(client, methods::ThreadSubscribe { id: id.clone() }).await;
}

async fn wait_live_presence(
    events: &mut broadcast::Receiver<Event>,
    id: &ThreadId,
    want: HarnessPresence,
) -> (Option<Vec<HarnessOption>>, Option<Vec<SlashCommand>>) {
    tokio::time::timeout(PATIENCE, async {
        loop {
            let event = events.recv().await.expect("event stream open");
            if let Event::Thread {
                thread_id,
                change:
                    ThreadEvent::Live {
                        presence,
                        available_options,
                        commands,
                        ..
                    },
                ..
            } = event
                && &thread_id == id
                && presence == want
            {
                return (available_options, commands);
            }
        }
    })
    .await
    .expect("live presence event before timeout")
}

async fn run_turn(client: &Client, id: &ThreadId, text: &str) -> String {
    completed_answer(client, id, text).await
}

#[tokio::test]
async fn idle_lru_evicts_oldest_and_refreshes_on_use() {
    let daemon = Daemon::new_with_limits(&echo_harness(""), None, Some(2));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work dir");
    let (server, client) = daemon.start().await;

    let first = launch(&client, &work).await;
    let second = launch(&client, &work).await;
    run_turn(&client, &first, "one").await;
    run_turn(&client, &second, "two").await;
    wait_for_presence(&client, &first, HarnessPresence::Ready).await;
    wait_for_presence(&client, &second, HarnessPresence::Ready).await;

    let mut events = client.subscribe_events().expect("events");
    subscribe_thread(&client, &first).await;
    let third = launch(&client, &work).await;
    run_turn(&client, &third, "three").await;
    let (options, commands) =
        wait_live_presence(&mut events, &first, HarnessPresence::Closed).await;
    assert_eq!(options, Some(Vec::new()));
    assert_eq!(commands, Some(Vec::new()));
    assert_eq!(
        thread_detail(&client, &first).await.presence,
        HarnessPresence::Closed
    );
    assert_eq!(
        thread_detail(&client, &second).await.presence,
        HarnessPresence::Ready
    );
    assert_eq!(
        thread_detail(&client, &third).await.presence,
        HarnessPresence::Ready
    );

    subscribe_thread(&client, &third).await;
    run_turn(&client, &second, "two again").await;
    wait_for_presence(&client, &second, HarnessPresence::Ready).await;
    let fourth = launch(&client, &work).await;
    run_turn(&client, &fourth, "four").await;
    wait_live_presence(&mut events, &third, HarnessPresence::Closed).await;
    assert_eq!(
        thread_detail(&client, &third).await.presence,
        HarnessPresence::Closed
    );
    assert_eq!(
        thread_detail(&client, &second).await.presence,
        HarnessPresence::Ready
    );
    assert_eq!(
        thread_detail(&client, &fourth).await.presence,
        HarnessPresence::Ready
    );
    server.shutdown().await;
}

#[tokio::test]
async fn max_idle_zero_closes_harness_on_idle() {
    let daemon = Daemon::new_with_limits(&echo_harness(""), Some(300), Some(0));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work dir");
    let (server, client) = daemon.start().await;
    let thread = launch(&client, &work).await;
    let mut events = client.subscribe_events().expect("events");
    subscribe_thread(&client, &thread).await;

    run_turn(&client, &thread, "hello").await;
    let (options, commands) =
        wait_live_presence(&mut events, &thread, HarnessPresence::Closed).await;
    assert_eq!(options, Some(Vec::new()));
    assert_eq!(commands, Some(Vec::new()));
    let detail = thread_detail(&client, &thread).await;
    assert_eq!(detail.presence, HarnessPresence::Closed);
    assert_eq!(detail.available_options.len(), 0);
    assert_eq!(detail.commands.len(), 0);
    server.shutdown().await;
}

#[tokio::test]
async fn per_harness_idle_timeout_overrides_server_default() {
    let extra = format!(
        "{}{}{}",
        harness_toml("fast", Some(1)),
        harness_toml("slow", Some(60)),
        harness_toml("zero", Some(0))
    );
    let daemon = Daemon::new_with_limits(&extra, Some(1), Some(4));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work dir");
    let (server, client) = daemon.start().await;
    let slow = launch_harness(&client, &work, "slow").await;
    let fast = launch_harness(&client, &work, "fast").await;
    let zero = launch_harness(&client, &work, "zero").await;
    let mut events = client.subscribe_events().expect("events");
    subscribe_thread(&client, &fast).await;
    subscribe_thread(&client, &zero).await;

    run_turn(&client, &slow, "slow").await;
    wait_for_presence(&client, &slow, HarnessPresence::Ready).await;
    run_turn(&client, &fast, "fast").await;
    let fast_idle_start = tokio::time::Instant::now();
    wait_live_presence(&mut events, &fast, HarnessPresence::Closed).await;
    let elapsed = fast_idle_start.elapsed();
    assert!(
        elapsed >= Duration::from_millis(800) && elapsed < Duration::from_secs(5),
        "fast harness closed after {elapsed:?}"
    );
    assert_eq!(
        thread_detail(&client, &slow).await.presence,
        HarnessPresence::Ready
    );

    run_turn(&client, &zero, "zero").await;
    let _ = tokio::time::timeout(
        Duration::from_millis(800),
        wait_live_presence(&mut events, &zero, HarnessPresence::Closed),
    )
    .await
    .expect("Some(0) closes immediately on idle");
    let detail = thread_detail(&client, &zero).await;
    assert_eq!(detail.presence, HarnessPresence::Closed);
    assert_eq!(detail.available_options.len(), 0);
    assert_eq!(detail.commands.len(), 0);
    assert_eq!(
        thread_detail(&client, &slow).await.presence,
        HarnessPresence::Ready
    );
    server.shutdown().await;
}

#[tokio::test]
async fn idle_stop_and_archive_release_warm_harness_immediately() {
    let daemon = Daemon::new(&echo_harness(""));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work dir");
    let (server, client) = daemon.start().await;
    let thread = launch(&client, &work).await;
    let mut events = client.subscribe_events().expect("events");
    subscribe_thread(&client, &thread).await;

    run_turn(&client, &thread, "commands").await;
    let detail = thread_detail(&client, &thread).await;
    assert_eq!(detail.presence, HarnessPresence::Ready);
    assert_ne!(detail.available_options.len(), 0);
    assert_ne!(detail.commands.len(), 0);

    rpc_ok(
        &client,
        Request::ThreadStop(methods::ThreadStop { id: thread.clone() }),
    )
    .await;
    let (options, commands) =
        wait_live_presence(&mut events, &thread, HarnessPresence::Closed).await;
    assert_eq!(options, Some(Vec::new()));
    assert_eq!(commands, Some(Vec::new()));
    let detail = thread_detail(&client, &thread).await;
    assert_eq!(detail.presence, HarnessPresence::Closed);
    assert_eq!(detail.available_options.len(), 0);
    assert_eq!(detail.commands.len(), 0);

    run_turn(&client, &thread, "commands").await;
    let detail = thread_detail(&client, &thread).await;
    assert_eq!(detail.presence, HarnessPresence::Ready);
    assert_ne!(detail.available_options.len(), 0);
    assert_ne!(detail.commands.len(), 0);
    rpc_ok(
        &client,
        Request::ThreadUpdate(methods::ThreadUpdate {
            id: thread.clone(),
            title: None,
            archived: Some(true),
            unread: None,
            harness: Patch::Unchanged,
            settings: None,
        }),
    )
    .await;
    let (options, commands) =
        wait_live_presence(&mut events, &thread, HarnessPresence::Closed).await;
    assert_eq!(options, Some(Vec::new()));
    assert_eq!(commands, Some(Vec::new()));
    let detail = thread_detail(&client, &thread).await;
    assert!(detail.summary.archived);
    assert_eq!(detail.presence, HarnessPresence::Closed);
    assert_eq!(detail.available_options.len(), 0);
    assert_eq!(detail.commands.len(), 0);
    server.shutdown().await;
}

#[tokio::test]
async fn archiving_busy_thread_closes_warm_harness_when_turn_ends() {
    let daemon = Daemon::new(&echo_harness(""));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work dir");
    let (server, client) = daemon.start().await;
    let thread = launch(&client, &work).await;
    let mut events = client.subscribe_events().expect("events");
    subscribe_thread(&client, &thread).await;
    let gate = daemon.root.join("archive-hold");
    let turn = send_turn(
        &client,
        &thread,
        &format!("hold {}", gate.display()),
        Vec::new(),
    )
    .await;
    wait_for_file(
        &PathBuf::from(format!("{}.started", gate.display())),
        Duration::from_secs(10),
    )
    .await;

    rpc_ok(
        &client,
        Request::ThreadUpdate(methods::ThreadUpdate {
            id: thread.clone(),
            title: None,
            archived: Some(true),
            unread: None,
            harness: Patch::Unchanged,
            settings: None,
        }),
    )
    .await;
    assert!(thread_detail(&client, &thread).await.summary.archived);
    fs::write(&gate, "go").expect("release held turn");
    let _answer =
        common::completed_answer_from(wait_turn(&client, &thread, &turn.id, 20_000).await);

    let (options, commands) =
        wait_live_presence(&mut events, &thread, HarnessPresence::Closed).await;
    assert_eq!(options, Some(Vec::new()));
    assert_eq!(commands, Some(Vec::new()));
    let detail = thread_detail(&client, &thread).await;
    assert!(detail.summary.archived);
    assert_eq!(detail.presence, HarnessPresence::Closed);
    assert_eq!(detail.available_options.len(), 0);
    assert_eq!(detail.commands.len(), 0);
    server.shutdown().await;
}

async fn bot_home_thread(client: &Client, handle: &str) -> ThreadId {
    let Response::WorkspaceSnapshot(snapshot) = rpc_ok(
        client,
        Request::WorkspaceSnapshot(methods::WorkspaceSnapshot),
    )
    .await
    else {
        panic!("expected workspace snapshot");
    };
    snapshot
        .bots
        .into_iter()
        .find(|bot| bot.handle == handle)
        .expect("configured bot")
        .home_thread
}

struct StalledBotHome {
    commit_gate: PathBuf,
    commit_started: PathBuf,
}

fn setup_stalled_bot_home(daemon: &Daemon, home_path: &Path) -> StalledBotHome {
    init_home_repo(home_path);
    let commit_gate = daemon.root.join("commit-gate");
    let commit_started = daemon.root.join("commit-started");
    let filter = daemon.root.join("stall-filter.sh");
    fs::write(
        &filter,
        format!(
            "#!/bin/sh\ntouch '{}'\nwhile [ ! -f '{}' ]; do sleep 0.01; done\ncat\n",
            commit_started.display(),
            commit_gate.display()
        ),
    )
    .expect("write filter");
    fs::set_permissions(&filter, fs::Permissions::from_mode(0o755)).expect("chmod filter");
    common::git(
        home_path,
        &[
            "config",
            "filter.stall.clean",
            filter.to_str().expect("filter path UTF-8"),
        ],
    );
    fs::write(home_path.join(".gitattributes"), "MEMORY.md filter=stall\n")
        .expect("write gitattributes");
    StalledBotHome {
        commit_gate,
        commit_started,
    }
}

#[tokio::test]
async fn stalled_bot_settlement_defers_idle_registration_and_eviction() {
    let extra = format!("{}[bots.keeper]\nharness = \"echo\"\n", echo_harness(""));
    let daemon = Daemon::new_with_limits(&extra, None, Some(2));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work dir");
    let (server, client) = daemon.start().await;
    let home = bot_home_thread(&client, "keeper").await;
    let home_path = daemon.state.join("bots/keeper");
    let stalled = setup_stalled_bot_home(&daemon, &home_path);

    let first = launch(&client, &work).await;
    let second = launch(&client, &work).await;
    run_turn(&client, &first, "first").await;
    run_turn(&client, &second, "second").await;
    wait_for_presence(&client, &first, HarnessPresence::Ready).await;
    wait_for_presence(&client, &second, HarnessPresence::Ready).await;

    let bot_turn = send_turn(&client, &home, "remember blocked", Vec::new()).await;
    let _ = common::completed_answer_from(wait_turn(&client, &home, &bot_turn.id, 20_000).await);
    wait_for_file(&stalled.commit_started, Duration::from_secs(10)).await;
    let _ = thread_detail(&client, &home).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        thread_detail(&client, &first).await.presence,
        HarnessPresence::Ready,
        "stalled settlement must not evict another warm harness"
    );
    assert_eq!(
        thread_detail(&client, &second).await.presence,
        HarnessPresence::Ready,
        "stalled settlement must not evict another warm harness"
    );

    let mut events = client.subscribe_events().expect("events");
    subscribe_thread(&client, &first).await;
    fs::write(&stalled.commit_gate, "go").expect("release home commit");
    wait_live_presence(&mut events, &first, HarnessPresence::Closed).await;
    assert_eq!(
        thread_detail(&client, &second).await.presence,
        HarnessPresence::Ready
    );
    assert_eq!(
        thread_detail(&client, &home).await.presence,
        HarnessPresence::Ready
    );
    server.shutdown().await;
}

fn session_id_from_answer(answer: &str) -> &str {
    answer
        .split_once("session=")
        .expect("session id in answer")
        .1
}

#[tokio::test]
async fn stalled_settlement_releases_zero_retention_harness_and_reopens_fresh_session() {
    let extra = format!("{}[bots.keeper]\nharness = \"echo\"\n", echo_harness(""));
    let daemon = Daemon::new_with_limits(&extra, None, Some(0));
    let (server, client) = daemon.start().await;
    let home = bot_home_thread(&client, "keeper").await;
    let home_path = daemon.state.join("bots/keeper");
    let stalled = setup_stalled_bot_home(&daemon, &home_path);
    fs::write(home_path.join("MEMORY.md"), "pending change\n").expect("write memory");
    let mut events = client.subscribe_events().expect("events");
    subscribe_thread(&client, &home).await;

    let first_turn = send_turn(&client, &home, "session-id", Vec::new()).await;
    let first_answer =
        common::completed_answer_from(wait_turn(&client, &home, &first_turn.id, 20_000).await);
    let first_session = session_id_from_answer(&first_answer).to_owned();
    wait_for_file(&stalled.commit_started, Duration::from_secs(10)).await;
    let _ = thread_detail(&client, &home).await;
    assert!(!stalled.commit_gate.exists(), "settlement is still stalled");
    let _ = tokio::time::timeout(
        Duration::from_secs(2),
        wait_live_presence(&mut events, &home, HarnessPresence::Closed),
    )
    .await
    .expect("zero-retention harness closes before stalled settlement finishes");
    assert_eq!(
        thread_detail(&client, &home).await.presence,
        HarnessPresence::Closed
    );
    assert!(!stalled.commit_gate.exists(), "settlement is still stalled");

    fs::write(&stalled.commit_gate, "go").expect("release home commit");
    let second_turn = send_turn(&client, &home, "session-id", Vec::new()).await;
    let second_answer =
        common::completed_answer_from(wait_turn(&client, &home, &second_turn.id, 20_000).await);
    let second_session = session_id_from_answer(&second_answer);
    assert_ne!(
        second_session, first_session,
        "subsequent send must open a fresh harness session"
    );
    server.shutdown().await;
}

fn reported_pids(answer: &str) -> Vec<u32> {
    answer
        .trim_start_matches("echo: pids ")
        .split(' ')
        .map(|pid| pid.parse().expect("fixture reports pids"))
        .collect()
}

fn process_alive(pid: u32) -> bool {
    fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| !stat.contains(") Z "))
}

fn assert_reaped(pid: u32) {
    let raw = i32::try_from(pid).expect("pid fits i32");
    let pid = rustix::process::Pid::from_raw(raw).expect("nonzero pid");
    let result = rustix::process::test_kill_process(pid);
    assert!(
        matches!(result, Err(rustix::io::Errno::SRCH)),
        "process {raw} still exists after shutdown: {result:?}"
    );
}

async fn wait_process_exited(pid: u32) {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
    while process_alive(pid) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "SIGTERM-ignoring warm harness descendant {pid} survived shutdown"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn harness_with_env(id: &str, env: &[(&str, &Path)]) -> String {
    let mut text = viz_testkit::mock_acp_harness(id, "Fixture", &[])
        .to_toml()
        .expect("serialize harness");
    write!(
        text,
        "[server.harnesses.{id}.env]\n{}\n",
        common::harness_env(env)
    )
    .expect("write harness env");
    text
}

#[tokio::test]
async fn shutdown_awaits_tracked_process_group_teardown_and_reaping() {
    let fixture = tempfile::tempdir().expect("fixture temp dir");
    let warm_pid_path = fixture.path().join("warm.pid");
    let busy_pid_path = fixture.path().join("busy.pid");
    let opening_pid_path = fixture.path().join("opening.pid");
    let warm_secret = secret_file(
        &fixture.path().join("warm-pid.secret"),
        warm_pid_path.to_str().expect("pid path UTF-8"),
    );
    let busy_secret = secret_file(
        &fixture.path().join("busy-pid.secret"),
        busy_pid_path.to_str().expect("pid path UTF-8"),
    );
    let opening_secret = secret_file(
        &fixture.path().join("opening-pid.secret"),
        opening_pid_path.to_str().expect("pid path UTF-8"),
    );
    let ignore_secret = secret_file(&fixture.path().join("ignore-sigterm.secret"), "1");
    let open_gate = fixture.path().join("open-gate");
    let open_gate_secret = secret_file(
        &fixture.path().join("open-gate.secret"),
        open_gate.to_str().expect("open gate path UTF-8"),
    );
    let extra = format!(
        "{}{}{}",
        harness_with_env(
            "warm",
            &[
                ("VIZ_MOCK_ACP_PID_FILE", &warm_secret),
                ("VIZ_MOCK_ACP_IGNORE_SIGTERM", &ignore_secret),
            ]
        ),
        harness_with_env("busy", &[("VIZ_MOCK_ACP_PID_FILE", &busy_secret)]),
        harness_with_env(
            "opening",
            &[
                ("VIZ_MOCK_ACP_PID_FILE", &opening_secret),
                ("VIZ_MOCK_ACP_CRASH_ON_OPEN", &open_gate_secret),
            ]
        )
    );
    let daemon = Daemon::new(&extra);
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work dir");
    let (server, client) = daemon.start().await;

    let warm = launch_harness(&client, &work, "warm").await;
    let stall_gate = fixture.path().join("warm-stall");
    let turn = send_turn(
        &client,
        &warm,
        &format!("stall {}", stall_gate.display()),
        Vec::new(),
    )
    .await;
    let answer = common::completed_answer_from(wait_turn(&client, &warm, &turn.id, 20_000).await);
    wait_for_file(
        &PathBuf::from(format!("{}.stalled", stall_gate.display())),
        Duration::from_secs(10),
    )
    .await;
    let pids = reported_pids(&answer);
    assert_eq!(pids.len(), 2, "{answer}");
    let warm_pid: u32 = fs::read_to_string(&warm_pid_path)
        .expect("warm pid file")
        .trim()
        .parse()
        .expect("warm pid");
    assert_eq!(warm_pid, pids[0]);
    assert!(
        process_alive(warm_pid),
        "SIGTERM-ignoring warm harness stays alive while idle"
    );

    let busy = launch_harness(&client, &work, "busy").await;
    let gate = fixture.path().join("busy-gate");
    let _busy_turn = send_turn(
        &client,
        &busy,
        &format!("stubborn {}", gate.display()),
        Vec::new(),
    )
    .await;
    wait_for_file(
        &PathBuf::from(format!("{}.started", gate.display())),
        Duration::from_secs(10),
    )
    .await;
    let busy_pid: u32 = fs::read_to_string(&busy_pid_path)
        .expect("busy pid file")
        .trim()
        .parse()
        .expect("busy pid");
    assert!(process_alive(busy_pid), "running harness stays alive");

    let opening = launch_harness(&client, &work, "opening").await;
    let _opening_turn = send_turn(&client, &opening, "open-session", Vec::new()).await;
    wait_for_file(
        &PathBuf::from(format!("{}.started", open_gate.display())),
        Duration::from_secs(10),
    )
    .await;
    let opening_pid: u32 = fs::read_to_string(&opening_pid_path)
        .expect("opening pid file")
        .trim()
        .parse()
        .expect("opening pid");
    assert!(process_alive(opening_pid), "opening harness stays alive");

    let shutdown_started = tokio::time::Instant::now();
    server.shutdown().await;
    let elapsed = shutdown_started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(800),
        "shutdown must await SIGTERM grace before SIGKILL escalation: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(4),
        "shutdown exceeded its teardown bound: {elapsed:?}"
    );

    assert_reaped(warm_pid);
    assert_reaped(busy_pid);
    assert_reaped(opening_pid);
    wait_process_exited(pids[1]).await;
}
