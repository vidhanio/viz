#![expect(
    clippy::panic,
    clippy::wildcard_enum_match_arm,
    clippy::too_many_lines,
    reason = "black-box test assertions extract expected wire variants and scenarios read in order"
)]

//! Black-box daemon coverage for bots, reminders, schedules, and home repos.

mod common;

use std::{
    fmt::Write as _,
    fs,
    os::unix::fs::PermissionsExt as _,
    path::PathBuf,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use common::{
    Daemon, call, completed_answer_from, echo_harness, entries, init_home_repo, rpc_err, rpc_ok,
    send_turn, thread_detail, wait_turn, wait_until,
};
use viz_protocol::{
    EntryData, ErrorCode, Request, Response, SendOutcome, ThreadId, ThreadSettings, Timer, TimerId,
    ToolStatus, TurnId, TurnOutcome, WaitOutcome, WorktreeMode, methods,
};

fn now_ms() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_millis(),
    )
    .expect("timestamp")
}

async fn home_thread(client: &viz_rpc::Client, handle: &str) -> ThreadId {
    match rpc_ok(
        client,
        Request::WorkspaceSnapshot(methods::WorkspaceSnapshot),
    )
    .await
    {
        Response::WorkspaceSnapshot(snapshot) => snapshot
            .bots
            .iter()
            .find(|bot| bot.handle == handle)
            .expect("configured bot")
            .home_thread
            .clone(),
        other => panic!("expected snapshot: {other:?}"),
    }
}

async fn timers(client: &viz_rpc::Client, bot: Option<&str>) -> Vec<Timer> {
    match rpc_ok(
        client,
        Request::BotReminders(methods::BotReminders {
            bot: bot.map(str::to_owned),
        }),
    )
    .await
    {
        Response::Timers { timers } => timers,
        other => panic!("expected timers: {other:?}"),
    }
}

async fn remind(client: &viz_rpc::Client, timer: &Timer) -> Timer {
    let response = rpc_ok(
        client,
        Request::BotRemind(methods::BotRemind {
            bot: timer.bot.clone(),
            due_at: timer.due_at,
            recurrence: timer.recurrence.clone(),
            prompt: timer.prompt.clone(),
            reply_to: timer.reply_to.clone(),
        }),
    )
    .await;
    let Response::Timer(created) = response else {
        panic!("expected timer: {response:?}");
    };
    created
}

