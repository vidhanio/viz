//! Daemon-backed runtime workflows for startup, launch, send, stop, drafts,
//! questions, and subscriptions.
#![expect(
    clippy::panic,
    clippy::wildcard_enum_match_arm,
    clippy::assert_is_empty,
    clippy::too_many_lines,
    reason = "integration tests assert against known fixtures"
)]

mod support;

use std::{fs, os::unix::fs::PermissionsExt as _, path::Path, time::Duration};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEventKind};
use support::{ProxyMethod, ProxySpec, TestDaemon, TuiHarness, gate};
use tokio::time::{sleep, timeout};
use viz_client::protocol::ThreadId;
use viz_tui::TuiError;

fn prompt_texts(response: viz_client::protocol::Response) -> Vec<String> {
    match response {
        viz_client::protocol::Response::Entries { entries, .. } => entries
            .into_iter()
            .filter_map(|entry| match entry.data {
                viz_client::protocol::EntryData::Prompt { text, .. } => Some(text),
                _ => None,
            })
            .collect(),
        other => panic!("unexpected entries response: {other:?}"),
    }
}

async fn thread_prompts(daemon: &TestDaemon, id: &ThreadId) -> Vec<String> {
    let response = daemon
        .client
        .request(viz_client::protocol::Request::ThreadEntries {
            id: id.clone(),
            cursor: viz_client::protocol::EntryCursor::Latest,
            limit: Some(100),
        })
        .await
        .expect("thread entries");
    prompt_texts(response)
}

