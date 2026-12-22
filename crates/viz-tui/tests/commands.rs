//! Real-daemon TUI workflows for slash commands, attachments, `@` mentions,
//! catalog pickers, and new-thread pending settings.
#![expect(
    clippy::panic,
    clippy::too_many_lines,
    reason = "integration scenarios drive the real TUI runtime and daemon end to end"
)]

mod support;

use std::{fs, path::Path, time::Duration};

use anyhow::Result;
use crossterm::event::{KeyCode, KeyModifiers};
use support::{
    PATIENCE, Proxy, ProxySpec, TestDaemon, TuiHarness, load_drafts, proxy::ProxyMethod,
    write_client_config,
};
use tempfile::tempdir;
use tokio::time::{sleep, timeout};
use viz_app::{
    Drafts, EnvId, ThreadKey,
    protocol::{
        EntryData, Knowledge, MAX_ATTACHMENT_BYTES, OptionValue, Request, ThreadSettings,
        ThreadStatus, methods,
    },
};

async fn wait_drafts<F>(client_config: &Path, label: &str, mut predicate: F)
where
    F: FnMut(&Drafts) -> bool,
{
    timeout(PATIENCE, async {
        loop {
            let drafts = load_drafts(client_config);
            if predicate(&drafts) {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for drafts state: {label}"));
}

async fn wait_prompt_attachment(
    daemon: &TestDaemon,
    thread: &viz_app::protocol::ThreadId,
    name: &str,
) {
    timeout(PATIENCE, async {
        loop {
            let found = daemon.entries(thread).await.into_iter().any(|entry| {
                matches!(
                    entry.data,
                    EntryData::Prompt { ref attachments, .. }
                        if attachments.iter().any(|attachment| attachment.name == name)
                )
            });
            if found {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("timed out waiting for prompt attachment");
}

async fn wait_catalog_thinking(daemon: &TestDaemon, harness_id: &str, model: &str) {
    timeout(PATIENCE, async {
        loop {
            let harnesses = daemon.harnesses().await;
            let known = harnesses.iter().any(|harness| {
                harness.id == harness_id
                    && matches!(harness.model_thinking.get(model), Some(Knowledge::Known(_)))
            });
            if known {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("timed out waiting for thinking catalog discovery");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_command_attaches_sends_and_clears_draft_chips() -> Result<()> {
    let mut daemon = TestDaemon::start("local").await;
    let thread = daemon.launch(&daemon.work.clone(), "Attach", None).await;
    let key = ThreadKey::new(EnvId::local(), thread.clone());
    let root = tempdir().expect("client tempdir");
    let client_config = write_client_config(
        root.path(),
        &daemon.socket,
        &root.path().join("state"),
        None,
    );
    let file = daemon.work.join("notes.txt");
    fs::write(&file, "hello attach")?;
    let mut app = TuiHarness::start(
        client_config.clone(),
        EnvId::local(),
        Some(thread.clone()),
        None,
        140,
        42,
    );
    app.wait_frame(|frame| frame.text.contains("Type a message…"))
        .await;

    app.paste(&format!("/attach {}", file.display()));
    app.wait_frame(|frame| frame.text.contains("/attach")).await;
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| frame.text.contains("notes.txt") && frame.text.contains("12 B"))
        .await;
    wait_drafts(&client_config, "attached", |drafts| {
        drafts.attachments(&key).len() == 1
    })
    .await;

    app.key(KeyCode::Enter);
    wait_prompt_attachment(&daemon, &thread, "notes.txt").await;
    wait_drafts(&client_config, "cleared on ack", |drafts| {
        drafts.attachments(&key).is_empty() && drafts.text(&key).is_empty()
    })
    .await;

    let missing = daemon.work.join("missing.bin");
    app.paste(&format!("/attach {}", missing.display()));
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| frame.text.contains("attach:") && frame.text.contains("not found"))
        .await;
    let drafts = load_drafts(&client_config);
    assert_eq!(drafts.attachments(&key).len(), 0);

    app.paste(&format!("/attach {}", daemon.work.display()));
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| frame.text.contains("is a directory"))
        .await;
    assert_eq!(load_drafts(&client_config).attachments(&key).len(), 0);

    #[cfg(unix)]
    {
        let fifo = daemon.work.join("blocked.fifo");
        let status = std::process::Command::new("mkfifo").arg(&fifo).status()?;
        assert!(status.success(), "create fifo fixture");
        app.paste(&format!("/attach {}", fifo.display()));
        app.key(KeyCode::Enter);
        app.wait_frame(|frame| frame.text.contains("is not a regular file"))
            .await;
        assert_eq!(load_drafts(&client_config).attachments(&key).len(), 0);
        if Path::new("/dev/zero").exists() {
            app.paste("/attach /dev/zero");
            app.key(KeyCode::Enter);
            app.wait_frame(|frame| {
                frame.text.contains("/dev/zero") && frame.text.contains("is not a regular file")
            })
            .await;
            assert_eq!(load_drafts(&client_config).attachments(&key).len(), 0);
        }
    }

    let oversized = daemon.work.join("oversized.bin");
    let file = fs::File::create(&oversized)?;
    file.set_len(MAX_ATTACHMENT_BYTES + 1)?;
    app.paste(&format!("/attach {}", oversized.display()));
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| {
        frame.text.contains("attach:")
            && frame.text.contains("exceeds the")
            && frame.text.contains("attachment limit")
    })
    .await;
    assert_eq!(load_drafts(&client_config).attachments(&key).len(), 0);
    assert!(daemon.prompt_texts(&thread).await.len() <= 1);

    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mention_popup_browses_real_files_and_inserts_selected_path() -> Result<()> {
    let mut daemon = TestDaemon::start("local").await;
    fs::write(daemon.work.join("hello.rs"), "fn main() {}\n")?;
    let thread = daemon
        .launch(&daemon.work.clone(), "Mention target", None)
        .await;
    let key = ThreadKey::new(EnvId::local(), thread.clone());
    let root = tempdir().expect("client tempdir");
    let proxy = Proxy::start(&daemon.socket, root.path(), ProxySpec::default());
    let client_config =
        write_client_config(root.path(), &proxy.socket, &root.path().join("state"), None);
    let mut app = TuiHarness::start(
        client_config.clone(),
        EnvId::local(),
        Some(thread.clone()),
        None,
        140,
        42,
    );
    app.wait_frame(|frame| frame.text.contains("Type a message…"))
        .await;
    app.type_text("@hello");
    app.wait_frame(|frame| frame.text.contains("Mentions") && frame.text.contains("hello.rs"))
        .await;
    let canonical_work = daemon.work.canonicalize()?;
    assert!(proxy.requests().iter().any(|request| matches!(
        request,
        Request::FileBrowse(methods::FileBrowse { root, .. })
            if Path::new(root) == canonical_work.as_path()
                || Path::new(root) == daemon.work.as_path()
    )));
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| frame.text.contains("@hello.rs"))
        .await;
    wait_drafts(&client_config, "mention saved", |drafts| {
        drafts.text(&key) == "@hello.rs "
    })
    .await;
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pickers_update_thread_persist_options_refresh_catalog_and_surface_errors() -> Result<()> {
    let mut daemon = TestDaemon::start("local").await;
    let thread = daemon
        .launch(&daemon.work.clone(), "Pickers", Some("seed"))
        .await;
    daemon.wait_entry_text(&thread, "echo: seed").await;
    daemon
        .wait_thread(&thread, "seed idle", |detail| {
            detail.summary.status == ThreadStatus::Idle && detail.running_turn.is_none()
        })
        .await;
    let root = tempdir().expect("client tempdir");
    let proxy = Proxy::start(
        &daemon.socket,
        root.path(),
        ProxySpec {
            update_failures: 1,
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
        140,
        42,
    );
    app.wait_frame(|frame| frame.text.contains("Type a message…"))
        .await;

    app.paste("/model");
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| frame.text.contains("Choose model") && frame.text.contains("Deep"))
        .await;
    app.type_text("Deep");
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| frame.text.contains("injected update rejection"))
        .await;
    let unchanged = daemon.thread(&thread).await;
    assert_eq!(unchanged.summary.settings.model, None);

    app.paste("/model");
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| frame.text.contains("Choose model"))
        .await;
    app.type_text("Deep");
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| frame.text.contains("settings updated"))
        .await;
    daemon
        .wait_thread(&thread, "model deep", |detail| {
            detail.summary.settings.model.as_deref() == Some("deep")
        })
        .await;

    app.paste("settings");
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| {
        frame
            .text
            .contains("echo: mode=full-access model=deep thinking=high")
    })
    .await;
    daemon
        .wait_thread(&thread, "deep turn idle", |detail| {
            detail.summary.status == ThreadStatus::Idle && detail.running_turn.is_none()
        })
        .await;
    wait_catalog_thinking(&daemon, "echo", "deep").await;
    sleep(Duration::from_millis(120)).await;

    app.paste("/thinking");
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| frame.text.contains("Thinking level") && frame.text.contains("Low"))
        .await;
    app.type_text("Low");
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| frame.text.contains("settings updated"))
        .await;
    daemon
        .wait_thread(&thread, "thinking low", |detail| {
            detail.summary.settings.thinking.as_deref() == Some("low")
        })
        .await;

    app.key_mod(KeyCode::Char('o'), KeyModifiers::ALT);
    app.wait_frame(|frame| {
        frame.text.contains("Custom options")
            && frame.text.contains("Speed")
            && frame.text.contains("Verbose")
    })
    .await;
    app.type_text("Speed");
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| frame.text.contains("Option value") && frame.text.contains("Fast"))
        .await;
    app.type_text("Fast");
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| frame.text.contains("settings updated"))
        .await;
    app.key(KeyCode::Esc);
    wait_thread_options(&daemon, &thread, |options| {
        options.get("speed") == Some(&OptionValue::Select("fast".into()))
    })
    .await;
    sleep(Duration::from_millis(120)).await;

    app.key_mod(KeyCode::Char('o'), KeyModifiers::ALT);
    app.wait_frame(|frame| frame.text.contains("Custom options"))
        .await;
    app.type_text("Verbose");
    app.key(KeyCode::Enter);
    app.key(KeyCode::Esc);
    wait_thread_options(&daemon, &thread, |options| {
        options.get("verbose") == Some(&OptionValue::Boolean(true))
            && options.get("speed") == Some(&OptionValue::Select("fast".into()))
    })
    .await;

    app.key_mod(KeyCode::Char('p'), KeyModifiers::CONTROL);
    app.wait_frame(|frame| frame.text.contains("Command palette"))
        .await;
    app.type_text("Refresh catalog");
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| frame.text.contains("catalog refreshed"))
        .await;
    assert!(
        proxy
            .requests()
            .iter()
            .any(|request| matches!(request, Request::HarnessesRefresh(_)))
    );

    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}

async fn wait_thread_options<F>(
    daemon: &TestDaemon,
    thread: &viz_app::protocol::ThreadId,
    predicate: F,
) where
    F: Fn(&std::collections::BTreeMap<String, OptionValue>) -> bool + Send + Sync,
{
    timeout(PATIENCE, async {
        loop {
            let detail = daemon.thread(thread).await;
            if predicate(&detail.summary.settings.options) {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("timed out waiting for thread options");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_thread_composer_applies_pending_settings_on_launch() -> Result<()> {
    let mut daemon = TestDaemon::start("local").await;
    let warm = daemon
        .launch(&daemon.work.clone(), "Warm", Some("warm"))
        .await;
    daemon.wait_entry_text(&warm, "echo: warm").await;
    daemon
        .wait_thread(&warm, "warm idle", |detail| {
            detail.summary.status == ThreadStatus::Idle && detail.running_turn.is_none()
        })
        .await;
    daemon
        .update_settings(
            &warm,
            ThreadSettings {
                model: Some("deep".into()),
                thinking: Some("low".into()),
                ..ThreadSettings::default()
            },
        )
        .await;
    wait_catalog_thinking(&daemon, "echo", "deep").await;

    let root = tempdir().expect("client tempdir");
    let client_config = write_client_config(
        root.path(),
        &daemon.socket,
        &root.path().join("state"),
        None,
    );
    let mut app = TuiHarness::start(client_config, EnvId::local(), None, None, 140, 42);
    app.wait_frame(|frame| {
        frame.text.contains("Start a thread")
            && frame.text.contains("new thread · echo · echo · auto")
    })
    .await;

    app.paste("/model");
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| frame.text.contains("Choose model"))
        .await;
    app.type_text("Deep");
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| frame.text.contains("new thread · echo · deep"))
        .await;

    app.paste("/thinking");
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| frame.text.contains("Thinking level") && frame.text.contains("Low"))
        .await;
    app.type_text("Low");
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| frame.text.contains("new thread · echo · deep · low"))
        .await;

    app.paste("launch with pending settings");
    app.key(KeyCode::Enter);
    let keys = daemon.wait_thread_count(2).await;
    let new_key = keys
        .into_iter()
        .find(|key| key.id != warm)
        .expect("new thread key");
    daemon
        .wait_thread(&new_key.id, "configured new thread", |detail| {
            detail.summary.settings.model.as_deref() == Some("deep")
                && detail.summary.settings.thinking.as_deref() == Some("low")
        })
        .await;
    app.wait_frame(|frame| frame.text.contains("echo: launch with pending settings"))
        .await;
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rapid_picker_selections_serialize_and_both_survive() -> Result<()> {
    let mut daemon = TestDaemon::start("local").await;
    let thread = daemon
        .launch(&daemon.work.clone(), "Delayed updates", Some("seed"))
        .await;
    daemon.wait_entry_text(&thread, "echo: seed").await;
    daemon
        .wait_thread(&thread, "seed idle", |detail| {
            detail.summary.status == ThreadStatus::Idle && detail.running_turn.is_none()
        })
        .await;
    let root = tempdir().expect("client tempdir");
    let proxy = Proxy::start(&daemon.socket, root.path(), ProxySpec::default());
    let (gate_tx, gate_rx) = tokio::sync::watch::channel(false);
    proxy.hold_request_next(ProxyMethod::Update, gate_rx);
    let client_config =
        write_client_config(root.path(), &proxy.socket, &root.path().join("state"), None);
    let mut app = TuiHarness::start(
        client_config,
        EnvId::local(),
        Some(thread.clone()),
        None,
        140,
        42,
    );
    app.wait_frame(|frame| frame.text.contains("Type a message…"))
        .await;

    app.paste("/model");
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| frame.text.contains("Choose model"))
        .await;
    app.type_text("Deep");
    app.key(KeyCode::Enter);
    timeout(PATIENCE, async {
        loop {
            if proxy.requests().iter().any(|request| {
                matches!(
                    request,
                    Request::ThreadUpdate(update)
                        if update.settings.is_some()
                            || !matches!(update.harness, viz_app::protocol::Patch::Unchanged)
                )
            }) {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("first update request reached proxy");

    app.key_mod(KeyCode::Char('o'), KeyModifiers::ALT);
    app.wait_frame(|frame| frame.text.contains("Custom options"))
        .await;
    app.type_text("Verbose");
    app.key(KeyCode::Enter);
    app.key(KeyCode::Esc);
    sleep(Duration::from_millis(120)).await;
    let update_requests = |proxy: &Proxy| {
        proxy
            .requests()
            .iter()
            .filter(|request| {
                matches!(
                    request,
                    Request::ThreadUpdate(update)
                        if update.settings.is_some()
                            || !matches!(update.harness, viz_app::protocol::Patch::Unchanged)
                )
            })
            .count()
    };
    assert_eq!(
        update_requests(&proxy),
        1,
        "rapid second selection is queued behind the in-flight update"
    );

    let _ignored = gate_tx.send(true);
    wait_thread_options(&daemon, &thread, |options| {
        options.get("verbose") == Some(&OptionValue::Boolean(true))
    })
    .await;
    let detail = daemon.thread(&thread).await;
    assert_eq!(detail.summary.settings.model.as_deref(), Some("deep"));
    assert_eq!(
        detail.summary.settings.options.get("verbose"),
        Some(&OptionValue::Boolean(true))
    );
    timeout(PATIENCE, async {
        loop {
            if update_requests(&proxy) == 2 {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("queued update reached the wire");
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_action_preserves_non_local_slash_draft() -> Result<()> {
    let mut daemon = TestDaemon::start("local").await;
    let thread = daemon
        .launch(&daemon.work.clone(), "Slash attach", None)
        .await;
    let key = ThreadKey::new(EnvId::local(), thread.clone());
    let root = tempdir().expect("client tempdir");
    let client_config = write_client_config(
        root.path(),
        &daemon.socket,
        &root.path().join("state"),
        None,
    );
    let file = daemon.work.join("notes.txt");
    fs::write(&file, "hello")?;
    let mut app = TuiHarness::start(
        client_config.clone(),
        EnvId::local(),
        Some(thread.clone()),
        None,
        140,
        42,
    );
    app.wait_frame(|frame| {
        frame.text.contains("Type a message…") && frame.text.contains("1/1 online")
    })
    .await;
    app.paste("/compact review the changes");
    app.wait_frame(|frame| frame.text.contains("/compact review the changes"))
        .await;
    wait_drafts(&client_config, "slash draft saved", |drafts| {
        drafts.text(&key) == "/compact review the changes"
    })
    .await;

    app.key_mod(KeyCode::Char('a'), KeyModifiers::ALT);
    app.wait_frame(|frame| frame.text.contains("/attach "))
        .await;
    app.key_mod(KeyCode::Char('a'), KeyModifiers::ALT);
    app.key_mod(KeyCode::Char('a'), KeyModifiers::ALT);
    app.type_text(&file.display().to_string());
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| {
        frame.text.contains("/compact review the changes")
            && frame.text.contains("📎")
            && frame.text.contains("notes.txt")
    })
    .await;
    wait_drafts(
        &client_config,
        "slash draft and attachment kept",
        |drafts| {
            drafts.text(&key) == "/compact review the changes"
                && drafts.attachments(&key).len() == 1
        },
    )
    .await;
    assert_eq!(daemon.prompt_texts(&thread).await.len(), 0);
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delayed_harness_switch_survives_model_selection_while_inflight() -> Result<()> {
    let mut daemon = TestDaemon::start_with_codex("local").await;
    let thread = daemon
        .launch(&daemon.work.clone(), "Harness switch", Some("seed"))
        .await;
    daemon.wait_entry_text(&thread, "echo: seed").await;
    daemon
        .wait_thread(&thread, "seed idle", |detail| {
            detail.summary.status == ThreadStatus::Idle && detail.running_turn.is_none()
        })
        .await;
    let root = tempdir().expect("client tempdir");
    let proxy = Proxy::start(&daemon.socket, root.path(), ProxySpec::default());
    let (gate_tx, gate_rx) = tokio::sync::watch::channel(false);
    proxy.hold_request_next(ProxyMethod::Update, gate_rx);
    let client_config =
        write_client_config(root.path(), &proxy.socket, &root.path().join("state"), None);
    let mut app = TuiHarness::start(
        client_config,
        EnvId::local(),
        Some(thread.clone()),
        None,
        140,
        42,
    );
    app.wait_frame(|frame| frame.text.contains("Type a message…"))
        .await;

    app.paste("/model");
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| frame.text.contains("Choose model"))
        .await;
    app.type_text("Deep");
    app.key(KeyCode::Enter);
    timeout(PATIENCE, async {
        loop {
            if proxy.requests().iter().any(|request| {
                matches!(
                    request,
                    Request::ThreadUpdate(update)
                        if update.settings.is_some()
                            || !matches!(update.harness, viz_app::protocol::Patch::Unchanged)
                )
            }) {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("first update request reached proxy");

    app.key_mod(KeyCode::Char('h'), KeyModifiers::ALT);
    app.wait_frame(|frame| frame.text.contains("Choose harness") && frame.text.contains("Codex"))
        .await;
    app.type_text("Codex");
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| !frame.text.contains("Choose harness"))
        .await;
    app.paste("/model");
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| frame.text.contains("Choose model"))
        .await;
    app.type_text("Deep");
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| !frame.text.contains("Choose model"))
        .await;
    sleep(Duration::from_millis(120)).await;
    let update_requests = |proxy: &Proxy| {
        proxy
            .requests()
            .iter()
            .filter(|request| {
                matches!(
                    request,
                    Request::ThreadUpdate(update)
                        if update.settings.is_some()
                            || !matches!(update.harness, viz_app::protocol::Patch::Unchanged)
                )
            })
            .count()
    };
    assert_eq!(
        update_requests(&proxy),
        1,
        "harness switch and model selection queue behind the in-flight update"
    );

    let _ignored = gate_tx.send(true);
    daemon
        .wait_thread(&thread, "harness codex with model deep", |detail| {
            detail.summary.harness.as_deref() == Some("codex")
                && detail.summary.settings.model.as_deref() == Some("deep")
        })
        .await;
    timeout(PATIENCE, async {
        loop {
            if update_requests(&proxy) == 2 {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("queued harness update reached the wire");
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn submit_and_fork_wait_for_inflight_settings_update() -> Result<()> {
    let mut daemon = TestDaemon::start("local").await;
    let thread = daemon
        .launch(&daemon.work.clone(), "Delayed settings", None)
        .await;
    let root = tempdir().expect("client tempdir");
    let proxy = Proxy::start(&daemon.socket, root.path(), ProxySpec::default());
    let (gate_tx, gate_rx) = tokio::sync::watch::channel(false);
    proxy.hold_request_next(ProxyMethod::Update, gate_rx);
    let client_config =
        write_client_config(root.path(), &proxy.socket, &root.path().join("state"), None);
    let mut app = TuiHarness::start(
        client_config,
        EnvId::local(),
        Some(thread.clone()),
        None,
        140,
        42,
    );
    app.wait_frame(|frame| frame.text.contains("Type a message…"))
        .await;
    app.paste("/model");
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| frame.text.contains("Choose model"))
        .await;
    app.type_text("Deep");
    app.key(KeyCode::Enter);
    timeout(PATIENCE, async {
        loop {
            if proxy.requests().iter().any(|request| {
                matches!(
                    request,
                    Request::ThreadUpdate(update)
                        if update.settings.is_some()
                            || !matches!(update.harness, viz_app::protocol::Patch::Unchanged)
                )
            }) {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("settings update reached proxy");

    app.type_text("waiting prompt");
    app.wait_frame(|frame| frame.text.contains("waiting prompt"))
        .await;
    app.key(KeyCode::Enter);
    sleep(Duration::from_millis(150)).await;
    assert!(
        !proxy
            .requests()
            .iter()
            .any(|request| matches!(request, Request::ThreadSend(_))),
        "submit must not race an unresolved thread.update"
    );
    let blocked = app
        .wait_frame(|frame| {
            frame.text.contains("Applying settings…") && frame.text.contains("waiting prompt")
        })
        .await;
    assert!(blocked.text.contains("waiting prompt"));
    app.key_mod(KeyCode::Char('f'), KeyModifiers::ALT);
    sleep(Duration::from_millis(150)).await;
    let fork_blocked = app
        .wait_frame(|frame| {
            frame.text.contains("Applying settings…") && !frame.text.contains("Fork thread")
        })
        .await;
    assert!(!fork_blocked.text.contains("Fork thread"));

    let _ignored = gate_tx.send(true);
    app.wait_frame(|frame| frame.text.contains("settings updated"))
        .await;
    app.key(KeyCode::Enter);
    daemon.wait_prompts(&thread, 1).await;
    assert_eq!(daemon.prompt_texts(&thread).await, vec!["waiting prompt"]);
    let sends = proxy
        .requests()
        .iter()
        .filter(|request| matches!(request, Request::ThreadSend(_)))
        .count();
    assert_eq!(sends, 1, "only the post-settings submit reached the wire");
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slash_command_backspace_never_overwrites_saved_draft_on_disk() -> Result<()> {
    let mut daemon = TestDaemon::start("local").await;
    let thread = daemon
        .launch(&daemon.work.clone(), "Slash backspace", None)
        .await;
    let key = ThreadKey::new(EnvId::local(), thread.clone());
    let root = tempdir().expect("client tempdir");
    let client_config = write_client_config(
        root.path(),
        &daemon.socket,
        &root.path().join("state"),
        None,
    );
    let mut app = TuiHarness::start(
        client_config.clone(),
        EnvId::local(),
        Some(thread.clone()),
        None,
        140,
        42,
    );
    app.wait_frame(|frame| frame.text.contains("Type a message…"))
        .await;
    app.type_text("saved draft");
    wait_drafts(&client_config, "saved base", |drafts| {
        drafts.text(&key) == "saved draft"
    })
    .await;

    app.key_mod(KeyCode::Char('a'), KeyModifiers::ALT);
    app.wait_frame(|frame| frame.text.contains("/attach "))
        .await;
    app.key(KeyCode::Backspace);
    app.key(KeyCode::Backspace);
    app.wait_frame(|frame| frame.text.contains("/attac")).await;
    sleep(Duration::from_millis(400)).await;
    assert_eq!(
        load_drafts(&client_config).text(&key),
        "saved draft",
        "backspacing a local slash command must not persist the partial command"
    );
    app.key(KeyCode::Esc);
    app.wait_frame(|frame| frame.text.contains("saved draft") && !frame.text.contains("/attac"))
        .await;
    assert_eq!(load_drafts(&client_config).text(&key), "saved draft");
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn partial_slash_command_never_submits_or_wipes_saved_draft() -> Result<()> {
    let mut daemon = TestDaemon::start("local").await;
    let thread = daemon
        .launch(&daemon.work.clone(), "Partial slash", None)
        .await;
    let key = ThreadKey::new(EnvId::local(), thread.clone());
    let root = tempdir().expect("client tempdir");
    let client_config = write_client_config(
        root.path(),
        &daemon.socket,
        &root.path().join("state"),
        None,
    );
    let mut app = TuiHarness::start(
        client_config.clone(),
        EnvId::local(),
        Some(thread.clone()),
        None,
        140,
        42,
    );
    app.wait_frame(|frame| frame.text.contains("Type a message…"))
        .await;
    app.type_text("saved draft");
    wait_drafts(&client_config, "saved base", |drafts| {
        drafts.text(&key) == "saved draft"
    })
    .await;

    app.key_mod(KeyCode::Char('a'), KeyModifiers::ALT);
    app.wait_frame(|frame| frame.text.contains("/attach "))
        .await;
    app.key(KeyCode::Backspace);
    app.key(KeyCode::Backspace);
    app.wait_frame(|frame| frame.text.contains("/attac")).await;
    app.key_mod(KeyCode::Char('m'), KeyModifiers::ALT);
    app.wait_frame(|frame| frame.text.contains("Choose model"))
        .await;
    app.key(KeyCode::Esc);
    app.wait_frame(|frame| !frame.text.contains("Choose model"))
        .await;
    app.key(KeyCode::Enter);
    let blocked = app
        .wait_frame(|frame| frame.text.contains("unrecognized command"))
        .await;
    assert!(blocked.text.contains("/attac"));
    sleep(Duration::from_millis(150)).await;
    assert!(
        daemon.prompt_texts(&thread).await.is_empty(),
        "partial slash command must not submit the hidden saved draft"
    );
    let drafts = load_drafts(&client_config);
    assert_eq!(drafts.text(&key), "saved draft");
    app.key(KeyCode::Esc);
    app.wait_frame(|frame| frame.text.contains("saved draft") && !frame.text.contains("/attac"))
        .await;

    app.key_mod(KeyCode::Char('a'), KeyModifiers::ALT);
    app.wait_frame(|frame| frame.text.contains("/attach "))
        .await;
    for _ in 0.."/attach ".len() {
        app.key(KeyCode::Backspace);
    }
    app.wait_frame(|frame| frame.text.contains("saved draft") && !frame.text.contains("/attach"))
        .await;
    sleep(Duration::from_millis(300)).await;
    assert_eq!(
        load_drafts(&client_config).text(&key),
        "saved draft",
        "backspacing through the final slash must restore rather than wipe the draft"
    );
    assert_eq!(daemon.prompt_texts(&thread).await, Vec::<String>::new());
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_new_prompt_after_tab_switch_saves_to_new_thread_draft() -> Result<()> {
    let mut daemon = TestDaemon::start("local").await;
    let first = daemon.launch(&daemon.work.clone(), "First tab", None).await;
    let _second = daemon
        .launch(&daemon.work.clone(), "Second tab", None)
        .await;
    let root = tempdir().expect("client tempdir");
    let proxy = Proxy::start(
        &daemon.socket,
        root.path(),
        ProxySpec {
            launch_failures: 1,
            ..ProxySpec::default()
        },
    );
    let (gate_tx, gate_rx) = tokio::sync::watch::channel(false);
    proxy.hold_request_next(ProxyMethod::Launch, gate_rx);
    let client_config =
        write_client_config(root.path(), &proxy.socket, &root.path().join("state"), None);
    let mut app = TuiHarness::start(
        client_config.clone(),
        EnvId::local(),
        Some(first.clone()),
        None,
        140,
        42,
    );
    app.wait_frame(|frame| frame.text.contains("Type a message…"))
        .await;
    app.paste("/new recover this launch");
    app.wait_frame(|frame| frame.text.contains("/new recover this launch"))
        .await;
    app.key(KeyCode::Enter);
    timeout(PATIENCE, async {
        loop {
            if proxy
                .requests()
                .iter()
                .any(|request| matches!(request, Request::ThreadLaunch(_)))
            {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("launch reached proxy");
    app.key_mod(KeyCode::Char('p'), KeyModifiers::CONTROL);
    app.wait_frame(|frame| frame.text.contains("Command palette"))
        .await;
    app.paste("Second tab");
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| {
        !frame.text.contains("Command palette") && frame.text.contains("Second tab")
    })
    .await;
    let _ignored = gate_tx.send(true);
    let frame = app
        .wait_frame(|frame| {
            frame.text.contains("prompt saved in new-thread draft")
                && frame.text.contains("Second tab")
        })
        .await;
    assert!(frame.text.contains("Second tab"));
    timeout(PATIENCE, async {
        loop {
            if load_drafts(&client_config).new_text(&EnvId::local()) == "/new recover this launch" {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("failed new prompt saved into new-thread draft");
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_new_prompt_syncs_visible_new_thread_composer_and_submits_once() -> Result<()> {
    let mut daemon = TestDaemon::start("local").await;
    let root = tempdir().expect("client tempdir");
    let proxy = Proxy::start(
        &daemon.socket,
        root.path(),
        ProxySpec {
            launch_failures: 1,
            ..ProxySpec::default()
        },
    );
    let (gate_tx, gate_rx) = tokio::sync::watch::channel(false);
    proxy.hold_request_next(ProxyMethod::Launch, gate_rx);
    let client_config =
        write_client_config(root.path(), &proxy.socket, &root.path().join("state"), None);
    let mut app = TuiHarness::start(client_config.clone(), EnvId::local(), None, None, 140, 42);
    app.wait_frame(|frame| {
        frame.text.contains("Start a thread") && frame.text.contains("1/1 online")
    })
    .await;
    app.paste("/new first prompt");
    app.wait_frame(|frame| frame.text.contains("/new first prompt"))
        .await;
    app.key(KeyCode::Enter);
    timeout(PATIENCE, async {
        loop {
            if proxy
                .requests()
                .iter()
                .any(|request| matches!(request, Request::ThreadLaunch(_)))
            {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("launch reached proxy");
    app.wait_frame(|frame| !frame.text.contains("/new first prompt"))
        .await;
    app.type_text("second prompt");
    app.wait_frame(|frame| frame.text.contains("second prompt"))
        .await;
    let _ignored = gate_tx.send(true);
    let recovered = app
        .wait_frame(|frame| {
            frame.text.contains("prompt saved in new-thread draft")
                && frame.text.contains("/new first prompt")
                && frame.text.contains("second prompt")
        })
        .await;
    assert!(recovered.text.contains("/new first prompt"));
    let merged = "/new first prompt\nsecond prompt";
    timeout(PATIENCE, async {
        loop {
            if load_drafts(&client_config).new_text(&EnvId::local()) == merged {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("merged recovered draft persisted");
    app.key(KeyCode::Enter);
    let keys = daemon.wait_thread_count(1).await;
    let thread = keys.first().expect("launched thread").id.clone();
    assert_eq!(
        daemon.wait_prompts(&thread, 1).await,
        vec![merged.to_owned()],
        "submitted prompt must equal the visible recovered composer and stored draft"
    );
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}

fn two_launch_gates(
    proxy: &Proxy,
) -> (
    tokio::sync::watch::Sender<bool>,
    tokio::sync::watch::Sender<bool>,
) {
    let (first_tx, first_rx) = tokio::sync::watch::channel(false);
    let (second_tx, second_rx) = tokio::sync::watch::channel(false);
    proxy.hold_request_next(ProxyMethod::Launch, first_rx);
    proxy.hold_request_next(ProxyMethod::Launch, second_rx);
    (first_tx, second_tx)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_new_prompt_preserves_second_new_command_and_completion_restores_base() -> Result<()>
{
    let mut daemon = TestDaemon::start("local").await;
    let root = tempdir().expect("client tempdir");
    let proxy = Proxy::start(
        &daemon.socket,
        root.path(),
        ProxySpec {
            launch_failures: 1,
            ..ProxySpec::default()
        },
    );
    let (first_tx, second_tx) = two_launch_gates(&proxy);
    let client_config =
        write_client_config(root.path(), &proxy.socket, &root.path().join("state"), None);
    let mut app = TuiHarness::start(client_config.clone(), EnvId::local(), None, None, 140, 42);
    app.wait_frame(|frame| {
        frame.text.contains("Start a thread") && frame.text.contains("1/1 online")
    })
    .await;
    app.paste("/new first prompt");
    app.wait_frame(|frame| frame.text.contains("/new first prompt"))
        .await;
    app.key(KeyCode::Enter);
    timeout(PATIENCE, async {
        loop {
            if proxy
                .requests()
                .iter()
                .any(|request| matches!(request, Request::ThreadLaunch(_)))
            {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("first launch reached proxy");
    app.wait_frame(|frame| !frame.text.contains("/new first prompt"))
        .await;
    app.paste("/new second prompt");
    app.wait_frame(|frame| frame.text.contains("/new second prompt"))
        .await;
    let _ignored = first_tx.send(true);
    let failed = app
        .wait_frame(|frame| {
            frame.text.contains("prompt saved in new-thread draft")
                && frame.text.contains("/new second prompt")
        })
        .await;
    assert!(
        !failed.text.contains("/new first prompt"),
        "visible transient command must be preserved:\n{}",
        failed.text
    );
    timeout(PATIENCE, async {
        loop {
            if load_drafts(&client_config).new_text(&EnvId::local()) == "/new first prompt" {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("first prompt recovered into new-thread draft");

    app.key(KeyCode::Enter);
    let restored = app
        .wait_frame(|frame| {
            frame.text.contains("/new first prompt") && !frame.text.contains("/new second prompt")
        })
        .await;
    assert!(restored.text.contains("/new first prompt"));
    timeout(PATIENCE, async {
        loop {
            let launches = proxy
                .requests()
                .iter()
                .filter(|request| matches!(request, Request::ThreadLaunch(_)))
                .count();
            if launches >= 2 {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("second launch reached proxy");
    let _ignored = second_tx.send(true);
    let keys = daemon.wait_thread_count(1).await;
    let thread = keys.first().expect("launched thread").id.clone();
    assert_eq!(
        daemon.wait_prompts(&thread, 1).await,
        vec!["second prompt".to_owned()]
    );
    assert_eq!(
        load_drafts(&client_config).new_text(&EnvId::local()),
        "/new first prompt",
        "completing the second command restores the recovered base cleanly"
    );
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_new_prompt_preserves_second_new_command_until_cancel_restores_base() -> Result<()> {
    let mut daemon = TestDaemon::start("local").await;
    let root = tempdir().expect("client tempdir");
    let proxy = Proxy::start(
        &daemon.socket,
        root.path(),
        ProxySpec {
            launch_failures: 1,
            ..ProxySpec::default()
        },
    );
    let (first_tx, _second_tx) = two_launch_gates(&proxy);
    let client_config =
        write_client_config(root.path(), &proxy.socket, &root.path().join("state"), None);
    let mut app = TuiHarness::start(client_config.clone(), EnvId::local(), None, None, 140, 42);
    app.wait_frame(|frame| {
        frame.text.contains("Start a thread") && frame.text.contains("1/1 online")
    })
    .await;
    app.paste("/new first prompt");
    app.wait_frame(|frame| frame.text.contains("/new first prompt"))
        .await;
    app.key(KeyCode::Enter);
    timeout(PATIENCE, async {
        loop {
            if proxy
                .requests()
                .iter()
                .any(|request| matches!(request, Request::ThreadLaunch(_)))
            {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("first launch reached proxy");
    app.wait_frame(|frame| !frame.text.contains("/new first prompt"))
        .await;
    app.paste("/new second prompt");
    app.wait_frame(|frame| frame.text.contains("/new second prompt"))
        .await;
    let _ignored = first_tx.send(true);
    app.wait_frame(|frame| {
        frame.text.contains("prompt saved in new-thread draft")
            && frame.text.contains("/new second prompt")
    })
    .await;
    app.key(KeyCode::Esc);
    let restored = app
        .wait_frame(|frame| {
            frame.text.contains("/new first prompt") && !frame.text.contains("/new second prompt")
        })
        .await;
    assert!(restored.text.contains("/new first prompt"));
    assert_eq!(
        load_drafts(&client_config).new_text(&EnvId::local()),
        "/new first prompt"
    );
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}