#[tokio::test(flavor = "current_thread")]
async fn timers_fire_overdue_recur_skip_stale_and_cancel() {
    let extra = format!(
        "{}[bots.one]\nharness = \"echo\"\n[bots.two]\nharness = \"echo\"\n",
        echo_harness("")
    );
    let daemon = Daemon::new(&extra);
    let (server, client) = daemon.start().await;
    let one = home_thread(&client, "one").await;
    let two = home_thread(&client, "two").await;
    tokio::time::pause();
    let busy = tokio::spawn(async {
        loop {
            tokio::task::yield_now().await;
        }
    });
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    let now = now_ms();

    let overdue = remind(
        &client,
        &Timer {
            id: TimerId::new(),
            bot: "one".to_owned(),
            due_at: now - 120_000,
            recurrence: None,
            prompt: "overdue once".to_owned(),
            reply_to: None,
        },
    )
    .await;
    let stale = remind(
        &client,
        &Timer {
            id: TimerId::new(),
            bot: "one".to_owned(),
            due_at: now - 120_000,
            recurrence: Some("* * * * *".to_owned()),
            prompt: "stale recurring".to_owned(),
            reply_to: None,
        },
    )
    .await;
    let late = remind(
        &client,
        &Timer {
            id: TimerId::new(),
            bot: "two".to_owned(),
            due_at: now - 10_000,
            recurrence: Some("* * * * *".to_owned()),
            prompt: "late recurring".to_owned(),
            reply_to: None,
        },
    )
    .await;
    let cancelled = remind(
        &client,
        &Timer {
            id: TimerId::new(),
            bot: "two".to_owned(),
            due_at: now - 10_000,
            recurrence: None,
            prompt: "canceled timer".to_owned(),
            reply_to: None,
        },
    )
    .await;
    rpc_ok(
        &client,
        Request::BotCancelReminder(methods::BotCancelReminder {
            id: cancelled.id.clone(),
        }),
    )
    .await;

    tokio::time::advance(Duration::from_secs(30)).await;
    for _ in 0..2_000 {
        if entry_present(&client, &one, "overdue once").await
            && entry_present(&client, &two, "late recurring").await
        {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(entry_present(&client, &one, "overdue once").await);
    assert!(entry_present(&client, &two, "late recurring").await);
    assert!(!entry_present(&client, &one, "stale recurring").await);
    assert!(!entry_present(&client, &two, "canceled timer").await);
    let one_timers = timers(&client, Some("one")).await;
    assert_eq!(one_timers.len(), 1);
    assert_eq!(one_timers[0].id, stale.id);
    assert_eq!(one_timers[0].recurrence.as_deref(), Some("* * * * *"));
    assert!(one_timers[0].due_at > now, "{:?}", one_timers[0]);
    assert_eq!(one_timers[0].due_at % 60_000, 0);
    let two_timers = timers(&client, Some("two")).await;
    assert_eq!(two_timers.len(), 1);
    assert_eq!(two_timers[0].id, late.id);
    assert!(two_timers[0].due_at > now, "{:?}", two_timers[0]);
    assert!(
        timers(&client, None)
            .await
            .iter()
            .all(|timer| { timer.id != overdue.id && timer.id != cancelled.id })
    );

    let prompt_count = |entries: &[viz_protocol::Entry], text: &str| {
        entries
            .iter()
            .filter(|entry| matches!(&entry.data, EntryData::Prompt { text: prompt, .. } if prompt == text))
            .count()
    };
    let before_one = prompt_count(&entries(&client, &one).await, "overdue once");
    let before_two = prompt_count(&entries(&client, &two).await, "late recurring");
    tokio::time::advance(Duration::from_secs(30)).await;
    for _ in 0..2_000 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        prompt_count(&entries(&client, &one).await, "overdue once"),
        before_one
    );
    assert_eq!(
        prompt_count(&entries(&client, &two).await, "late recurring"),
        before_two
    );
    assert!(!entry_present(&client, &one, "stale recurring").await);

    rpc_ok(
        &client,
        Request::BotCancelReminder(methods::BotCancelReminder { id: late.id }),
    )
    .await;
    assert_eq!(timers(&client, Some("two")).await, Vec::new());
    busy.abort();
    server.shutdown().await;
}

async fn entry_present(client: &viz_rpc::Client, id: &ThreadId, text: &str) -> bool {
    entries(client, id).await.iter().any(
        |entry| matches!(&entry.data, EntryData::Prompt { text: prompt, .. } if prompt == text),
    )
}

#[tokio::test]
async fn bot_schedule_sync_is_idempotent_and_uncancellable() {
    let config = |prompt: &str, keep: bool| {
        let mut text = echo_harness("");
        text.push_str("[bots.keeper]\nname = \"Keeper\"\nharness = \"echo\"\n");
        if keep {
            write!(
                text,
                "[[bots.keeper.schedule]]\nname = \"every-minute\"\ncron = \"* * * * *\"\nprompt = \"{prompt}\"\n"
            )
            .expect("format schedule");
        }
        text
    };
    let daemon = Daemon::new(&config("Check in.", true));
    let before = now_ms();
    let server = daemon.start_server().await;
    let client = daemon.connect().await;
    let snapshot = match rpc_ok(
        &client,
        Request::WorkspaceSnapshot(methods::WorkspaceSnapshot),
    )
    .await
    {
        Response::WorkspaceSnapshot(snapshot) => snapshot,
        other => panic!("expected snapshot: {other:?}"),
    };
    let keeper = snapshot
        .bots
        .iter()
        .find(|bot| bot.handle == "keeper")
        .expect("keeper bot")
        .home_thread
        .clone();
    let home_threads: Vec<_> = snapshot
        .threads
        .iter()
        .filter(|thread| thread.bot.as_deref() == Some("keeper"))
        .collect();
    assert_eq!(home_threads.len(), 1);
    assert_eq!(home_threads[0].title, "Keeper");
    assert_eq!(home_threads[0].harness.as_deref(), Some("echo"));
    assert!(home_threads[0].cwd.ends_with("bots/keeper"));
    let now = now_ms();
    let listed = timers(&client, None).await;
    assert_eq!(listed.len(), 1);
    let schedule = &listed[0];
    assert_eq!(schedule.bot, "keeper");
    assert_eq!(schedule.recurrence.as_deref(), Some("* * * * *"));
    assert_eq!(schedule.prompt, "Check in.");
    assert_eq!(schedule.reply_to, None);
    assert!(schedule.due_at > before && schedule.due_at <= now + 60_000);
    let schedule_id = schedule.id.clone();
    let error = rpc_err(
        &client,
        Request::BotCancelReminder(methods::BotCancelReminder {
            id: schedule_id.clone(),
        }),
    )
    .await;
    assert_eq!(error.code, ErrorCode::InvalidInput);
    assert!(
        error.message.contains("config-managed schedules"),
        "{error}"
    );
    server.shutdown().await;

    daemon.write_config(&config("Check in again.", true));
    let server = daemon.start_server().await;
    let client = daemon.connect().await;
    let listed = timers(&client, Some("keeper")).await;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, schedule_id);
    assert_eq!(listed[0].prompt, "Check in again.");
    let snapshot = match rpc_ok(
        &client,
        Request::WorkspaceSnapshot(methods::WorkspaceSnapshot),
    )
    .await
    {
        Response::WorkspaceSnapshot(snapshot) => snapshot,
        other => panic!("expected snapshot: {other:?}"),
    };
    assert_eq!(
        snapshot
            .threads
            .iter()
            .filter(|thread| thread.bot.as_deref() == Some("keeper"))
            .count(),
        1,
        "restart must reuse the bot home thread"
    );
    assert_eq!(
        snapshot
            .bots
            .iter()
            .find(|bot| bot.handle == "keeper")
            .expect("keeper")
            .home_thread,
        keeper
    );
    let dynamic = remind(
        &client,
        &Timer {
            id: TimerId::new(),
            bot: "keeper".to_owned(),
            due_at: now_ms() + 1_000_000,
            recurrence: Some("0 * * * *".to_owned()),
            prompt: "Dynamic".to_owned(),
            reply_to: None,
        },
    )
    .await;
    server.shutdown().await;

    daemon.write_config(&config("", false));
    let server = daemon.start_server().await;
    let client = daemon.connect().await;
    let listed = timers(&client, None).await;
    assert_eq!(listed, vec![dynamic]);
    server.shutdown().await;
}