async fn wait_draft(path: &Path, expected: &str) {
    timeout(Duration::from_secs(10), async {
        loop {
            if fs::read_to_string(path).ok().as_deref() == Some(expected) {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "timed out waiting for draft {} to equal {expected:?}",
            path.display()
        )
    });
}

async fn wait_file(path: &Path) {
    timeout(Duration::from_secs(10), async {
        while !path.exists() {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {}", path.display()));
}

async fn wait_history_page(daemon: &TestDaemon, id: &ThreadId) {
    timeout(Duration::from_secs(10), async {
        loop {
            let response = daemon
                .client
                .request(viz_client::protocol::Request::ThreadEntries {
                    id: id.clone(),
                    cursor: viz_client::protocol::EntryCursor::Latest,
                    limit: Some(200),
                })
                .await
                .expect("entries");
            if let viz_client::protocol::Response::Entries {
                entries, has_more, ..
            } = response
                && entries.len() == 200
                && has_more
            {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("history page");
}

async fn run_older_anchor_case(use_pageup: bool) -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let id = daemon
        .launch(&daemon.work.clone(), "History", Some("entries 230 10"))
        .await;
    daemon
        .wait_thread(&id, "history complete", |detail| {
            detail.running_turn.is_none() && detail.queued_turns.is_empty()
        })
        .await;
    wait_history_page(&daemon, &id).await;
    let (entries_tx, entries_rx) = gate();
    let spec = ProxySpec {
        entries_gate: Some(entries_rx),
        ..ProxySpec::default()
    };
    let mut app = TuiHarness::new(daemon, Some(id), None, 80, 24, Some(spec)).await;
    app.wait_text("entry 229").await;
    app.key(KeyCode::Tab);
    app.key(KeyCode::Tab);
    app.key(KeyCode::Char('g'));
    let before = app
        .wait_frame(|frame| {
            !frame.raw.contains("entry 229")
                && frame.raw.lines().any(|line| line.contains("· entry "))
        })
        .await;
    let top_line = before
        .raw
        .lines()
        .find(|line| line.contains("· entry "))
        .expect("first visible entry")
        .to_owned();
    let needle: String = top_line
        .rsplit("· ")
        .next()
        .expect("entry title")
        .trim()
        .to_owned();
    let before_row = before
        .raw
        .lines()
        .position(|line| line == top_line)
        .expect("entry row");
    app.wheel(40, 10, false);
    app.wait_frame(|frame| {
        frame.raw.lines().nth(before_row).map(str::to_owned) != Some(top_line.clone())
    })
    .await;
    if use_pageup {
        app.key(KeyCode::PageUp);
    } else {
        app.wheel(40, 10, true);
    }
    app.wait_proxy(ProxyMethod::Entries).await;
    app.wait_frame(|frame| frame.text.contains("loading older"))
        .await;
    for _ in 0..3 {
        app.wheel(40, 10, true);
    }
    for _ in 0..2 {
        app.key(KeyCode::Char('g'));
    }
    app.wait_quiet().await;
    entries_tx.send(true).expect("release older page");
    let after = app
        .wait_frame(|frame| {
            !frame.text.contains("loading older")
                && frame.raw.lines().position(|line| line.contains(&needle)) == Some(before_row)
        })
        .await;
    assert_eq!(
        after.raw.lines().position(|line| line.contains(&needle)),
        Some(before_row)
    );
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_prompt_launches_new_thread_with_existing_workspace() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let existing = daemon
        .launch(&daemon.work.clone(), "Existing", Some("old prompt"))
        .await;
    daemon
        .wait_thread(&existing, "existing turn complete", |detail| {
            detail.running_turn.is_none() && detail.queued_turns.is_empty()
        })
        .await;
    let mut app =
        TuiHarness::new(daemon, None, Some("fresh prompt".to_owned()), 80, 24, None).await;
    app.wait_text("echo: fresh prompt").await;
    assert_eq!(app.daemon.wait_thread_count(2).await.len(), 2);
    let existing_prompts = thread_prompts(&app.daemon, &existing).await;
    assert_eq!(existing_prompts, vec!["old prompt".to_owned()]);
    assert!(app.snapshot().contains("fresh prompt"));
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_workspace_submit_launches_new_thread() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let mut app = TuiHarness::new(daemon, None, None, 80, 24, None).await;
    app.wait_frame(|frame| {
        frame.text.contains("viz · test") && frame.text.contains("No threads yet")
    })
    .await;
    app.type_text("from empty");
    app.key(KeyCode::Enter);
    app.wait_text("echo: from empty").await;
    assert_eq!(app.daemon.wait_thread_count(1).await.len(), 1);
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn busy_submission_queues_behind_running_turn() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let gate_path = daemon.root().join("release-turn");
    let prompt = format!("hold {}", gate_path.display());
    let id = daemon
        .launch(&daemon.work.clone(), "Busy", Some(&prompt))
        .await;
    wait_file(&gate_path.with_extension("started")).await;
    daemon
        .wait_thread(&id, "running turn", |detail| detail.running_turn.is_some())
        .await;
    let mut app = TuiHarness::new(daemon, Some(id.clone()), None, 80, 24, None).await;
    app.wait_text("hold ").await;
    app.type_text("queued prompt");
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| frame.text.contains("queued for next turn"))
        .await;
    let detail = app.daemon.thread(&id).await;
    assert!(
        detail
            .queued_turns
            .iter()
            .any(|turn| turn.prompt.text == "queued prompt"),
        "second prompt should be queued: {detail:?}"
    );
    fs::write(&gate_path, "go").expect("release first turn");
    app.wait_text("echo: queued prompt").await;
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_running_turn_via_slash_and_ctrl_c() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let id = daemon
        .launch(&daemon.work.clone(), "Stoppable", Some("wait-cancel"))
        .await;
    daemon
        .wait_thread(&id, "running turn", |detail| detail.running_turn.is_some())
        .await;
    let mut app = TuiHarness::new(daemon, Some(id.clone()), None, 80, 24, None).await;
    app.wait_text("waiting").await;
    app.type_text("/stop ");
    app.key(KeyCode::Enter);
    app.wait_text("stopping turn").await;
    app.daemon
        .wait_thread(&id, "stopped turn", |detail| detail.running_turn.is_none())
        .await;
    app.wait_frame(|frame| frame.raw.contains("Type a message"))
        .await;

    let other = app
        .daemon
        .launch(&app.daemon.work.clone(), "Ctrl-C", Some("wait-cancel"))
        .await;
    app.wait_frame(|frame| frame.text.contains("Ctrl-C")).await;
    app.click_sidebar_row("Ctrl-C");
    app.wait_text("Ctrl-C · working").await;
    app.key_mod(KeyCode::Char('c'), KeyModifiers::CONTROL);
    app.daemon
        .wait_thread(&other, "ctrl-c stopped turn", |detail| {
            detail.running_turn.is_none()
        })
        .await;
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_command_creates_thread_with_selected_cwd() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let work = daemon.work.clone();
    let id = daemon.launch(&work, "Alpha", None).await;
    let mut app = TuiHarness::new(daemon, Some(id.clone()), None, 80, 24, None).await;
    app.wait_text("Alpha · idle").await;
    app.type_text("/new fresh start");
    app.key(KeyCode::Enter);
    app.wait_text("echo: fresh start").await;
    let threads = app.daemon.wait_thread_count(2).await;
    let details: Vec<_> = threads.into_iter().map(|summary| summary.id).collect();
    let created = details
        .iter()
        .find(|candidate| **candidate != id)
        .expect("new thread id");
    let detail = app.daemon.thread(created).await;
    assert_eq!(detail.summary.cwd, work.to_string_lossy());
    assert_eq!(detail.summary.harness.as_deref(), Some("echo"));
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn draft_edits_during_pending_launch_are_preserved() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let (gate_tx, gate_rx) = gate();
    let spec = ProxySpec {
        launch_gate: Some(gate_rx),
        ..ProxySpec::default()
    };
    let mut app = TuiHarness::new(daemon, None, None, 80, 24, Some(spec)).await;
    app.wait_frame(|frame| {
        frame.text.contains("viz · test") && frame.text.contains("No threads yet")
    })
    .await;
    app.type_text("first");
    app.key(KeyCode::Enter);
    app.wait_proxy(ProxyMethod::Launch).await;
    app.type_text(" plus");
    app.wait_frame(|frame| frame.raw.contains("first plus"))
        .await;
    gate_tx.send(true).expect("release launch");
    app.wait_text("echo: first").await;
    app.wait_frame(|frame| frame.raw.contains("first plus"))
        .await;
    let threads = app.daemon.wait_thread_count(1).await;
    let thread = threads[0].id.clone();
    let draft = app.daemon.drafts().join(format!("{thread}.md"));
    let text = fs::read_to_string(&draft).expect("draft persisted");
    assert_eq!(text, "first plus");
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_draft_switch_preserves_current_thread_and_edit() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let work = daemon.work.clone();
    let alpha = daemon.launch(&work, "Alpha", None).await;
    let _beta = daemon.launch(&work, "Beta", None).await;
    let mut app = TuiHarness::new(daemon, Some(alpha.clone()), None, 80, 24, None).await;
    app.wait_text("Alpha · idle").await;
    let drafts = app.daemon.drafts();
    fs::create_dir_all(&drafts).expect("drafts directory");
    fs::set_permissions(&drafts, fs::Permissions::from_mode(0o500)).expect("read-only drafts");
    app.type_text("keep me");
    app.wait_frame(|frame| frame.raw.contains("keep me")).await;
    app.click_sidebar_row("Beta");
    app.wait_text("draft:").await;
    let frame = app.last.as_ref().expect("frame");
    assert!(
        frame.raw.contains("keep me"),
        "composer preserved:\n{}",
        frame.raw
    );
    assert!(
        frame.raw.contains("Alpha"),
        "selection restored:\n{}",
        frame.raw
    );
    fs::set_permissions(&drafts, fs::Permissions::from_mode(0o700)).expect("restore drafts");
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_detach_flush_preserves_edit() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let id = daemon.launch(&daemon.work.clone(), "Detach", None).await;
    let drafts = daemon.drafts();
    let mut app = TuiHarness::new(daemon, Some(id.clone()), None, 80, 24, None).await;
    app.wait_text("Detach · idle").await;
    fs::create_dir_all(&drafts).expect("drafts directory");
    fs::set_permissions(&drafts, fs::Permissions::from_mode(0o500)).expect("read-only drafts");
    app.type_text("unsaved");
    app.wait_frame(|frame| frame.raw.contains("unsaved")).await;
    let response = app
        .daemon
        .client
        .request(viz_client::protocol::Request::ThreadDelete { id: id.clone() })
        .await
        .expect("delete thread");
    assert!(matches!(
        response,
        viz_client::protocol::Response::ThreadDeleted(_)
    ));
    sleep(Duration::from_millis(200)).await;
    app.wait_quiet().await;
    let frame = app.last.as_ref().expect("frame");
    assert!(
        frame.raw.contains("unsaved"),
        "edit preserved:\n{}",
        frame.raw
    );
    fs::set_permissions(&drafts, fs::Permissions::from_mode(0o700)).expect("restore drafts");
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delayed_new_completion_keeps_origin_identity() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let work = daemon.work.clone();
    let alpha = daemon.launch(&work, "Alpha", None).await;
    let beta = daemon.launch(&work, "Beta", None).await;
    let (gate_tx, gate_rx) = gate();
    let spec = ProxySpec {
        launch_gate: Some(gate_rx),
        ..ProxySpec::default()
    };
    let mut app = TuiHarness::new(daemon, Some(alpha.clone()), None, 80, 24, Some(spec)).await;
    app.wait_text("Alpha · idle").await;
    app.type_text("/new behind");
    app.key(KeyCode::Enter);
    app.wait_proxy(ProxyMethod::Launch).await;
    app.click_sidebar_row("Beta");
    app.wait_text("Beta · idle").await;
    app.focus_composer();
    app.type_text("/new behind");
    app.wait_frame(|frame| frame.raw.contains("/new behind"))
        .await;
    gate_tx.send(true).expect("release launch");
    app.wait_text("started").await;
    app.wait_quiet().await;
    let frame = app.last.as_ref().expect("frame");
    assert!(
        frame.text.contains("Beta · idle"),
        "stayed on Beta:\n{}",
        frame.raw
    );
    assert!(
        frame.raw.contains("/new behind"),
        "composer preserved:\n{}",
        frame.raw
    );
    assert_eq!(app.daemon.wait_thread_count(3).await.len(), 3);
    let _ = beta;
    app.click_sidebar_row("Alpha");
    app.wait_text("Alpha · idle").await;
    let frame = app.last.as_ref().expect("frame");
    assert!(
        !frame.raw.contains("/new behind"),
        "completed command leaked into origin draft:\n{}",
        frame.raw
    );
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delayed_stop_completion_keeps_origin_identity() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let work = daemon.work.clone();
    let alpha = daemon.launch(&work, "Alpha", Some("wait-cancel")).await;
    let _beta = daemon.launch(&work, "Beta", None).await;
    daemon
        .wait_thread(&alpha, "alpha running", |detail| {
            detail.running_turn.is_some()
        })
        .await;
    let (gate_tx, gate_rx) = gate();
    let spec = ProxySpec {
        stop_gate: Some(gate_rx),
        ..ProxySpec::default()
    };
    let mut app = TuiHarness::new(daemon, Some(alpha.clone()), None, 80, 24, Some(spec)).await;
    app.wait_text("waiting").await;
    app.type_text("/stop ");
    app.key(KeyCode::Enter);
    app.wait_proxy(ProxyMethod::Stop).await;
    app.click_sidebar_row("Beta");
    app.wait_text("Beta · idle").await;
    app.focus_composer();
    app.type_text("/stop");
    app.wait_frame(|frame| frame.raw.contains("/stop")).await;
    gate_tx.send(true).expect("release stop");
    app.wait_text("stopping turn").await;
    app.wait_quiet().await;
    let frame = app.last.as_ref().expect("frame");
    assert!(
        frame.text.contains("Beta · idle"),
        "stayed on Beta:\n{}",
        frame.raw
    );
    assert!(
        frame.raw.contains("/stop"),
        "composer preserved:\n{}",
        frame.raw
    );
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn permission_enter_requires_explicit_selection_and_plain_modifiers() -> Result<(), TuiError>
{
    let daemon = TestDaemon::start(&[]).await;
    let id = daemon
        .launch(
            &daemon.work.clone(),
            "Permission",
            Some("approve-all-kinds"),
        )
        .await;
    daemon
        .wait_thread(&id, "pending permission", |detail| {
            detail.pending_question.is_some()
        })
        .await;
    let mut app = TuiHarness::new(daemon, Some(id.clone()), None, 80, 24, None).await;
    app.wait_frame(|frame| frame.text.contains("permission") && frame.text.contains("Allow once"))
        .await;
    app.key(KeyCode::Enter);
    sleep(Duration::from_millis(150)).await;
    app.wait_quiet().await;
    assert!(app.daemon.thread(&id).await.pending_question.is_some());
    app.key(KeyCode::Down);
    app.key_mod(KeyCode::Enter, KeyModifiers::CONTROL);
    sleep(Duration::from_millis(150)).await;
    app.wait_quiet().await;
    assert!(app.daemon.thread(&id).await.pending_question.is_some());
    app.key(KeyCode::Char('3'));
    app.wait_text("outcome=reject-once").await;
    assert!(app.daemon.thread(&id).await.pending_question.is_none());
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_answer_keeps_form_values_and_validation_is_visible() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let id = daemon
        .launch(&daemon.work.clone(), "Question", Some("ask"))
        .await;
    daemon
        .wait_thread(&id, "pending question", |detail| {
            detail.pending_question.is_some()
        })
        .await;
    let spec = ProxySpec {
        answer_failures: 1,
        ..ProxySpec::default()
    };
    let mut app = TuiHarness::new(daemon, Some(id.clone()), None, 80, 24, Some(spec)).await;
    app.wait_frame(|frame| frame.text.contains("Which color?") && frame.text.contains("Color"))
        .await;
    app.key(KeyCode::Enter);
    app.wait_text("Color is required").await;
    app.type_text("blue");
    app.wait_frame(|frame| frame.raw.contains("blue")).await;
    app.key(KeyCode::Enter);
    app.wait_text("answer:").await;
    let frame = app.last.as_ref().expect("frame");
    assert!(
        frame.raw.contains("blue"),
        "form value preserved:\n{}",
        frame.raw
    );
    assert!(app.daemon.thread(&id).await.pending_question.is_some());
    app.key(KeyCode::Enter);
    app.wait_text("color blue").await;
    app.wait_frame(|frame| !frame.text.contains("Which color?"))
        .await;
    assert!(app.daemon.thread(&id).await.pending_question.is_none());
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invisible_permission_dialog_accepts_nothing() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let id = daemon
        .launch(&daemon.work.clone(), "Tiny", Some("approve-choices"))
        .await;
    daemon
        .wait_thread(&id, "pending permission", |detail| {
            detail.pending_question.is_some()
        })
        .await;
    let mut app = TuiHarness::new(daemon, Some(id.clone()), None, 6, 3, None).await;
    sleep(Duration::from_millis(200)).await;
    app.wait_quiet().await;
    app.key(KeyCode::Char('y'));
    app.key(KeyCode::Char('1'));
    app.key(KeyCode::Enter);
    sleep(Duration::from_millis(200)).await;
    app.wait_quiet().await;
    assert!(app.daemon.thread(&id).await.pending_question.is_some());
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscription_failure_does_not_retry_until_explicit_selection() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let id = daemon.launch(&daemon.work.clone(), "Alpha", None).await;
    let spec = ProxySpec {
        subscribe_failures: 1,
        ..ProxySpec::default()
    };
    let mut app = TuiHarness::new(daemon, Some(id), None, 80, 24, Some(spec)).await;
    app.wait_proxy(ProxyMethod::Subscribe).await;
    app.wait_text("open thread:").await;
    assert!(
        timeout(
            Duration::from_millis(300),
            app.wait_proxy(ProxyMethod::Subscribe)
        )
        .await
        .is_err(),
        "subscription failure must not retry on state feedback"
    );
    app.click_sidebar_row("Alpha");
    app.wait_proxy(ProxyMethod::Subscribe).await;
    app.wait_text("Alpha · idle").await;
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn responsive_input_during_delayed_open() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let id = daemon.launch(&daemon.work.clone(), "Alpha", None).await;
    let (gate_tx, gate_rx) = gate();
    let spec = ProxySpec {
        subscribe_gate: Some(gate_rx),
        ..ProxySpec::default()
    };
    let mut app = TuiHarness::new(daemon, Some(id), None, 80, 24, Some(spec)).await;
    app.wait_proxy(ProxyMethod::Subscribe).await;
    app.type_text("typed while opening");
    app.wait_frame(|frame| frame.raw.contains("typed while opening"))
        .await;
    gate_tx.send(true).expect("release subscribe");
    app.wait_text("Alpha · idle").await;
    app.wait_frame(|frame| {
        frame.raw.contains("typed while opening") && frame.text.contains("Alpha · idle")
    })
    .await;
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transcript_entry_selection_click_and_jk() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let id = daemon
        .launch(&daemon.work.clone(), "Entries", Some("hello"))
        .await;
    daemon
        .wait_thread(&id, "echo", |detail| {
            detail.running_turn.is_none() && detail.queued_turns.is_empty()
        })
        .await;
    let mut app = TuiHarness::new(daemon, Some(id), None, 80, 24, None).await;
    app.wait_text("echo: hello").await;
    let before = app.last.as_ref().expect("frame");
    let canvas = before.bgs[15][30];
    app.click_row("echo: hello");
    let frame = app
        .wait_frame(|frame| {
            let row = frame
                .raw
                .lines()
                .position(|line| line.contains("echo: hello"))
                .expect("echo row");
            frame.bgs[row][30] != frame.bgs[15][30]
        })
        .await;
    assert_ne!(
        frame.bgs[frame
            .raw
            .lines()
            .position(|line| line.contains("echo: hello"))
            .unwrap()][30],
        canvas
    );
    app.key(KeyCode::Char('k'));
    app.wait_frame(|frame| {
        let row = frame
            .raw
            .lines()
            .position(|line| line.contains("hello") && !line.contains("echo:"))
            .expect("prompt row");
        frame.bgs[row][30] != frame.bgs[15][30]
    })
    .await;
    app.key(KeyCode::Char('j'));
    app.wait_frame(|frame| {
        let row = frame
            .raw
            .lines()
            .position(|line| line.contains("echo: hello"))
            .expect("echo row");
        frame.bgs[row][30] != frame.bgs[15][30]
    })
    .await;
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_thread_prompt_targets_only_that_thread() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let work = daemon.work.clone();
    let alpha = daemon.launch(&work, "Alpha", None).await;
    let beta = daemon.launch(&work, "Beta", None).await;
    let mut app = TuiHarness::new(
        daemon,
        Some(alpha.clone()),
        Some("explicit draft".to_owned()),
        80,
        24,
        None,
    )
    .await;
    app.wait_frame(|frame| {
        frame.text.contains("Alpha · idle") && frame.raw.contains("explicit draft")
    })
    .await;
    assert!(thread_prompts(&app.daemon, &alpha).await.is_empty());
    assert!(thread_prompts(&app.daemon, &beta).await.is_empty());
    let alpha_draft = app.daemon.drafts().join(format!("{alpha}.md"));
    assert_eq!(
        fs::read_to_string(alpha_draft).expect("alpha draft"),
        "explicit draft"
    );
    assert!(!app.daemon.drafts().join(format!("{beta}.md")).exists());
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_missing_thread_does_not_fall_back() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let _existing = daemon.launch(&daemon.work.clone(), "Existing", None).await;
    let missing = ThreadId::new();
    let mut app = TuiHarness::new(daemon, Some(missing), None, 80, 24, None).await;
    app.wait_text("thread not found").await;
    app.wait_quiet().await;
    let frame = app.last.as_ref().expect("frame");
    assert!(frame.text.contains("no thread selected"), "{}", frame.raw);
    assert!(!frame.text.contains("Existing · idle"), "{}", frame.raw);
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn older_history_load_anchors_visible_entry() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let id = daemon
        .launch(&daemon.work.clone(), "History", Some("entries 230 10"))
        .await;
    daemon
        .wait_thread(&id, "history complete", |detail| {
            detail.running_turn.is_none() && detail.queued_turns.is_empty()
        })
        .await;
    timeout(Duration::from_secs(10), async {
        loop {
            let response = daemon
                .client
                .request(viz_client::protocol::Request::ThreadEntries {
                    id: id.clone(),
                    cursor: viz_client::protocol::EntryCursor::Latest,
                    limit: Some(200),
                })
                .await
                .expect("entries");
            if let viz_client::protocol::Response::Entries {
                entries, has_more, ..
            } = response
                && entries.len() == 200
                && has_more
            {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("history page");
    let (entries_tx, entries_rx) = gate();
    let spec = ProxySpec {
        entries_gate: Some(entries_rx),
        ..ProxySpec::default()
    };
    let mut app = TuiHarness::new(daemon, Some(id), None, 80, 24, Some(spec)).await;
    app.wait_text("entry 229").await;
    app.key(KeyCode::Tab);
    app.key(KeyCode::Tab);
    app.key(KeyCode::Char('g'));
    let before = app
        .wait_frame(|frame| {
            !frame.raw.contains("entry 229")
                && frame
                    .raw
                    .lines()
                    .skip(2)
                    .any(|line| line.contains("· entry "))
        })
        .await;
    let top_line = before
        .raw
        .lines()
        .find(|line| line.contains("· entry "))
        .expect("first visible entry")
        .to_owned();
    let needle: String = top_line
        .rsplit("· ")
        .next()
        .expect("entry title")
        .trim()
        .to_owned();
    let before_row = before
        .raw
        .lines()
        .position(|line| line == top_line)
        .expect("entry row");
    app.key(KeyCode::Char('g'));
    app.wait_proxy(ProxyMethod::Entries).await;
    app.wait_frame(|frame| frame.text.contains("loading older"))
        .await;
    for _ in 0..3 {
        app.wheel(40, 10, true);
    }
    for _ in 0..2 {
        app.key(KeyCode::Char('g'));
    }
    app.wait_quiet().await;
    entries_tx.send(true).expect("release older page");
    let after = app
        .wait_frame(|frame| {
            !frame.text.contains("loading older")
                && frame.raw.lines().position(|line| line.contains(&needle)) == Some(before_row)
        })
        .await;
    assert_eq!(
        after.raw.lines().position(|line| line.contains(&needle)),
        Some(before_row)
    );
    app.key(KeyCode::Char('g'));
    app.wait_frame(|frame| frame.raw.contains("entry 0")).await;
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_mention_result_is_ignored_after_switch() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let root = daemon.root().to_path_buf();
    let dir_a = root.join("mention-a");
    let dir_b = root.join("mention-b");
    fs::create_dir(&dir_a).expect("dir a");
    fs::create_dir(&dir_b).expect("dir b");
    fs::write(dir_a.join("alpha.txt"), "a").expect("alpha file");
    fs::write(dir_b.join("beta.txt"), "b").expect("beta file");
    let alpha = daemon.launch(&dir_a, "Alpha", None).await;
    let _beta = daemon.launch(&dir_b, "Beta", None).await;
    let (browse_tx, browse_rx) = gate();
    let spec = ProxySpec {
        first_filebrowse_gate: Some(browse_rx),
        ..ProxySpec::default()
    };
    let mut app = TuiHarness::new(daemon, Some(alpha), None, 80, 24, Some(spec)).await;
    app.wait_text("Alpha · idle").await;
    app.key(KeyCode::Char('@'));
    app.wait_proxy(ProxyMethod::FileBrowse).await;
    app.click_sidebar_row("Beta");
    app.wait_text("Beta · idle").await;
    app.focus_composer();
    app.key(KeyCode::Char('@'));
    app.wait_text("beta.txt").await;
    browse_tx.send(true).expect("release stale browse");
    app.wait_quiet().await;
    let frame = app.last.as_ref().expect("frame");
    assert!(frame.raw.contains("beta.txt"), "{}", frame.raw);
    assert!(!frame.raw.contains("alpha.txt"), "{}", frame.raw);
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_launch_explicit_click_preserves_unbound_edits() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let (gate_tx, gate_rx) = gate();
    let spec = ProxySpec {
        launch_gate: Some(gate_rx),
        ..ProxySpec::default()
    };
    let mut app = TuiHarness::new(daemon, None, None, 80, 24, Some(spec)).await;
    app.wait_frame(|frame| {
        frame.text.contains("viz · test") && frame.text.contains("No threads yet")
    })
    .await;
    app.type_text("first");
    app.key(KeyCode::Enter);
    app.wait_proxy(ProxyMethod::Launch).await;
    app.type_text(" plus");
    app.wait_frame(|frame| frame.raw.contains("first plus"))
        .await;
    let threads = app.daemon.wait_thread_count(1).await;
    let id = threads[0].id.clone();
    let detail = app.daemon.thread(&id).await;
    let label = if detail.summary.title.trim().is_empty() {
        viz_client::short_thread_id(&id)
    } else {
        detail.summary.title
    };
    app.wait_frame(|frame| {
        frame
            .raw
            .lines()
            .any(|line| line.split('│').next().unwrap_or(line).contains(&label))
    })
    .await;
    app.click_sidebar_row(&label);
    app.wait_frame(|frame| {
        frame.raw.contains("first plus") && !frame.text.contains("no thread selected")
    })
    .await;
    let draft = app.daemon.drafts().join(format!("{id}.md"));
    wait_file(&draft).await;
    assert_eq!(
        fs::read_to_string(&draft).expect("draft persisted"),
        "first plus"
    );
    gate_tx.send(true).expect("release launch");
    app.wait_text("started").await;
    app.wait_quiet().await;
    let frame = app.last.as_ref().expect("frame");
    assert!(frame.raw.contains("first plus"), "{}", frame.raw);
    assert_eq!(
        fs::read_to_string(&draft).expect("draft persisted after launch"),
        "first plus"
    );
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pre_connect_auto_select_preserves_unbound_edit() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let work = daemon.work.clone();
    let alpha = daemon.launch(&work, "Alpha", None).await;
    let (snapshot_tx, snapshot_rx) = gate();
    let spec = ProxySpec {
        snapshot_gate: Some(snapshot_rx),
        ..ProxySpec::default()
    };
    let mut app = TuiHarness::new(daemon, None, None, 80, 24, Some(spec)).await;
    app.wait_proxy(ProxyMethod::Snapshot).await;
    app.type_text("early edit");
    app.wait_frame(|frame| frame.raw.contains("early edit"))
        .await;
    app.key(KeyCode::Left);
    app.key(KeyCode::Left);
    snapshot_tx.send(true).expect("release snapshot");
    app.wait_frame(|frame| frame.text.contains("Alpha · idle") && frame.raw.contains("early edit"))
        .await;
    app.type_text("x");
    app.wait_frame(|frame| frame.raw.contains("early edxit"))
        .await;
    let draft = app.daemon.drafts().join(format!("{alpha}.md"));
    wait_draft(&draft, "early edxit").await;
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_cli_prompt_merges_with_existing_draft() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let alpha = daemon.launch(&daemon.work.clone(), "Alpha", None).await;
    let draft = daemon.drafts().join(format!("{alpha}.md"));
    fs::create_dir_all(daemon.drafts()).expect("drafts dir");
    fs::write(&draft, "saved work").expect("seed draft");
    let mut app = TuiHarness::new(
        daemon,
        Some(alpha),
        Some("cli prompt".to_owned()),
        80,
        24,
        None,
    )
    .await;
    app.wait_frame(|frame| frame.raw.contains("CLI prompt merged"))
        .await;
    app.wait_frame(|frame| frame.raw.contains("cli prompt") && frame.raw.contains("saved work"))
        .await;
    assert_eq!(
        fs::read_to_string(&draft).expect("merged draft"),
        "cli prompt\nsaved work"
    );
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plain_enter_accepts_explicit_permission_selection() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let id = daemon
        .launch(&daemon.work.clone(), "Permission", Some("approve-choices"))
        .await;
    daemon
        .wait_thread(&id, "pending permission", |detail| {
            detail.pending_question.is_some()
        })
        .await;
    let mut app = TuiHarness::new(daemon, Some(id.clone()), None, 80, 24, None).await;
    app.wait_frame(|frame| frame.text.contains("permission") && frame.text.contains("Allow once"))
        .await;
    app.key(KeyCode::Down);
    app.wait_frame(|frame| frame.text.contains("› y")).await;
    app.key(KeyCode::Enter);
    app.wait_text("outcome=allow").await;
    assert!(app.daemon.thread(&id).await.pending_question.is_none());
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clipped_permission_shows_resize_and_only_cancels() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let id = daemon
        .launch(&daemon.work.clone(), "Clipped", Some("approve-choices"))
        .await;
    daemon
        .wait_thread(&id, "pending permission", |detail| {
            detail.pending_question.is_some()
        })
        .await;
    let mut app = TuiHarness::new(daemon, Some(id.clone()), None, 24, 6, None).await;
    app.wait_frame(|frame| {
        frame.text.contains("terminal too small") || frame.text.contains("resize")
    })
    .await;
    app.key(KeyCode::Char('y'));
    app.key(KeyCode::Char('1'));
    app.key(KeyCode::Enter);
    app.key(KeyCode::Down);
    app.key(KeyCode::Enter);
    sleep(Duration::from_millis(150)).await;
    app.wait_quiet().await;
    assert!(app.daemon.thread(&id).await.pending_question.is_some());
    app.key(KeyCode::Esc);
    app.daemon
        .wait_thread(&id, "cancelled permission", |detail| {
            detail.pending_question.is_none() && detail.running_turn.is_none()
        })
        .await;
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn older_history_wheel_anchor_uses_computed_top() -> Result<(), TuiError> {
    run_older_anchor_case(false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn older_history_pageup_anchor_uses_computed_top() -> Result<(), TuiError> {
    run_older_anchor_case(true).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn drag_selection_copies_graphemes_via_osc52() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let id = daemon
        .launch(
            &daemon.work.clone(),
            "Select",
            Some("alpha 👋 e\u{301} omega"),
        )
        .await;
    daemon
        .wait_thread(&id, "echo complete", |detail| {
            detail.running_turn.is_none() && detail.queued_turns.is_empty()
        })
        .await;
    let mut app = TuiHarness::new(daemon, Some(id), None, 100, 24, None).await;
    app.wait_text("echo: alpha").await;
    let (start_column, row) = app.position_of("echo: alpha");
    let (end_column, _) = app.position_of_in("echo: alpha", "e\u{301}");
    let before = app.last.as_ref().expect("frame").clone();
    app.mouse(MouseEventKind::Down(MouseButton::Left), start_column, row);
    app.mouse(MouseEventKind::Drag(MouseButton::Left), end_column, row);
    let frame = app
        .wait_frame(|frame| {
            frame.bgs[usize::from(row)][usize::from(start_column)]
                != before.bgs[usize::from(row)][usize::from(start_column)]
                && frame.bgs[usize::from(row)][usize::from(start_column)]
                    != frame.bgs[usize::from(row)][90]
        })
        .await;
    assert_ne!(
        frame.bgs[usize::from(row)][usize::from(start_column)],
        frame.bgs[usize::from(row)][90]
    );
    app.mouse(MouseEventKind::Up(MouseButton::Left), end_column, row);
    let expected = STANDARD.encode("echo: alpha 👋 e\u{301}");
    let sequence = format!("\x1b]52;c;{expected}\x1b\\");
    let raw = app.wait_raw_contains(sequence.as_bytes()).await;
    assert!(
        raw.windows(sequence.len())
            .any(|window| window == sequence.as_bytes()),
        "raw output missing OSC 52 sequence: {raw:?}"
    );
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn link_click_opens_only_without_drag() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let prompt = "[mail](mailto:test@example.com)";
    let id = daemon
        .launch(&daemon.work.clone(), "Links", Some(prompt))
        .await;
    daemon
        .wait_thread(&id, "echo complete", |detail| {
            detail.running_turn.is_none() && detail.queued_turns.is_empty()
        })
        .await;
    let mut app = TuiHarness::new(daemon, Some(id), None, 100, 24, None).await;
    app.wait_text("echo: mail").await;
    let (start_column, row) = app.position_of_in("echo: mail", "mail");
    app.mouse(MouseEventKind::Down(MouseButton::Left), start_column, row);
    app.mouse(
        MouseEventKind::Drag(MouseButton::Left),
        start_column.saturating_add(3),
        row,
    );
    app.mouse(
        MouseEventKind::Up(MouseButton::Left),
        start_column.saturating_add(3),
        row,
    );
    let expected = STANDARD.encode("mail");
    let sequence = format!("\x1b]52;c;{expected}\x1b\\");
    let _raw = app.wait_raw_contains(sequence.as_bytes()).await;
    app.wait_quiet().await;
    let frame = app.last.as_ref().expect("frame");
    assert!(
        !frame.text.contains("unsupported link"),
        "drag must not open link:\n{}",
        frame.raw
    );
    app.click(start_column, row);
    app.wait_text("unsupported link: mailto:test@example.com")
        .await;
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_notice_reaches_the_composer() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let gate_path = daemon.root().join("notice-release");
    let prompt = format!("notice-hold {}", gate_path.display());
    let id = daemon
        .launch(&daemon.work.clone(), "Notice", Some(&prompt))
        .await;
    wait_file(&gate_path.with_extension("started")).await;
    let mut app = TuiHarness::new(daemon, Some(id), None, 100, 24, None).await;
    app.wait_text("Notice ·").await;
    fs::write(&gate_path, "go").expect("release notice");
    app.wait_text("warning: Rate headroom low").await;
    let frame = app.last.as_ref().expect("frame");
    assert!(frame.raw.contains("Rate headroom low"), "{}", frame.raw);
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn harness_slash_commands_populate_completions() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let id = daemon
        .launch(&daemon.work.clone(), "Commands", Some("commands"))
        .await;
    daemon
        .wait_thread(&id, "commands complete", |detail| {
            detail.running_turn.is_none() && detail.queued_turns.is_empty()
        })
        .await;
    let mut app = TuiHarness::new(daemon, Some(id), None, 100, 24, None).await;
    app.wait_text("echo: commands listed").await;
    app.focus_composer();
    app.type_text("/dep");
    app.wait_frame(|frame| frame.raw.contains("/deploy") && frame.raw.contains("Deploy fixture"))
        .await;
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_image_output_renders_placeholder() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let id = daemon
        .launch(&daemon.work.clone(), "Image", Some("image-bad"))
        .await;
    daemon
        .wait_thread(&id, "image complete", |detail| {
            detail.running_turn.is_none() && detail.queued_turns.is_empty()
        })
        .await;
    let mut app = TuiHarness::new(daemon, Some(id), None, 100, 24, None).await;
    app.wait_text("[image] tool output - failed").await;
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_open_retries_from_keyboard_enter() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let id = daemon.launch(&daemon.work.clone(), "Alpha", None).await;
    let spec = ProxySpec {
        subscribe_failures: 1,
        ..ProxySpec::default()
    };
    let mut app = TuiHarness::new(daemon, Some(id), None, 80, 24, Some(spec)).await;
    app.wait_proxy(ProxyMethod::Subscribe).await;
    app.wait_text("open thread:").await;
    app.key(KeyCode::Tab);
    app.key(KeyCode::Enter);
    app.wait_proxy(ProxyMethod::Subscribe).await;
    app.wait_text("Alpha · idle").await;
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn markdown_preserves_code_indentation_and_lists() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let id = daemon
        .launch(&daemon.work.clone(), "Markdown", Some("markdown"))
        .await;
    daemon
        .wait_thread(&id, "markdown complete", |detail| {
            detail.running_turn.is_none() && detail.queued_turns.is_empty()
        })
        .await;
    let mut app = TuiHarness::new(daemon, Some(id), None, 100, 30, None).await;
    let frame = app
        .wait_frame(|frame| {
            frame
                .raw
                .lines()
                .any(|line| line.ends_with("    let x = 1;"))
                && frame.text.contains("item one")
                && frame.text.contains("Heading")
                && frame.text.contains("plain after")
        })
        .await;
    assert!(
        frame
            .raw
            .lines()
            .any(|line| line.ends_with("    let x = 1;")),
        "code indentation lost:\n{}",
        frame.raw
    );
    assert!(frame.text.contains("item one"), "{}", frame.raw);
    assert!(frame.text.contains("item two"), "{}", frame.raw);
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn form_manual_scroll_does_not_snap_back_to_focus() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let id = daemon
        .launch(&daemon.work.clone(), "FormScroll", Some("form-scroll"))
        .await;
    daemon
        .wait_thread(&id, "pending form", |detail| {
            detail.pending_question.is_some()
        })
        .await;
    let mut app = TuiHarness::new(daemon, Some(id.clone()), None, 80, 10, None).await;
    app.wait_frame(|frame| frame.text.contains("Answer")).await;
    for _ in 0..8 {
        app.key(KeyCode::PageUp);
        app.wait_quiet().await;
    }
    let frame = app
        .wait_frame(|frame| frame.text.contains("intro line 0"))
        .await;
    assert!(frame.text.contains("intro line 0"), "{}", frame.raw);
    assert!(
        !frame.text.contains("terminal too small"),
        "manual scroll must remain safe:\n{}",
        frame.raw
    );
    app.wait_quiet().await;
    let frame = app.last.as_ref().expect("frame");
    assert!(
        frame.text.contains("intro line 0"),
        "scroll snapped back:\n{}",
        frame.raw
    );
    app.key(KeyCode::Esc);
    app.daemon
        .wait_thread(&id, "form cancelled", |detail| {
            detail.pending_question.is_none() && detail.running_turn.is_none()
        })
        .await;
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn overlapping_unbound_edit_and_draft_are_both_preserved() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let alpha = daemon.launch(&daemon.work.clone(), "Alpha", None).await;
    let draft = daemon.drafts().join(format!("{alpha}.md"));
    fs::create_dir_all(daemon.drafts()).expect("drafts dir");
    fs::write(&draft, "review authentication").expect("seed draft");
    let (snapshot_tx, snapshot_rx) = gate();
    let spec = ProxySpec {
        snapshot_gate: Some(snapshot_rx),
        ..ProxySpec::default()
    };
    let mut app = TuiHarness::new(daemon, None, None, 80, 24, Some(spec)).await;
    app.wait_proxy(ProxyMethod::Snapshot).await;
    app.type_text("auth");
    app.wait_frame(|frame| frame.raw.contains("auth")).await;
    snapshot_tx.send(true).expect("release snapshot");
    app.wait_frame(|frame| {
        frame.text.contains("Alpha · idle")
            && frame.raw.contains("auth")
            && frame.raw.contains("review authentication")
    })
    .await;
    app.type_text("X");
    app.wait_frame(|frame| {
        frame.raw.contains("authX") && frame.raw.contains("review authentication")
    })
    .await;
    wait_draft(&draft, "authX\nreview authentication").await;
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_startup_with_same_cli_prompt_does_not_duplicate() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let alpha = daemon.launch(&daemon.work.clone(), "Alpha", None).await;
    let draft = daemon.drafts().join(format!("{alpha}.md"));
    fs::create_dir_all(daemon.drafts()).expect("drafts dir");
    fs::write(&draft, "review\nsaved work").expect("seed previous startup draft");
    let mut app =
        TuiHarness::new(daemon, Some(alpha), Some("review".to_owned()), 80, 24, None).await;
    app.wait_frame(|frame| frame.raw.contains("saved work"))
        .await;
    app.wait_quiet().await;
    assert_eq!(
        fs::read_to_string(&draft).expect("draft preserved"),
        "review\nsaved work"
    );
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn all_three_draft_sources_merge_deterministically() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let alpha = daemon.launch(&daemon.work.clone(), "Alpha", None).await;
    let draft = daemon.drafts().join(format!("{alpha}.md"));
    fs::create_dir_all(daemon.drafts()).expect("drafts dir");
    fs::write(&draft, "saved work").expect("seed draft");
    let (snapshot_tx, snapshot_rx) = gate();
    let spec = ProxySpec {
        snapshot_gate: Some(snapshot_rx),
        ..ProxySpec::default()
    };
    let mut app = TuiHarness::new(
        daemon,
        Some(alpha),
        Some("review".to_owned()),
        80,
        24,
        Some(spec),
    )
    .await;
    app.wait_proxy(ProxyMethod::Snapshot).await;
    app.type_text("review now");
    app.wait_frame(|frame| frame.raw.contains("review now"))
        .await;
    snapshot_tx.send(true).expect("release snapshot");
    app.wait_frame(|frame| {
        frame.text.contains("Alpha · idle")
            && frame.raw.contains("review now")
            && frame.raw.contains("saved work")
            && frame.raw.contains("CLI prompt merged")
    })
    .await;
    assert_eq!(
        fs::read_to_string(&draft).expect("merged draft"),
        "review now\nreview\nsaved work"
    );
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_new_explicit_click_does_not_seed_draft_and_keeps_edits() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let (gate_tx, gate_rx) = gate();
    let spec = ProxySpec {
        launch_gate: Some(gate_rx),
        ..ProxySpec::default()
    };
    let mut app = TuiHarness::new(daemon, None, None, 80, 24, Some(spec)).await;
    app.wait_frame(|frame| {
        frame.text.contains("viz · test") && frame.text.contains("No threads yet")
    })
    .await;
    app.type_text("/new hello");
    app.key(KeyCode::Enter);
    app.wait_proxy(ProxyMethod::Launch).await;
    let threads = app.daemon.wait_thread_count(1).await;
    let id = threads[0].id.clone();
    let detail = app.daemon.thread(&id).await;
    let label = if detail.summary.title.trim().is_empty() {
        viz_client::short_thread_id(&id)
    } else {
        detail.summary.title
    };
    app.wait_frame(|frame| {
        frame
            .raw
            .lines()
            .any(|line| line.split('│').next().unwrap_or(line).contains(&label))
    })
    .await;
    app.click_sidebar_row(&label);
    app.wait_frame(|frame| !frame.raw.contains("/new hello") && frame.raw.contains(&label))
        .await;
    let draft = app.daemon.drafts().join(format!("{id}.md"));
    assert!(!draft.exists(), "pending /new command became a draft");
    app.focus_composer();
    app.type_text("later");
    app.wait_frame(|frame| frame.raw.contains("later")).await;
    gate_tx.send(true).expect("release launch");
    app.wait_text("started").await;
    app.wait_quiet().await;
    wait_draft(&draft, "later").await;
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_new_launch_preserves_pending_command_text() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let spec = ProxySpec {
        launch_failures: 1,
        ..ProxySpec::default()
    };
    let mut app = TuiHarness::new(daemon, None, None, 80, 24, Some(spec)).await;
    app.wait_frame(|frame| {
        frame.text.contains("viz · test") && frame.text.contains("No threads yet")
    })
    .await;
    app.type_text("/new hello");
    app.key(KeyCode::Enter);
    app.wait_text("new thread:").await;
    app.wait_quiet().await;
    let frame = app.last.as_ref().expect("frame");
    assert!(
        frame.raw.contains("/new hello"),
        "pending command text lost:\n{}",
        frame.raw
    );
    assert!(app.daemon.client.snapshot().workspace.threads().is_empty());
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_draft_binding_keeps_selection_and_unbound_edit() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let work = daemon.work.clone();
    let alpha = daemon.launch(&work, "Alpha", None).await;
    let beta = daemon.launch(&work, "Beta", None).await;
    let drafts = daemon.drafts();
    fs::create_dir_all(&drafts).expect("drafts dir");
    let alpha_draft = drafts.join(format!("{alpha}.md"));
    fs::write(&alpha_draft, "alpha secret").expect("seed unreadable draft");
    fs::set_permissions(&alpha_draft, fs::Permissions::from_mode(0o000))
        .expect("make draft unreadable");
    let missing = ThreadId::new();
    let mut app = TuiHarness::new(daemon, Some(missing), None, 80, 24, None).await;
    app.wait_text("thread not found").await;
    app.wait_quiet().await;
    assert!(
        app.last
            .as_ref()
            .expect("frame")
            .text
            .contains("no thread selected")
    );
    app.type_text("keep me");
    app.wait_frame(|frame| frame.raw.contains("keep me")).await;
    app.click_sidebar_row("Alpha");
    app.wait_text("draft:").await;
    app.wait_quiet().await;
    let frame = app.last.as_ref().expect("frame");
    assert!(
        frame.text.contains("no thread selected"),
        "selection changed on failed bind:\n{}",
        frame.raw
    );
    assert!(
        frame.raw.contains("keep me"),
        "unbound edit lost:\n{}",
        frame.raw
    );
    fs::set_permissions(&alpha_draft, fs::Permissions::from_mode(0o600))
        .expect("restore draft permissions");
    assert_eq!(
        fs::read_to_string(&alpha_draft).expect("read original draft"),
        "alpha secret"
    );
    app.click_sidebar_row("Beta");
    app.wait_frame(|frame| frame.text.contains("Beta · idle") && frame.raw.contains("keep me"))
        .await;
    let beta_draft = app.daemon.drafts().join(format!("{beta}.md"));
    wait_draft(&beta_draft, "keep me").await;
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delayed_new_failure_after_switch_restores_only_at_origin() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let work = daemon.work.clone();
    let alpha = daemon.launch(&work, "Alpha", None).await;
    let beta = daemon.launch(&work, "Beta", None).await;
    let (fail_tx, fail_rx) = gate();
    let spec = ProxySpec {
        launch_failures: 1,
        launch_failure_gate: Some(fail_rx),
        ..ProxySpec::default()
    };
    let mut app = TuiHarness::new(daemon, Some(alpha.clone()), None, 80, 24, Some(spec)).await;
    app.wait_text("Alpha · idle").await;
    app.type_text("/new hello");
    app.key(KeyCode::Enter);
    app.wait_proxy(ProxyMethod::Launch).await;
    app.click_sidebar_row("Beta");
    app.wait_text("Beta · idle").await;
    app.wait_quiet().await;
    let frame = app.last.as_ref().expect("frame");
    assert!(
        !frame.raw.contains("/new hello"),
        "pending command leaked into Beta before failure:\n{}",
        frame.raw
    );
    fail_tx.send(true).expect("release launch failure");
    app.wait_text("new thread:").await;
    app.wait_quiet().await;
    let frame = app.last.as_ref().expect("frame");
    assert!(frame.text.contains("Beta · idle"), "{}", frame.raw);
    assert!(
        !frame.raw.contains("/new hello"),
        "failed command restored into Beta:\n{}",
        frame.raw
    );
    assert!(!app.daemon.drafts().join(format!("{beta}.md")).exists());
    app.click_sidebar_row("Alpha");
    app.wait_text("Alpha · idle").await;
    app.wait_frame(|frame| frame.raw.contains("/new hello"))
        .await;
    app.shutdown_ok().await;
    Ok(())
}

async fn run_identical_live_source_case(live: &str) -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let alpha = daemon.launch(&daemon.work.clone(), "Alpha", None).await;
    let draft = daemon.drafts().join(format!("{alpha}.md"));
    fs::create_dir_all(daemon.drafts()).expect("drafts dir");
    fs::write(&draft, "saved work").expect("seed draft");
    let (snapshot_tx, snapshot_rx) = gate();
    let spec = ProxySpec {
        snapshot_gate: Some(snapshot_rx),
        ..ProxySpec::default()
    };
    let mut app = TuiHarness::new(
        daemon,
        Some(alpha),
        Some("review".to_owned()),
        80,
        24,
        Some(spec),
    )
    .await;
    app.wait_proxy(ProxyMethod::Snapshot).await;
    app.type_text(live);
    app.wait_frame(|frame| frame.raw.contains(live)).await;
    snapshot_tx.send(true).expect("release snapshot");
    app.wait_frame(|frame| {
        frame.text.contains("Alpha · idle")
            && frame.raw.contains("saved work")
            && frame.raw.contains("CLI prompt merged")
    })
    .await;
    assert_eq!(
        fs::read_to_string(&draft).expect("merged draft"),
        "review\nsaved work"
    );
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn identical_live_and_cli_prompt_not_duplicated() -> Result<(), TuiError> {
    run_identical_live_source_case("review").await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn identical_live_and_saved_draft_not_duplicated() -> Result<(), TuiError> {
    run_identical_live_source_case("saved work").await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn form_accepts_shifted_backtab_focus() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let id = daemon
        .launch(&daemon.work.clone(), "BackTab", Some("ask-typed"))
        .await;
    daemon
        .wait_thread(&id, "pending typed form", |detail| {
            detail.pending_question.is_some()
        })
        .await;
    let mut app = TuiHarness::new(daemon, Some(id.clone()), None, 80, 24, None).await;
    app.wait_frame(|frame| frame.text.contains("Typed values?") && frame.raw.contains("> * Note:"))
        .await;
    app.key(KeyCode::Tab);
    app.wait_frame(|frame| frame.raw.contains("> * Ratio:"))
        .await;
    app.key_mod(KeyCode::BackTab, KeyModifiers::SHIFT);
    app.wait_frame(|frame| frame.raw.contains("> * Note:"))
        .await;
    app.key(KeyCode::Esc);
    app.daemon
        .wait_thread(&id, "form cancelled", |detail| {
            detail.pending_question.is_none() && detail.running_turn.is_none()
        })
        .await;
    app.shutdown_ok().await;
    Ok(())
}
