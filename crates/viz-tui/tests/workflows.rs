//! Real-daemon TUI runtime workflows: startup drafts, retry identity,
//! revision-checked acknowledgements, switching, and live steering.
#![expect(
    clippy::assert_is_empty,
    clippy::panic,
    clippy::too_many_lines,
    clippy::wildcard_enum_match_arm,
    reason = "integration scenarios assert known daemon states in order"
)]

mod support;

use std::{
    fs,
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyhow::Result;
use crossterm::event::{KeyCode, KeyModifiers};
use support::{
    PATIENCE, Proxy, ProxySpec, TestDaemon, TuiHarness, load_drafts, proxy::ProxyMethod,
    seed_drafts, write_client_config,
};
use tempfile::tempdir;
use tokio::time::{sleep, timeout};
use viz_app::{
    DraftTarget, EnvId, ThreadKey,
    protocol::{Entry, EntryData, Request, ThreadId, methods},
};

async fn wait_until<F, Fut>(label: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    timeout(PATIENCE, async {
        loop {
            if check().await {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {label}"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_cli_prompt_merges_draft_without_submitting_or_duplicating() -> Result<()> {
    let mut daemon = TestDaemon::start("local").await;
    let thread = daemon.launch(&daemon.work.clone(), "Merge", None).await;
    let root = tempdir().expect("client tempdir");
    let client_config = write_client_config(
        root.path(),
        &daemon.socket,
        &root.path().join("state"),
        None,
    );
    let env = EnvId::local();
    let key = ThreadKey::new(env.clone(), thread.clone());
    seed_drafts(&client_config, Some(&key), "saved work", &env, "");
    let mut app = TuiHarness::start(
        client_config.clone(),
        env.clone(),
        Some(thread.clone()),
        Some("cli prompt".into()),
        130,
        40,
    );
    app.wait_frame(|frame| {
        frame.text.contains("cli prompt")
            && frame.text.contains("saved work")
            && frame.text.contains("CLI prompt merged")
    })
    .await;
    sleep(Duration::from_millis(150)).await;
    assert!(
        daemon.prompt_texts(&thread).await.is_empty(),
        "startup prompt must not submit"
    );
    let drafts = load_drafts(&client_config);
    let target = DraftTarget::Thread(key.clone());
    assert_eq!(drafts.text(&target), "cli prompt\nsaved work");
    let revision = drafts.revision(&target);
    app.finish().await?;

    let mut again = TuiHarness::start(
        client_config.clone(),
        env,
        Some(thread.clone()),
        Some("cli prompt".into()),
        130,
        40,
    );
    again
        .wait_frame(|frame| {
            frame.text.contains("cli prompt")
                && frame.text.contains("saved work")
                && !frame.text.contains("CLI prompt merged")
        })
        .await;
    sleep(Duration::from_millis(150)).await;
    assert!(daemon.prompt_texts(&thread).await.is_empty());
    let drafts = load_drafts(&client_config);
    assert_eq!(drafts.text(&target), "cli prompt\nsaved work");
    assert_eq!(
        drafts.revision(&target),
        revision,
        "repeat merge is a no-op"
    );
    again.finish().await?;
    daemon.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_preserves_new_thread_draft_and_launches_only_fresh_prompt() -> Result<()> {
    let mut daemon = TestDaemon::start("local").await;
    let root = tempdir().expect("client tempdir");
    let client_config = write_client_config(
        root.path(),
        &daemon.socket,
        &root.path().join("state"),
        None,
    );
    let env = EnvId::local();
    seed_drafts(&client_config, None, "", &env, "existing new draft");
    let mut app = TuiHarness::start(
        client_config.clone(),
        env.clone(),
        None,
        Some("cli prompt".into()),
        130,
        40,
    );
    app.wait_frame(|frame| {
        frame.text.contains("cli prompt") && frame.text.contains("existing new draft")
    })
    .await;
    sleep(Duration::from_millis(150)).await;
    assert_eq!(daemon.thread_count(), 0, "pre-existing draft not submitted");
    let drafts = load_drafts(&client_config);
    assert_eq!(
        drafts.text(&DraftTarget::New(env.clone())),
        "cli prompt\nexisting new draft"
    );
    app.finish().await?;

    let fresh_root = tempdir().expect("fresh client tempdir");
    let fresh_config = write_client_config(
        fresh_root.path(),
        &daemon.socket,
        &fresh_root.path().join("state"),
        None,
    );
    let mut fresh = TuiHarness::start(
        fresh_config.clone(),
        env.clone(),
        None,
        Some("fresh prompt".into()),
        130,
        40,
    );
    fresh
        .wait_frame(|frame| frame.text.contains("fresh prompt"))
        .await;
    let threads = daemon.wait_thread_count(1).await;
    let thread = threads[0].id.clone();
    daemon.wait_entry_text(&thread, "echo: fresh prompt").await;
    assert_eq!(daemon.prompt_texts(&thread).await, vec!["fresh prompt"]);
    fresh.finish().await?;
    daemon.shutdown().await;
    Ok(())
}

fn send_turn_ids(requests: &[Request]) -> Vec<String> {
    requests
        .iter()
        .filter_map(|request| match request {
            Request::ThreadSend(methods::ThreadSend { turn_id, .. }) => {
                Some(turn_id.as_ref().expect("turn id").to_string())
            }
            _ => None,
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropped_send_ack_and_unchanged_editor_preserve_turn_id() -> Result<()> {
    let mut daemon = TestDaemon::start("local").await;
    let thread = daemon.launch(&daemon.work.clone(), "Retry", None).await;
    let root = tempdir().expect("client tempdir");
    let proxy = Proxy::start(
        &daemon.socket,
        root.path(),
        ProxySpec {
            drop_send_ack: true,
            ..ProxySpec::default()
        },
    );
    let client_config =
        write_client_config(root.path(), &proxy.socket, &root.path().join("state"), None);
    let edits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&edits);
    let mut app = TuiHarness::start_with_editor(
        client_config.clone(),
        EnvId::local(),
        Some(thread.clone()),
        None,
        130,
        40,
        move |text| {
            let _previous = counter.fetch_add(1, Ordering::SeqCst);
            Ok(Ok(text.to_owned()))
        },
    );
    app.wait_frame(|frame| {
        frame.text.contains("Type a message…") && frame.text.contains("1/1 online")
    })
    .await;
    app.type_text("retry once");
    app.key(KeyCode::Enter);
    app.wait_text("send failed").await;
    app.key_mod(KeyCode::Char('g'), KeyModifiers::CONTROL);
    wait_until("unchanged editor invocation", || {
        let edits = Arc::clone(&edits);
        async move { edits.load(Ordering::SeqCst) == 1 }
    })
    .await;
    app.wait_quiet().await;
    timeout(PATIENCE, async {
        loop {
            app.key(KeyCode::Enter);
            sleep(Duration::from_millis(40)).await;
            if send_turn_ids(&proxy.requests()).len() >= 2 {
                return;
            }
        }
    })
    .await
    .expect("retry send reached the wire");
    daemon.wait_entry_text(&thread, "echo: retry once").await;
    app.wait_frame(|frame| frame.text.contains("Type a message…"))
        .await;
    let prompts = daemon.prompt_texts(&thread).await;
    assert_eq!(prompts, vec!["retry once".to_owned()]);
    let turn_ids = send_turn_ids(&proxy.requests());
    assert_eq!(turn_ids.len(), 2, "dropped ack plus retry");
    assert_eq!(turn_ids[0], turn_ids[1], "retry reuses the same TurnId");
    let drafts = load_drafts(&client_config);
    let key = DraftTarget::Thread(ThreadKey::new(EnvId::local(), thread.clone()));
    assert_eq!(drafts.text(&key), "");
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}

fn launch_identities(requests: &[Request]) -> Vec<(String, String)> {
    requests
        .iter()
        .filter_map(|request| match request {
            Request::ThreadLaunch(methods::ThreadLaunch {
                thread_id, turn_id, ..
            }) => Some((
                thread_id.as_ref().expect("launch thread id").to_string(),
                turn_id.as_ref().expect("launch turn id").to_string(),
            )),
            _ => None,
        })
        .collect()
}

fn has_launch_attachment(entries: &[Entry], name: &str) -> bool {
    entries.iter().any(|entry| {
        matches!(
            entry.data,
            EntryData::Prompt {
                ref text,
                ref attachments,
                ..
            } if text == "launch with attachment"
                && attachments.iter().any(|item| item.name == name)
        )
    })
}

async fn has_attached_launch_thread(daemon: &TestDaemon, keys: &[ThreadKey]) -> bool {
    for key in keys {
        let entries = daemon.entries(&key.id).await;
        if has_launch_attachment(&entries, "launch-attach.txt") {
            return true;
        }
    }
    false
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropped_launch_ack_and_unchanged_editor_preserve_launch_identity() -> Result<()> {
    let mut daemon = TestDaemon::start("local").await;
    let root = tempdir().expect("client tempdir");
    let proxy = Proxy::start(
        &daemon.socket,
        root.path(),
        ProxySpec {
            drop_launch_ack: true,
            ..ProxySpec::default()
        },
    );
    let client_config =
        write_client_config(root.path(), &proxy.socket, &root.path().join("state"), None);
    let edits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&edits);
    let mut app = TuiHarness::start_with_editor(
        client_config.clone(),
        EnvId::local(),
        None,
        None,
        130,
        40,
        move |text| {
            let _previous = counter.fetch_add(1, Ordering::SeqCst);
            Ok(Ok(text.to_owned()))
        },
    );
    app.wait_frame(|frame| {
        frame.text.contains("Start a thread") && frame.text.contains("1/1 online")
    })
    .await;
    app.type_text("launch once");
    app.key(KeyCode::Enter);
    app.wait_text("new thread:").await;
    app.key_mod(KeyCode::Char('g'), KeyModifiers::CONTROL);
    wait_until("unchanged editor invocation", || {
        let edits = Arc::clone(&edits);
        async move { edits.load(Ordering::SeqCst) == 1 }
    })
    .await;
    app.wait_quiet().await;
    timeout(PATIENCE, async {
        loop {
            app.key(KeyCode::Enter);
            sleep(Duration::from_millis(40)).await;
            if launch_identities(&proxy.requests()).len() >= 2 {
                return;
            }
        }
    })
    .await
    .expect("retry launch reached the wire");
    let threads = daemon.wait_thread_count(1).await;
    let thread: &ThreadId = &threads[0].id;
    daemon.wait_entry_text(thread, "echo: launch once").await;
    assert_eq!(daemon.prompt_texts(thread).await, vec!["launch once"]);
    let identities = launch_identities(&proxy.requests());
    assert_eq!(identities.len(), 2, "dropped launch plus retry");
    assert_eq!(identities[0], identities[1], "retry reuses launch identity");
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropped_launch_ack_with_attachment_edit_uses_fresh_identity() -> Result<()> {
    let mut daemon = TestDaemon::start("local").await;
    let root = tempdir().expect("client tempdir");
    let proxy = Proxy::start(
        &daemon.socket,
        root.path(),
        ProxySpec {
            drop_launch_ack: true,
            ..ProxySpec::default()
        },
    );
    let client_config =
        write_client_config(root.path(), &proxy.socket, &root.path().join("state"), None);
    let attachment = daemon.work.join("launch-attach.txt");
    fs::write(&attachment, "attachment payload")?;
    let mut app = TuiHarness::start(client_config.clone(), EnvId::local(), None, None, 130, 40);
    app.wait_frame(|frame| {
        frame.text.contains("Start a thread") && frame.text.contains("1/1 online")
    })
    .await;
    app.type_text("launch with attachment");
    app.key(KeyCode::Enter);
    app.wait_text("new thread:").await;
    wait_until("first dropped launch reached the wire", || {
        let proxy = &proxy;
        async move { launch_identities(&proxy.requests()).len() == 1 }
    })
    .await;

    app.key_mod(KeyCode::Char('a'), KeyModifiers::ALT);
    app.wait_frame(|frame| frame.text.contains("/attach "))
        .await;
    app.type_text(&attachment.display().to_string());
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| frame.text.contains("📎") && frame.text.contains("launch-attach.txt"))
        .await;

    app.key(KeyCode::Enter);
    timeout(PATIENCE, async {
        loop {
            if launch_identities(&proxy.requests()).len() >= 2 {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("retry with attachment reached the wire");
    let identities = launch_identities(&proxy.requests());
    assert_ne!(
        identities[0].0, identities[1].0,
        "attachment edit invalidates the preallocated thread id"
    );
    assert_ne!(
        identities[0].1, identities[1].1,
        "attachment edit allocates a fresh initial turn id"
    );
    let keys = daemon.wait_thread_count(2).await;
    timeout(PATIENCE, async {
        loop {
            if has_attached_launch_thread(&daemon, &keys).await {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("retried launch carried the attachment");
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edits_during_inflight_send_survive_revision_checked_ack() -> Result<()> {
    let mut daemon = TestDaemon::start("local").await;
    let thread = daemon.launch(&daemon.work.clone(), "Edits", None).await;
    let root = tempdir().expect("client tempdir");
    let proxy = Proxy::start(&daemon.socket, root.path(), ProxySpec::default());
    let (gate_tx, gate_rx) = tokio::sync::watch::channel(false);
    proxy.hold_next(ProxyMethod::Send, gate_rx);
    let client_config =
        write_client_config(root.path(), &proxy.socket, &root.path().join("state"), None);
    let key = DraftTarget::Thread(ThreadKey::new(EnvId::local(), thread.clone()));
    let mut app = TuiHarness::start(
        client_config.clone(),
        EnvId::local(),
        Some(thread.clone()),
        None,
        130,
        40,
    );
    app.wait_frame(|frame| frame.text.contains("Type a message…"))
        .await;
    app.type_text("first");
    app.key(KeyCode::Enter);
    daemon.wait_prompts(&thread, 1).await;
    app.type_text(" more");
    app.wait_frame(|frame| frame.text.contains("first more"))
        .await;
    let _ignored = gate_tx.send(true);
    app.wait_frame(|frame| frame.text.contains("echo: first"))
        .await;
    // A subsequent frame reflects the acknowledgement without clobbering newer
    // edits.
    app.wait_frame(|frame| frame.text.contains("first more"))
        .await;
    timeout(PATIENCE, async {
        loop {
            if load_drafts(&client_config).text(&key) == "first more" {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("debounced draft edit eventually persists");
    assert_eq!(daemon.prompt_texts(&thread).await, vec!["first"]);
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switching_env_and_thread_during_ack_preserves_newer_draft() -> Result<()> {
    let mut local = TestDaemon::start("local").await;
    let mut studio = TestDaemon::start("studio").await;
    let local_thread = local.launch(&local.work.clone(), "LocalThread", None).await;
    let studio_thread = studio
        .launch(&studio.work.clone(), "StudioThread", None)
        .await;
    let root = tempdir().expect("client tempdir");
    let proxy = Proxy::start(&local.socket, root.path(), ProxySpec::default());
    let (gate_tx, gate_rx) = tokio::sync::watch::channel(false);
    proxy.hold_next(ProxyMethod::Send, gate_rx);
    let client_config = write_client_config(
        root.path(),
        &proxy.socket,
        &root.path().join("state"),
        Some(&studio.socket),
    );
    let local_key = DraftTarget::Thread(ThreadKey::new(EnvId::local(), local_thread.clone()));
    let studio_key = DraftTarget::Thread(ThreadKey::new(
        EnvId::parse("studio").expect("studio env"),
        studio_thread.clone(),
    ));
    let state_root = viz_config::StateRoot::load(Some(&client_config)).expect("state");
    let mut drafts = viz_app::Drafts::load(&state_root).expect("drafts");
    let _revision = drafts.set_text(&studio_key, "studio draft");
    drafts.save(&state_root).expect("seed studio draft");
    let mut app = TuiHarness::start(
        client_config.clone(),
        EnvId::local(),
        Some(local_thread.clone()),
        None,
        130,
        40,
    );
    app.wait_frame(|frame| {
        frame.text.contains("LocalThread")
            && frame.text.contains("StudioThread")
            && frame.text.contains("Type a message…")
    })
    .await;
    app.type_text("local first");
    app.key(KeyCode::Enter);
    local.wait_prompts(&local_thread, 1).await;
    app.key_mod(KeyCode::Char('p'), KeyModifiers::CONTROL);
    app.wait_frame(|frame| frame.text.contains("Command palette"))
        .await;
    app.type_text("StudioThread");
    app.wait_frame(|frame| frame.text.contains("matches")).await;
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| {
        frame.text.contains("studio draft") && frame.text.contains("StudioThread")
    })
    .await;
    app.type_text("!");
    app.wait_frame(|frame| frame.text.contains("studio draft!"))
        .await;
    let _ignored = gate_tx.send(true);
    wait_until("local draft acknowledgement", || {
        let drafts = load_drafts(&client_config);
        let local_key = local_key.clone();
        async move { drafts.text(&local_key).is_empty() }
    })
    .await;
    app.wait_frame(|frame| frame.text.contains("studio draft!"))
        .await;
    let drafts = load_drafts(&client_config);
    assert_eq!(drafts.text(&local_key), "");
    assert_eq!(drafts.text(&studio_key), "studio draft!");
    assert_eq!(local.prompt_texts(&local_thread).await, vec!["local first"]);
    assert!(studio.prompt_texts(&studio_thread).await.is_empty());
    app.finish().await?;
    local.shutdown().await;
    studio.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_busy_steering_shows_live_badge_only_after_steer() -> Result<()> {
    let mut daemon = TestDaemon::start("local").await;
    let gate_dir = tempdir().expect("gate tempdir");
    let gate = gate_dir.path().join("gate");
    let first_prompt = format!("steer-tool {}", gate.display());
    let thread = daemon
        .launch(&daemon.work.clone(), "Busy", Some(&first_prompt))
        .await;
    wait_until("steer tool open marker", || {
        let marker = gate.with_extension("tool_open");
        async move { marker.exists() }
    })
    .await;
    let root = tempdir().expect("client tempdir");
    let client_config = write_client_config(
        root.path(),
        &daemon.socket,
        &root.path().join("state"),
        None,
    );
    let mut app = TuiHarness::start(
        client_config,
        EnvId::local(),
        Some(thread.clone()),
        None,
        130,
        40,
    );
    let frame = app
        .wait_frame(|frame| {
            frame.text.contains("Steer the running turn…")
                && frame.text.contains("Busy")
                && frame.text.contains("Steer tool")
        })
        .await;
    assert!(
        !frame.text.contains("◆ Steering"),
        "busy working turn must not claim live steering:\n{}",
        frame.text
    );
    app.type_text("steered prompt");
    let typed = app
        .wait_frame(|frame| frame.text.contains("steered prompt"))
        .await;
    assert!(
        !typed.text.contains("◆ Steering"),
        "typing in a busy composer must not mark steering:\n{}",
        typed.text
    );
    app.key(KeyCode::Enter);
    let steering = app
        .wait_frame(|frame| frame.text.contains("◆ Steering"))
        .await;
    assert!(
        steering
            .text
            .lines()
            .any(|line| line.contains("◆") && line.contains("Busy")),
        "sidebar thread is not marked steering:\n{}",
        steering.text
    );
    let detail = daemon
        .wait_thread(&thread, "live steering status", |detail| {
            detail.summary.status == viz_app::protocol::ThreadStatus::Steering
        })
        .await;
    assert_eq!(
        detail.summary.status,
        viz_app::protocol::ThreadStatus::Steering
    );
    fs::write(&gate, "go")?;
    daemon
        .wait_entry_text(&thread, "echo: steered prompt")
        .await;
    assert_eq!(
        daemon.prompt_texts(&thread).await,
        vec![first_prompt, "steered prompt".to_owned()]
    );
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closing_tab_while_open_in_flight_unsubscribes_stale_subscribe() -> Result<()> {
    let mut daemon = TestDaemon::start("local").await;
    let thread = daemon.launch(&daemon.work.clone(), "Raced", None).await;
    let root = tempdir().expect("client tempdir");
    let proxy = Proxy::start(&daemon.socket, root.path(), ProxySpec::default());
    let (gate_tx, gate_rx) = tokio::sync::watch::channel(false);
    proxy.hold_next(ProxyMethod::Subscribe, gate_rx);
    let client_config =
        write_client_config(root.path(), &proxy.socket, &root.path().join("state"), None);
    let mut app = TuiHarness::start(
        client_config,
        EnvId::local(),
        Some(thread.clone()),
        None,
        130,
        40,
    );
    app.wait_frame(|frame| frame.text.contains("Raced")).await;
    timeout(PATIENCE, async {
        loop {
            if proxy
                .requests()
                .iter()
                .any(|request| matches!(request, Request::ThreadSubscribe(_)))
            {
                return;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("open reached the wire");
    app.key_mod(KeyCode::Char('w'), KeyModifiers::CONTROL);
    app.wait_frame(|frame| frame.text.contains("Start a thread"))
        .await;
    let _ignored = gate_tx.send(true);
    timeout(PATIENCE, async {
        loop {
            let requests = proxy.requests();
            let subscribed = requests
                .iter()
                .rposition(|request| matches!(request, Request::ThreadSubscribe(_)));
            let unsubscribed = requests
                .iter()
                .rposition(|request| matches!(request, Request::ThreadUnsubscribe(_)));
            if subscribed.is_some() && unsubscribed > subscribed {
                return;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("stale open unsubscribed after close");
    app.wait_quiet().await;
    assert!(app.snapshot().contains("Start a thread"));
    assert!(app.snapshot().contains("New thread"));
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}

async fn wait_draft_text(config: &std::path::Path, key: &DraftTarget, expected: &str) {
    timeout(PATIENCE, async {
        loop {
            if load_drafts(config).text(key) == expected {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for draft {expected:?}"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discarded_pending_steer_restores_prompt_to_composer_and_draft() -> Result<()> {
    let mut daemon = TestDaemon::start("local").await;
    let gate_dir = tempdir().expect("gate tempdir");
    let gate = gate_dir.path().join("gate");
    let first_prompt = format!("steer-tool {}", gate.display());
    let thread = daemon
        .launch(&daemon.work.clone(), "SteerRecover", Some(&first_prompt))
        .await;
    wait_until("steer tool open marker", || {
        let marker = gate.with_extension("tool_open");
        async move { marker.exists() }
    })
    .await;
    let root = tempdir().expect("client tempdir");
    let client_config = write_client_config(
        root.path(),
        &daemon.socket,
        &root.path().join("state"),
        None,
    );
    let key = DraftTarget::Thread(ThreadKey::new(EnvId::local(), thread.clone()));
    let mut app = TuiHarness::start(
        client_config.clone(),
        EnvId::local(),
        Some(thread.clone()),
        None,
        130,
        40,
    );
    app.wait_frame(|frame| frame.text.contains("Steer the running turn…"))
        .await;
    app.type_text("recover steer");
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| {
        frame.text.contains("◆ Steering") && !frame.text.contains("recover steer")
    })
    .await;
    daemon
        .wait_thread(&thread, "live steering status", |detail| {
            detail.summary.status == viz_app::protocol::ThreadStatus::Steering
        })
        .await;
    app.key(KeyCode::Esc);
    daemon
        .wait_thread(&thread, "stopped idle", |detail| {
            detail.summary.status == viz_app::protocol::ThreadStatus::Idle
                && detail.running_turn.is_none()
        })
        .await;
    let restored = app
        .wait_frame(|frame| {
            frame.text.contains("recover steer") && frame.text.contains("restored to draft")
        })
        .await;
    assert!(restored.text.contains("recover steer"));
    wait_draft_text(&client_config, &key, "recover steer").await;
    assert_eq!(
        daemon.prompt_texts(&thread).await,
        vec![first_prompt],
        "discarded steer must not appear as a committed prompt"
    );
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discarded_pending_steer_does_not_overwrite_newer_draft() -> Result<()> {
    let mut daemon = TestDaemon::start("local").await;
    let gate_dir = tempdir().expect("gate tempdir");
    let gate = gate_dir.path().join("gate");
    let first_prompt = format!("steer-tool {}", gate.display());
    let thread = daemon
        .launch(&daemon.work.clone(), "SteerKeepNewer", Some(&first_prompt))
        .await;
    wait_until("steer tool open marker", || {
        let marker = gate.with_extension("tool_open");
        async move { marker.exists() }
    })
    .await;
    let root = tempdir().expect("client tempdir");
    let client_config = write_client_config(
        root.path(),
        &daemon.socket,
        &root.path().join("state"),
        None,
    );
    let key = DraftTarget::Thread(ThreadKey::new(EnvId::local(), thread.clone()));
    let mut app = TuiHarness::start(
        client_config.clone(),
        EnvId::local(),
        Some(thread.clone()),
        None,
        130,
        40,
    );
    app.wait_frame(|frame| frame.text.contains("Steer the running turn…"))
        .await;
    app.type_text("recover steer");
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| {
        frame.text.contains("◆ Steering") && !frame.text.contains("recover steer")
    })
    .await;
    app.type_text("newer draft");
    app.wait_frame(|frame| frame.text.contains("newer draft"))
        .await;
    app.key(KeyCode::Esc);
    daemon
        .wait_thread(&thread, "stopped idle", |detail| {
            detail.summary.status == viz_app::protocol::ThreadStatus::Idle
                && detail.running_turn.is_none()
        })
        .await;
    let frame = app
        .wait_frame(|frame| frame.text.contains("newer draft kept"))
        .await;
    assert!(frame.text.contains("newer draft"));
    assert!(!frame.text.contains("recover steer"), "{}", frame.text);
    wait_draft_text(&client_config, &key, "newer draft").await;
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closing_tab_during_pending_steer_preserves_capture_without_restore() -> Result<()> {
    let mut daemon = TestDaemon::start("local").await;
    let gate_dir = tempdir().expect("gate tempdir");
    let gate = gate_dir.path().join("gate");
    let first_prompt = format!("steer-tool {}", gate.display());
    let thread = daemon
        .launch(&daemon.work.clone(), "SteerTabClose", Some(&first_prompt))
        .await;
    wait_until("steer tool open marker", || {
        let marker = gate.with_extension("tool_open");
        async move { marker.exists() }
    })
    .await;
    let root = tempdir().expect("client tempdir");
    let client_config = write_client_config(
        root.path(),
        &daemon.socket,
        &root.path().join("state"),
        None,
    );
    let key = DraftTarget::Thread(ThreadKey::new(EnvId::local(), thread.clone()));
    let mut app = TuiHarness::start(
        client_config.clone(),
        EnvId::local(),
        Some(thread.clone()),
        None,
        130,
        40,
    );
    app.wait_frame(|frame| frame.text.contains("Steer the running turn…"))
        .await;
    app.type_text("tab close steer");
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| {
        frame.text.contains("◆ Steering") && !frame.text.contains("tab close steer")
    })
    .await;
    daemon
        .wait_thread(&thread, "live steering status", |detail| {
            detail.summary.status == viz_app::protocol::ThreadStatus::Steering
        })
        .await;
    app.key_mod(KeyCode::Char('w'), KeyModifiers::CONTROL);
    app.wait_frame(|frame| frame.text.contains("Start a thread"))
        .await;
    sleep(Duration::from_millis(300)).await;
    assert!(
        !app.snapshot().contains("restored to draft"),
        "closing a tab must not restore an unresolved steer"
    );
    assert_eq!(load_drafts(&client_config).text(&key), "");

    let _written = fs::write(&gate, "go");
    daemon
        .wait_entry_text(&thread, "echo: tab close steer")
        .await;
    app.key_mod(KeyCode::Char('p'), KeyModifiers::CONTROL);
    app.wait_frame(|frame| frame.text.contains("Command palette"))
        .await;
    app.paste("SteerTabClose");
    app.key(KeyCode::Enter);
    let frame = app
        .wait_frame(|frame| {
            !frame.text.contains("Command palette") && frame.text.contains("SteerTabClose")
        })
        .await;
    assert!(!frame.text.contains("restored to draft"));
    assert_eq!(load_drafts(&client_config).text(&key), "");
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnecting_during_pending_steer_preserves_capture_without_restore() -> Result<()> {
    let mut daemon = TestDaemon::start("local").await;
    let gate_dir = tempdir().expect("gate tempdir");
    let gate = gate_dir.path().join("gate");
    let first_prompt = format!("steer-tool {}", gate.display());
    let thread = daemon
        .launch(&daemon.work.clone(), "SteerDisconnect", Some(&first_prompt))
        .await;
    wait_until("steer tool open marker", || {
        let marker = gate.with_extension("tool_open");
        async move { marker.exists() }
    })
    .await;
    let root = tempdir().expect("client tempdir");
    let proxy = Proxy::start(
        &daemon.socket,
        root.path(),
        ProxySpec {
            disconnect_next: Some(ProxyMethod::WaitTurn),
            ..ProxySpec::default()
        },
    );
    let client_config =
        write_client_config(root.path(), &proxy.socket, &root.path().join("state"), None);
    let key = DraftTarget::Thread(ThreadKey::new(EnvId::local(), thread.clone()));
    let mut app = TuiHarness::start(
        client_config.clone(),
        EnvId::local(),
        Some(thread.clone()),
        None,
        130,
        40,
    );
    app.wait_frame(|frame| frame.text.contains("Steer the running turn…"))
        .await;
    app.type_text("disconnect steer");
    app.key(KeyCode::Enter);
    timeout(PATIENCE, async {
        loop {
            if proxy
                .requests()
                .iter()
                .any(|request| matches!(request, Request::ThreadWaitTurn(_)))
            {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("steer watcher reached proxy before disconnect");
    daemon
        .wait_thread(&thread, "live steering status", |detail| {
            detail.summary.status == viz_app::protocol::ThreadStatus::Steering
        })
        .await;
    sleep(Duration::from_millis(500)).await;
    assert!(
        !app.snapshot().contains("restored to draft"),
        "a transient disconnect must not restore an unresolved steer"
    );
    assert_eq!(load_drafts(&client_config).text(&key), "");

    let _written = fs::write(&gate, "go");
    daemon
        .wait_entry_text(&thread, "echo: disconnect steer")
        .await;
    app.wait_frame(|frame| frame.text.contains("echo: disconnect steer"))
        .await;
    assert!(!app.snapshot().contains("restored to draft"));
    assert_eq!(load_drafts(&client_config).text(&key), "");
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnect_resumes_steer_watcher_and_recovers_discarded_prompt() -> Result<()> {
    let mut daemon = TestDaemon::start("local").await;
    let gate_dir = tempdir().expect("gate tempdir");
    let gate = gate_dir.path().join("gate");
    let first_prompt = format!("steer-tool {}", gate.display());
    let thread = daemon
        .launch(&daemon.work.clone(), "SteerReconnect", Some(&first_prompt))
        .await;
    wait_until("steer tool open marker", || {
        let marker = gate.with_extension("tool_open");
        async move { marker.exists() }
    })
    .await;
    let root = tempdir().expect("client tempdir");
    let proxy = Proxy::start(
        &daemon.socket,
        root.path(),
        ProxySpec {
            disconnect_next: Some(ProxyMethod::WaitTurn),
            ..ProxySpec::default()
        },
    );
    let client_config =
        write_client_config(root.path(), &proxy.socket, &root.path().join("state"), None);
    let key = DraftTarget::Thread(ThreadKey::new(EnvId::local(), thread.clone()));
    let mut app = TuiHarness::start(
        client_config.clone(),
        EnvId::local(),
        Some(thread.clone()),
        None,
        130,
        40,
    );
    app.wait_frame(|frame| frame.text.contains("Steer the running turn…"))
        .await;
    app.type_text("reconnect recover steer");
    app.key(KeyCode::Enter);
    timeout(PATIENCE, async {
        loop {
            let waits = proxy
                .requests()
                .iter()
                .filter(|request| matches!(request, Request::ThreadWaitTurn(_)))
                .count();
            if waits >= 1 {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("initial steer watcher reached proxy");
    timeout(PATIENCE, async {
        loop {
            let requests = proxy.requests();
            let waits = requests
                .iter()
                .filter(|request| matches!(request, Request::ThreadWaitTurn(_)))
                .count();
            let subscribes = requests
                .iter()
                .filter(|request| matches!(request, Request::ThreadSubscribe(_)))
                .count();
            if waits >= 2 && subscribes >= 2 {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("reconnect must resume the steer watcher and resubscribe the thread");
    app.wait_quiet().await;
    if !app.snapshot().contains("◆ Steering") {
        app.wait_frame(|frame| frame.text.contains("◆ Steering"))
            .await;
    }
    app.key(KeyCode::Esc);
    daemon
        .wait_thread(&thread, "stopped idle", |detail| {
            detail.summary.status == viz_app::protocol::ThreadStatus::Idle
                && detail.running_turn.is_none()
        })
        .await;
    app.wait_frame(|frame| {
        frame.text.contains("reconnect recover steer") && frame.text.contains("restored to draft")
    })
    .await;
    wait_draft_text(&client_config, &key, "reconnect recover steer").await;
    assert_eq!(
        daemon.prompt_texts(&thread).await,
        vec![first_prompt],
        "discarded steer must not appear as a committed prompt"
    );
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discarded_steer_error_surfaces_in_notice_and_restores_draft() -> Result<()> {
    let auth_dir = tempdir().expect("auth tempdir");
    let needs_auth = auth_dir.path().join("needs-auth.secret");
    fs::write(&needs_auth, "0")?;
    let mut daemon =
        TestDaemon::start_with_echo_env("local", &[("VIZ_MOCK_ACP_NEEDS_AUTH", &needs_auth)]).await;
    let gate_dir = tempdir().expect("gate tempdir");
    let gate = gate_dir.path().join("gate");
    let first_prompt = format!("steer-tool {}", gate.display());
    let thread = daemon
        .launch(&daemon.work.clone(), "SteerAuthError", Some(&first_prompt))
        .await;
    wait_until("steer tool open marker", || {
        let marker = gate.with_extension("tool_open");
        async move { marker.exists() }
    })
    .await;
    let root = tempdir().expect("client tempdir");
    let client_config = write_client_config(
        root.path(),
        &daemon.socket,
        &root.path().join("state"),
        None,
    );
    let key = DraftTarget::Thread(ThreadKey::new(EnvId::local(), thread.clone()));
    let mut app = TuiHarness::start(
        client_config.clone(),
        EnvId::local(),
        Some(thread.clone()),
        None,
        190,
        44,
    );
    app.wait_frame(|frame| frame.text.contains("Steer the running turn…"))
        .await;
    app.type_text("auth blocked steer");
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| {
        frame.text.contains("◆ Steering") && !frame.text.contains("auth blocked steer")
    })
    .await;
    daemon
        .wait_thread(&thread, "live steering status", |detail| {
            detail.summary.status == viz_app::protocol::ThreadStatus::Steering
        })
        .await;
    fs::write(&needs_auth, "1")?;
    let _harnesses = daemon.refresh_harnesses().await;
    fs::write(&gate, "go")?;
    daemon
        .wait_thread(&thread, "stopped idle", |detail| {
            detail.summary.status == viz_app::protocol::ThreadStatus::Idle
                && detail.running_turn.is_none()
        })
        .await;
    let frame = app
        .wait_frame(|frame| {
            frame.text.contains("auth blocked steer")
                && frame.text.contains("could not start steer turn")
                && frame.text.contains("Authentication required")
        })
        .await;
    assert!(frame.text.contains("auth blocked steer"));
    wait_draft_text(&client_config, &key, "auth blocked steer").await;
    assert_eq!(
        daemon.prompt_texts(&thread).await,
        vec![first_prompt],
        "discarded steer must not appear as a committed prompt"
    );
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_restart_discards_pending_steer_and_restores_draft() -> Result<()> {
    let mut daemon = TestDaemon::start("local").await;
    let gate_dir = tempdir().expect("gate tempdir");
    let gate = gate_dir.path().join("gate");
    let first_prompt = format!("steer-tool {}", gate.display());
    let thread = daemon
        .launch(&daemon.work.clone(), "SteerRestart", Some(&first_prompt))
        .await;
    wait_until("steer tool open marker", || {
        let marker = gate.with_extension("tool_open");
        async move { marker.exists() }
    })
    .await;
    let root = tempdir().expect("client tempdir");
    let client_config = write_client_config(
        root.path(),
        &daemon.socket,
        &root.path().join("state"),
        None,
    );
    let key = DraftTarget::Thread(ThreadKey::new(EnvId::local(), thread.clone()));
    let mut app = TuiHarness::start(
        client_config.clone(),
        EnvId::local(),
        Some(thread.clone()),
        None,
        130,
        40,
    );
    app.wait_frame(|frame| frame.text.contains("Steer the running turn…"))
        .await;
    app.type_text("restart recover steer");
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| {
        frame.text.contains("◆ Steering") && !frame.text.contains("restart recover steer")
    })
    .await;
    daemon
        .wait_thread(&thread, "live steering status", |detail| {
            detail.summary.status == viz_app::protocol::ThreadStatus::Steering
        })
        .await;
    daemon.restart().await;
    daemon.wait_connected().await;
    let frame = app
        .wait_frame(|frame| {
            frame.text.contains("restart recover steer") && frame.text.contains("restored to draft")
        })
        .await;
    assert!(frame.text.contains("restart recover steer"));
    wait_draft_text(&client_config, &key, "restart recover steer").await;
    assert_eq!(
        daemon.prompt_texts(&thread).await,
        vec![first_prompt],
        "daemon restart must not persist the discarded pending steer"
    );
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn offline_startup_reconnect_closes_missing_pending_tab() -> Result<()> {
    let mut daemon = TestDaemon::start("local").await;
    let missing = ThreadId::new();
    let root = tempdir().expect("client tempdir");
    let proxy_socket = root.path().join("proxy.sock");
    let client_config =
        write_client_config(root.path(), &proxy_socket, &root.path().join("state"), None);
    let mut app = TuiHarness::start(
        client_config.clone(),
        EnvId::local(),
        Some(missing),
        None,
        140,
        42,
    );
    app.wait_frame(|frame| frame.text.contains("Type a message…"))
        .await;
    let _proxy = Proxy::start(&daemon.socket, root.path(), ProxySpec::default());
    let frame = app
        .wait_frame(|frame| {
            frame.text.contains("no longer exists") && frame.text.contains("Start a thread")
        })
        .await;
    assert!(frame.text.contains("Start a thread"));
    assert!(!frame.text.contains("Type a message…"));
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reopen_after_failed_recovery_resubscribe_reloads_unloaded_tab() -> Result<()> {
    let mut daemon = TestDaemon::start("local").await;
    let thread = daemon
        .launch(
            &daemon.work.clone(),
            "UnloadedRecover",
            Some("loaded prompt"),
        )
        .await;
    daemon.wait_prompts(&thread, 1).await;
    let root = tempdir().expect("client tempdir");
    let proxy = Proxy::start(
        &daemon.socket,
        root.path(),
        ProxySpec {
            disconnect_next: Some(ProxyMethod::Send),
            ..ProxySpec::default()
        },
    );
    let client_config =
        write_client_config(root.path(), &proxy.socket, &root.path().join("state"), None);
    let mut app = TuiHarness::start(
        client_config,
        EnvId::local(),
        Some(thread.clone()),
        None,
        130,
        40,
    );
    app.wait_frame(|frame| frame.text.contains("loaded prompt"))
        .await;
    proxy.fail_next_subscribe(1);
    app.paste("trigger reconnect");
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| {
        frame.text.contains("resubscribing thread") && !frame.text.contains("loaded prompt")
    })
    .await;
    assert!(
        proxy
            .requests()
            .iter()
            .filter(|request| matches!(request, Request::ThreadSubscribe(_)))
            .count()
            >= 2,
        "recovery must attempt a resubscribe"
    );

    app.key_mod(KeyCode::Char('p'), KeyModifiers::CONTROL);
    app.wait_frame(|frame| frame.text.contains("Command palette"))
        .await;
    app.paste("UnloadedRecover");
    app.wait_frame(|frame| frame.text.contains("UnloadedRecover"))
        .await;
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| {
        frame.text.contains("loaded prompt") && !frame.text.contains("Command palette")
    })
    .await;
    assert!(
        proxy
            .requests()
            .iter()
            .filter(|request| matches!(request, Request::ThreadSubscribe(_)))
            .count()
            >= 3,
        "reopening an unloaded tab must resubscribe it"
    );
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}