#[tokio::test]
async fn reminder_validation_and_timer_listing() {
    let extra = format!(
        "{}[bots.keeper]\nharness = \"echo\"\n[bots.other]\nharness = \"echo\"\n",
        echo_harness("")
    );
    let daemon = Daemon::new(&extra);
    let (server, client) = daemon.start().await;
    let bad = [
        Request::BotRemind(methods::BotRemind {
            bot: "missing".to_owned(),
            due_at: now_ms() + 1000,
            recurrence: None,
            prompt: "x".to_owned(),
            reply_to: None,
        }),
        Request::BotRemind(methods::BotRemind {
            bot: "keeper".to_owned(),
            due_at: now_ms() + 1000,
            recurrence: Some("0 0 * * * *".to_owned()),
            prompt: "x".to_owned(),
            reply_to: None,
        }),
        Request::BotRemind(methods::BotRemind {
            bot: "keeper".to_owned(),
            due_at: now_ms() + 1000,
            recurrence: Some("not cron".to_owned()),
            prompt: "x".to_owned(),
            reply_to: None,
        }),
        Request::BotRemind(methods::BotRemind {
            bot: "keeper".to_owned(),
            due_at: now_ms() + 1000,
            recurrence: None,
            prompt: "x".to_owned(),
            reply_to: Some("0".to_owned()),
        }),
        Request::BotRemind(methods::BotRemind {
            bot: "keeper".to_owned(),
            due_at: now_ms() + 1000,
            recurrence: None,
            prompt: "x".to_owned(),
            reply_to: Some("not-a-channel".to_owned()),
        }),
    ];
    for request in bad {
        let error = rpc_err(&client, request).await;
        assert_eq!(error.code, ErrorCode::InvalidInput);
    }
    let base = now_ms();
    let first = remind(
        &client,
        &Timer {
            id: TimerId::new(),
            bot: "keeper".to_owned(),
            due_at: base + 3_000,
            recurrence: Some("*/5 * * * *".to_owned()),
            prompt: "later".to_owned(),
            reply_to: Some("123456789012345678".to_owned()),
        },
    )
    .await;
    let second = remind(
        &client,
        &Timer {
            id: TimerId::new(),
            bot: "keeper".to_owned(),
            due_at: base + 1_000,
            recurrence: None,
            prompt: "soon".to_owned(),
            reply_to: None,
        },
    )
    .await;
    let other = remind(
        &client,
        &Timer {
            id: TimerId::new(),
            bot: "other".to_owned(),
            due_at: base + 2_000,
            recurrence: None,
            prompt: "other".to_owned(),
            reply_to: None,
        },
    )
    .await;
    let all = timers(&client, None).await;
    assert_eq!(
        all.iter().map(|timer| timer.id.clone()).collect::<Vec<_>>(),
        vec![second.id.clone(), other.id, first.id.clone()]
    );
    let keeper = timers(&client, Some("keeper")).await;
    assert_eq!(
        keeper
            .iter()
            .map(|timer| timer.id.clone())
            .collect::<Vec<_>>(),
        vec![second.id.clone(), first.id]
    );
    assert_eq!(keeper[1].reply_to.as_deref(), Some("123456789012345678"));
    rpc_ok(
        &client,
        Request::BotCancelReminder(methods::BotCancelReminder {
            id: second.id.clone(),
        }),
    )
    .await;
    let missing = rpc_err(
        &client,
        Request::BotCancelReminder(methods::BotCancelReminder { id: TimerId::new() }),
    )
    .await;
    assert_eq!(missing.code, ErrorCode::NotFound);
    server.shutdown().await;
}

#[tokio::test]
async fn bot_config_validation_rejects_bad_schedules() {
    let bad_configs = [
        format!(
            "{}[bots.keeper]\n[[bots.keeper.schedule]]\nname = \"bad\"\ncron = \"0 0 * * * *\"\nprompt = \"Never.\"\n",
            echo_harness("")
        ),
        format!(
            "{}[bots.keeper]\n[[bots.keeper.schedule]]\nname = \"same\"\ncron = \"* * * * *\"\nprompt = \"One.\"\n[[bots.keeper.schedule]]\nname = \"same\"\ncron = \"*/2 * * * *\"\nprompt = \"Two.\"\n",
            echo_harness("")
        ),
        format!(
            "{}[bots.keeper]\n[[bots.keeper.schedule]]\nname = \"empty\"\ncron = \"* * * * *\"\nprompt = \"   \"\n",
            echo_harness("")
        ),
    ];
    for config in bad_configs {
        let daemon = Daemon::new(&config);
        assert!(
            viz_server::Server::start(Some(&daemon.config))
                .await
                .is_err(),
            "bad schedule config must fail startup: {config}"
        );
    }
}

#[tokio::test]
async fn home_commit_ordering_clean_homes_and_failure() {
    let extra = format!(
        "{}[bots.keeper]\nharness = \"echo\"\n[bots.clean]\nharness = \"echo\"\n",
        echo_harness("")
    );
    let daemon = Daemon::new(&extra);
    let (server, client) = daemon.start().await;
    let keeper = home_thread(&client, "keeper").await;
    let clean = home_thread(&client, "clean").await;
    let keeper_home = daemon.state.join("bots/keeper");
    let clean_home = daemon.state.join("bots/clean");
    init_home_repo(&keeper_home);
    init_home_repo(&clean_home);
    fs::write(clean_home.join("SOUL.md"), "Initial.\n").expect("soul");
    let _ = common::git(&clean_home, &["add", "SOUL.md"]);
    let _ = common::git(&clean_home, &["commit", "--quiet", "-m", "Initial"]);

    let first = send_turn(&client, &keeper, "remember one", Vec::new()).await;
    await_completion(&client, &keeper, &first.id).await;
    wait_until(Duration::from_secs(10), || {
        let home = keeper_home.clone();
        let expected = format!("Best-effort bot home snapshot after turn {}", first.id);
        async move { commit_exists(&home, &expected) }
    })
    .await;
    let second = send_turn(&client, &keeper, "remember two", Vec::new()).await;
    await_completion(&client, &keeper, &second.id).await;
    wait_until(Duration::from_secs(10), || {
        let home = keeper_home.clone();
        let expected = format!("Best-effort bot home snapshot after turn {}", second.id);
        async move { commit_exists(&home, &expected) }
    })
    .await;
    let log = common::git(&keeper_home, &["log", "--format=%H%x00%s"]);
    let entries: Vec<(String, String)> = log
        .lines()
        .filter_map(|line| line.split_once('\0'))
        .map(|(hash, subject)| (hash.to_owned(), subject.to_owned()))
        .collect();
    let first_commit = entries
        .iter()
        .find(|(_, subject)| {
            subject == &format!("Best-effort bot home snapshot after turn {}", first.id)
        })
        .expect("first home commit");
    let second_commit = entries
        .iter()
        .find(|(_, subject)| {
            subject == &format!("Best-effort bot home snapshot after turn {}", second.id)
        })
        .expect("second home commit");
    let first_memory = common::git(
        &keeper_home,
        &["show", &format!("{}:MEMORY.md", first_commit.0)],
    );
    let second_memory = common::git(
        &keeper_home,
        &["show", &format!("{}:MEMORY.md", second_commit.0)],
    );
    assert!(first_memory.contains("one") && !first_memory.contains("two"));
    assert!(second_memory.contains("one") && second_memory.contains("two"));
    assert!(
        entries.iter().position(|(_, subject)| {
            subject == &format!("Best-effort bot home snapshot after turn {}", second.id)
        }) < entries.iter().position(|(_, subject)| {
            subject == &format!("Best-effort bot home snapshot after turn {}", first.id)
        }),
        "second commit must be newer than first"
    );

    let clean_turn = send_turn(&client, &clean, "NO_REPLY", Vec::new()).await;
    await_completion(&client, &clean, &clean_turn.id).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let clean_log = common::git(&clean_home, &["log", "--format=%s"]);
    assert_eq!(clean_log.trim(), "Initial", "clean home must not commit");

    let failed_commit = daemon.root.join("failed-commit");
    let fail_hook = keeper_home.join(".git/hooks/prepare-commit-msg");
    fs::write(
        &fail_hook,
        format!("#!/bin/sh\ntouch '{}'\nexit 1\n", failed_commit.display()),
    )
    .expect("write failing hook");
    fs::set_permissions(&fail_hook, fs::Permissions::from_mode(0o755)).expect("chmod hook");
    let blocked = send_turn(&client, &keeper, "remember blocked", Vec::new()).await;
    await_completion(&client, &keeper, &blocked.id).await;
    wait_until(Duration::from_secs(10), || {
        let marker = PathBuf::from(&failed_commit);
        async move { marker.exists() }
    })
    .await;
    let detail = thread_detail(&client, &keeper).await;
    assert_eq!(detail.summary.status, viz_protocol::ThreadStatus::Idle);
    assert!(
        !commit_exists(
            &keeper_home,
            &format!("Best-effort bot home snapshot after turn {}", blocked.id)
        ),
        "blocked turn is not committed when its commit attempt fails"
    );
    fs::remove_file(&fail_hook).expect("remove failing hook");
    let recovered = send_turn(&client, &keeper, "remember recovered", Vec::new()).await;
    await_completion(&client, &keeper, &recovered.id).await;
    wait_until(Duration::from_secs(10), || {
        let home = keeper_home.clone();
        let expected = format!("Best-effort bot home snapshot after turn {}", recovered.id);
        async move { commit_exists(&home, &expected) }
    })
    .await;
    let recovered_commit = common::git(&keeper_home, &["rev-parse", "HEAD"]);
    let memory = common::git(
        &keeper_home,
        &["show", &format!("{}:MEMORY.md", recovered_commit.trim())],
    );
    assert!(
        memory.contains("blocked") && memory.contains("recovered"),
        "{memory}"
    );
    server.shutdown().await;
}

async fn await_completion(client: &viz_rpc::Client, thread: &ThreadId, turn: &TurnId) {
    let outcome = wait_turn(client, thread, turn, 20_000).await;
    assert!(
        matches!(
            outcome,
            WaitOutcome::Completed {
                status: TurnOutcome::Completed,
                ..
            }
        ),
        "turn failed: {outcome:?}"
    );
}

fn commit_exists(home: &std::path::Path, expected: &str) -> bool {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(home)
        .args(["log", "--format=%s"])
        .output()
        .expect("run git log");
    output.status.success()
        && String::from_utf8_lossy(&output.stdout)
            .lines()
            .any(|line| line == expected)
}

#[tokio::test]
async fn bot_settings_reach_the_home_thread() {
    let extra = format!(
        "{}[bots.keeper]\nharness = \"echo\"\n[bots.keeper.settings]\nmodel = \"deep\"\nthinking = \"low\"\n",
        echo_harness("")
    );
    let daemon = Daemon::new(&extra);
    let (server, client) = daemon.start().await;
    let home = home_thread(&client, "keeper").await;
    let detail = thread_detail(&client, &home).await;
    assert_eq!(detail.summary.settings.model.as_deref(), Some("deep"));
    assert_eq!(detail.summary.settings.thinking.as_deref(), Some("low"));
    let turn = send_turn(&client, &home, "settings", Vec::new()).await;
    let answer = completed_answer_from(wait_turn(&client, &home, &turn.id, 20_000).await);
    assert!(
        answer.ends_with("mode=full-access model=deep thinking=low"),
        "{answer}"
    );
    server.shutdown().await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one busy-parent child completion workflow reads in order"
)]
async fn child_finish_while_parent_busy_defers_wakeup_without_steering() {
    let extra = format!("{}[bots.keeper]\nharness = \"echo\"\n", echo_harness(""));
    let daemon = Daemon::new(&extra);
    let (server, client) = daemon.start().await;
    let home = home_thread(&client, "keeper").await;
    let gate = daemon.root.join("busy-child-tool");
    let gate_text = gate.display().to_string();
    let first = send_turn(
        &client,
        &home,
        &format!("steer-tool {gate_text}"),
        Vec::new(),
    )
    .await;
    wait_until(Duration::from_secs(10), || {
        let client = client.clone();
        let home = home.clone();
        async move {
            entries(&client, &home).await.iter().any(|entry| {
                matches!(
                    &entry.data,
                    EntryData::Tool(call)
                        if call.title == "Steer tool" && call.status == ToolStatus::Running
                )
            })
        }
    })
    .await;

    let steer_id = TurnId::new();
    let steering = call(
        &client,
        methods::ThreadSend {
            id: home.clone(),
            text: "pending steer while busy".to_owned(),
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

    let Response::Child(child) = rpc_ok(
        &client,
        Request::AgentSpawn(methods::AgentSpawn {
            parent_id: home.clone(),
            prompt: "child task".to_owned(),
            title: Some("Busy Child".to_owned()),
            env: None,
            worktree: WorktreeMode::Inherit,
            harness: Some("echo".to_owned()),
            settings: ThreadSettings::default(),
            dedup_key: None,
        }),
    )
    .await
    else {
        panic!("expected child response");
    };
    let Response::Wait { outcome } = rpc_ok(
        &client,
        Request::ThreadWait(methods::ThreadWait {
            id: child.child.thread_id.clone(),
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
                status: TurnOutcome::Completed,
                ..
            }
        ),
        "child turn outcome: {outcome:?}"
    );
    wait_until(Duration::from_secs(10), || {
        let client = client.clone();
        let home = home.clone();
        async move {
            entries(&client, &home)
                .await
                .iter()
                .any(|entry| matches!(&entry.data, EntryData::TaskResult { .. }))
        }
    })
    .await;

    let detail = thread_detail(&client, &home).await;
    assert_eq!(
        detail.running_turn.expect("active parent turn").id,
        first.id,
        "child completion must not replace or steer the active turn"
    );
    assert!(
        !std::path::Path::new(&format!("{gate_text}.early_cancel")).exists(),
        "child completion must not cancel the open tool"
    );
    let before_release = entries(&client, &home).await;
    assert!(before_release.iter().any(|entry| matches!(
        &entry.data,
        EntryData::Tool(call) if call.title == "Steer tool" && call.status == ToolStatus::Running
    )));
    assert!(before_release.iter().all(|entry| !matches!(
        &entry.data,
        EntryData::Prompt { text, .. }
            if text == "pending steer while busy" || text.contains("Busy Child")
    )));

    fs::write(&gate, "go").expect("release parent tool");
    let active_outcome = wait_turn(&client, &home, &first.id, 20_000).await;
    assert!(
        matches!(
            active_outcome,
            WaitOutcome::Completed {
                status: TurnOutcome::Cancelled,
                ..
            }
        ),
        "active turn cancels after its tool completes: {active_outcome:?}"
    );
    let steered = completed_answer_from(wait_turn(&client, &home, &steer_id, 20_000).await);
    assert_eq!(
        steered, "echo: pending steer while busy",
        "the pending user steer runs before the coalesced child wakeup"
    );
    wait_until(Duration::from_secs(20), || {
        let client = client.clone();
        let home = home.clone();
        async move {
            entries(&client, &home).await.iter().any(|entry| {
                matches!(&entry.data, EntryData::Text { text } if text.contains("Busy Child"))
            })
        }
    })
    .await;
    let final_entries = entries(&client, &home).await;
    assert_eq!(
        final_entries
            .iter()
            .filter(|entry| matches!(&entry.data, EntryData::TaskResult { .. }))
            .count(),
        1,
        "one coalesced child completion entry"
    );
    let wakeup = final_entries
        .iter()
        .find_map(|entry| match &entry.data {
            EntryData::Prompt { text, .. } if text.contains("Busy Child") => Some(text),
            _ => None,
        })
        .expect("coalesced child wakeup prompt");
    assert!(
        wakeup.starts_with("Subagent \"Busy Child\" finished (completed):"),
        "{wakeup}"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn unavailable_new_bot_home_is_created_and_first_turn_validates_settings() {
    let extra = format!(
        "{}[server.harnesses.missing]\nname = \"Missing fixture\"\n\
         command = \"/nonexistent/viz-missing-bot-harness\"\n\n\
         [bots.ghost]\nharness = \"missing\"\n",
        echo_harness("")
    );
    let daemon = Daemon::new(&extra);
    let (server, client) = daemon.start().await;
    let snapshot = match rpc_ok(
        &client,
        Request::WorkspaceSnapshot(methods::WorkspaceSnapshot),
    )
    .await
    {
        Response::WorkspaceSnapshot(snapshot) => snapshot,
        other => panic!("expected snapshot: {other:?}"),
    };
    let bot = snapshot
        .bots
        .iter()
        .find(|bot| bot.handle == "ghost")
        .expect("configured bot is always admitted");
    let home_thread = &bot.home_thread;
    assert!(
        snapshot
            .threads
            .iter()
            .any(|thread| thread.id == *home_thread && thread.bot.as_deref() == Some("ghost")),
        "bot home thread row was created synchronously"
    );
    let home_dir = daemon.state.join("bots/ghost");
    assert!(
        home_dir.is_dir(),
        "bot home directory was created at {}",
        home_dir.display()
    );
    let error = rpc_err(
        &client,
        Request::ThreadSend(methods::ThreadSend {
            id: home_thread.clone(),
            text: "hello".to_owned(),
            attachments: Vec::new(),
            turn_id: None,
        }),
    )
    .await;
    assert_eq!(error.code, ErrorCode::Unavailable, "{error}");
    assert!(error.message.contains("missing"), "{error}");
    server.shutdown().await;
}

#[tokio::test]
async fn unknown_bot_harness_fails_startup_without_creating_home() {
    let extra = format!("{}[bots.typo]\nharness = \"ehco\"\n", echo_harness(""));
    let daemon = Daemon::new(&extra);
    let error = tokio::time::timeout(
        Duration::from_secs(3),
        viz_server::Server::start(Some(&daemon.config)),
    )
    .await
    .expect("unknown bot harness fails startup promptly")
    .expect_err("unknown bot harness must fail startup");
    let message = error.to_string();
    assert!(
        message.contains("typo") && message.contains("ehco"),
        "{message}"
    );
    assert!(
        !daemon.state.join("bots/typo").exists(),
        "no bot home directory is created for an unknown harness"
    );
    let database = daemon.state.join("test/viz.sqlite");
    let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", database.display()))
        .await
        .expect("open database");
    #[expect(
        clippy::disallowed_methods,
        reason = "black-box test verifies an unknown bot harness creates no persisted home row"
    )]
    let count: i64 = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM threads WHERE bot = ?")
        .bind("typo")
        .fetch_one(&pool)
        .await
        .expect("count bot home threads");
    pool.close().await;
    assert_eq!(count, 0, "no stuck bot home thread row is persisted");
}

#[tokio::test]
async fn existing_bot_home_is_kept_when_declaration_is_unavailable() {
    let initial = format!("{}[bots.keeper]\nharness = \"echo\"\n", echo_harness(""));
    let daemon = Daemon::new(&initial);
    let (server, client) = daemon.start().await;
    let keeper = home_thread(&client, "keeper").await;
    server.shutdown().await;

    daemon.write_config(&format!(
        "{}[server.harnesses.missing]\nname = \"Missing fixture\"\n\
         command = \"/nonexistent/viz-missing-bot-harness\"\n\n\
         [bots.keeper]\nharness = \"missing\"\n",
        echo_harness("")
    ));
    let (server, client) = daemon.start().await;
    assert_eq!(
        home_thread(&client, "keeper").await,
        keeper,
        "existing bot home is kept without validating creation-only declaration defaults"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn steered_child_failure_notifies_parent_with_failed_task_result() {
    let daemon = Daemon::new(&echo_harness(""));
    let needs_auth = common::secret_file(&daemon.root.join("child-needs-auth.secret"), "0");
    let env = format!(
        "[server.harnesses.echo.env]\n{}",
        common::harness_env(&[("VIZ_MOCK_ACP_NEEDS_AUTH", &needs_auth)])
    );
    daemon.write_config(&format!(
        "{}[bots.keeper]\nharness = \"echo\"\n{}",
        echo_harness(""),
        env
    ));
    let (server, client) = daemon.start().await;
    let home = home_thread(&client, "keeper").await;
    let gate = daemon.root.join("child-steer-failure-gate");
    let gate_text = gate.display().to_string();
    let Response::Child(child) = rpc_ok(
        &client,
        Request::AgentSpawn(methods::AgentSpawn {
            parent_id: home.clone(),
            prompt: format!("steer-tool {gate_text}"),
            title: Some("Steered Child".to_owned()),
            env: None,
            worktree: WorktreeMode::Inherit,
            harness: Some("echo".to_owned()),
            settings: ThreadSettings::default(),
            dedup_key: None,
        }),
    )
    .await
    else {
        panic!("expected child");
    };
    let child_id = child.child.thread_id;
    wait_until(Duration::from_secs(10), || {
        let client = client.clone();
        let child_id = child_id.clone();
        async move {
            entries(&client, &child_id).await.iter().any(|entry| {
                matches!(
                    &entry.data,
                    EntryData::Tool(call)
                        if call.title == "Steer tool" && call.status == ToolStatus::Running
                )
            })
        }
    })
    .await;

    let steer_id = TurnId::new();
    let steering = call(
        &client,
        methods::ThreadSend {
            id: child_id.clone(),
            text: "pending child steer".to_owned(),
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
    fs::write(&gate, "go").expect("release child tool");
    let steer_outcome = wait_turn(&client, &child_id, &steer_id, 20_000).await;
    assert!(
        matches!(
            &steer_outcome,
            WaitOutcome::Discarded { error: Some(message) }
                if message.contains("authentication")
        ),
        "pending child steer failure preserves its error: {steer_outcome:?}"
    );

    wait_until(Duration::from_secs(10), || {
        let client = client.clone();
        let home = home.clone();
        async move {
            entries(&client, &home)
                .await
                .iter()
                .any(|entry| matches!(&entry.data, EntryData::TaskResult { .. }))
        }
    })
    .await;
    let parent_entries = entries(&client, &home).await;
    let result = parent_entries
        .iter()
        .find_map(|entry| match &entry.data {
            EntryData::TaskResult {
                title,
                status,
                summary,
                ..
            } => Some((title.clone(), *status, summary.clone())),
            _ => None,
        })
        .expect("parent records the failed child result");
    assert_eq!(result.0, "Steered Child");
    assert_eq!(result.1, TurnOutcome::Failed);
    assert!(
        result.2.contains("authentication"),
        "failed steer summary reaches the parent: {}",
        result.2
    );
    server.shutdown().await;
}
