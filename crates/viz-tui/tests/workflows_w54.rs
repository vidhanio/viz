//! Real-daemon TUI workflow tests for W5.4: full-text search, fork, thread
//! management, and subscription usage.
#![expect(
    clippy::assert_is_empty,
    clippy::excessive_nesting,
    clippy::panic,
    clippy::too_many_lines,
    reason = "integration scenarios assert known daemon states in order"
)]

mod support;

use std::{
    fs,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyhow::Result;
use crossterm::event::{KeyCode, KeyModifiers};
use support::{
    PATIENCE, Proxy, ProxySpec, TestDaemon, TuiHarness, load_drafts, write_client_config,
};
use tempfile::tempdir;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::TcpListener,
    task::JoinHandle,
    time::{sleep, timeout},
};
use viz_app::{
    EnvId, ThreadKey,
    protocol::{Request, ThreadStatus},
};
use viz_testkit::mock_acp_harness;

async fn wait_drafts_empty(config: &std::path::Path, key: &ThreadKey) {
    timeout(PATIENCE, async {
        loop {
            if load_drafts(config).text(key).is_empty() {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("timed out waiting for draft cleanup");
}

fn git(dir: &std::path::Path, args: &[&str]) -> Result<()> {
    let status = Command::new("git").current_dir(dir).args(args).status()?;
    assert!(status.success(), "git {args:?} failed");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_text_search_opens_and_jumps_to_matching_thread() -> Result<()> {
    let mut daemon = TestDaemon::start("local").await;
    let alpha = daemon
        .launch(&daemon.work.clone(), "Alpha Source", Some("alpha prompt"))
        .await;
    daemon.wait_entry_text(&alpha, "echo: alpha prompt").await;
    daemon
        .wait_thread(&alpha, "alpha idle", |detail| {
            detail.summary.status == ThreadStatus::Idle && detail.running_turn.is_none()
        })
        .await;
    let target = daemon
        .launch(
            &daemon.work.clone(),
            "Quartz Target",
            Some("quartzmatrix unique search phrase"),
        )
        .await;
    daemon
        .wait_entry_text(&target, "echo: quartzmatrix unique search phrase")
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
        Some(alpha.clone()),
        None,
        140,
        42,
    );
    app.wait_frame(|frame| {
        frame.text.contains("Type a message…") && frame.text.contains("echo: alpha prompt")
    })
    .await;

    app.key_mod(KeyCode::Char('f'), KeyModifiers::CONTROL);
    app.wait_frame(|frame| frame.text.contains("Search transcripts"))
        .await;
    app.type_text("quartzmatrix");
    let results = app
        .wait_frame(|frame| {
            frame.text.contains("Search transcripts") && frame.text.contains("echo: quartzmatrix")
        })
        .await;
    assert!(
        results.text.contains("Quartz Target"),
        "search results must name the matching thread:\n{}",
        results.text
    );
    assert!(
        results.text.contains("matches"),
        "search dialog must show match count:\n{}",
        results.text
    );
    app.key(KeyCode::Enter);
    let jumped = app
        .wait_frame(|frame| {
            !frame.text.contains("Search transcripts")
                && frame.text.contains("echo: quartzmatrix")
                && !frame.text.contains("echo: alpha prompt")
        })
        .await;
    assert!(
        jumped.text.contains("Quartz Target"),
        "jump must open the matching thread:\n{}",
        jumped.text
    );
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fork_thread_opens_new_tab_with_copied_transcript() -> Result<()> {
    let mut daemon = TestDaemon::start("local").await;
    let source = daemon
        .launch(&daemon.work.clone(), "Source thread", Some("fork seed"))
        .await;
    daemon.wait_entry_text(&source, "echo: fork seed").await;
    daemon
        .wait_thread(&source, "source idle", |detail| {
            detail.summary.status == ThreadStatus::Idle && detail.running_turn.is_none()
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
        Some(source.clone()),
        None,
        140,
        42,
    );
    app.wait_frame(|frame| {
        frame.text.contains("Type a message…") && frame.text.contains("echo: fork seed")
    })
    .await;
    app.key_mod(KeyCode::Char('f'), KeyModifiers::ALT);
    app.wait_frame(|frame| frame.text.contains("Fork thread"))
        .await;
    app.key_mod(KeyCode::Char('u'), KeyModifiers::CONTROL);
    app.type_text("Forked thread");
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| {
        frame.text.contains("Fork worktree") && frame.text.contains("Same checkout")
    })
    .await;
    app.key(KeyCode::Enter);
    let titles = timeout(PATIENCE, async {
        loop {
            let keys = daemon.wait_thread_count(2).await;
            let mut titles = Vec::new();
            for key in &keys {
                titles.push(daemon.thread(&key.id).await.summary.title);
            }
            if titles.contains(&"Forked thread".to_owned()) {
                return keys;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("forked thread appears");
    let forked = titles
        .iter()
        .find(|key| key.id != source)
        .expect("new thread key");
    let detail = daemon.thread(&forked.id).await;
    assert_eq!(detail.summary.title, "Forked thread");
    let entries = daemon.entries(&forked.id).await;
    assert!(
        entries.iter().any(|entry| matches!(
            &entry.data,
            viz_app::protocol::EntryData::Prompt { text, .. } if text == "fork seed"
        )),
        "fork copies the source transcript"
    );
    let frame = app
        .wait_frame(|frame| {
            frame.text.contains("Forked thread") && frame.text.contains("fork seed")
        })
        .await;
    assert!(
        frame.text.contains("echo: fork seed"),
        "forked thread opens in a new active tab:\n{}",
        frame.text
    );
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_thread_worktree_and_existing_worktree_flows_launch_with_pending_settings() -> Result<()>
{
    let mut daemon = TestDaemon::start("local").await;
    git(&daemon.work, &["init", "-q", "-b", "main"])?;
    fs::write(daemon.work.join("note.txt"), "one\n")?;
    git(&daemon.work, &["add", "note.txt"])?;
    git(
        &daemon.work,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-q",
            "-m",
            "init",
        ],
    )?;
    timeout(PATIENCE, async {
        loop {
            if daemon
                .harnesses()
                .await
                .iter()
                .any(|harness| harness.id == "echo" && !harness.options.is_empty())
            {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("echo catalog options advertised");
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
    app.wait_frame(|frame| frame.text.contains("Choose model") && frame.text.contains("Deep"))
        .await;
    app.type_text("Deep");
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| frame.text.contains("new thread · echo · deep"))
        .await;

    app.key_mod(KeyCode::Char('n'), KeyModifiers::CONTROL);
    app.wait_frame(|frame| frame.text.contains("New thread"))
        .await;
    let work_text = daemon.work.to_string_lossy().into_owned();
    app.paste("Enter directory");
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| frame.text.contains("New thread directory"))
        .await;
    app.paste(&work_text);
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| {
        frame.text.contains("Worktree") && frame.text.contains("New branch / worktree")
    })
    .await;
    app.key(KeyCode::Down);
    app.key(KeyCode::Down);
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| {
        frame.text.contains("New worktree branch") && frame.text.contains("Enter branch name")
    })
    .await;
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| frame.text.contains("New branch name"))
        .await;
    app.type_text("feature/tui-flow");
    app.key(KeyCode::Enter);
    let keys = timeout(PATIENCE, async {
        loop {
            let keys = daemon.wait_thread_count(1).await;
            if !keys.is_empty() {
                return keys;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("worktree thread appears");
    let key = &keys[0];
    let created = daemon
        .wait_thread(&key.id, "worktree thread", |detail| {
            detail.summary.worktree.is_some()
        })
        .await;
    let worktree = created
        .summary
        .worktree
        .clone()
        .expect("managed worktree path");
    assert!(worktree.contains("feature-tui-flow"), "{worktree}");
    assert_eq!(created.summary.settings.model.as_deref(), Some("deep"));
    assert!(std::path::Path::new(&worktree).join("note.txt").is_file());
    let frame = app
        .wait_frame(|frame| frame.text.contains("feature-tui-flow"))
        .await;
    assert!(
        frame.text.contains("Type a message"),
        "launched worktree thread opens in a tab:\n{}",
        frame.text
    );

    app.key_mod(KeyCode::Char('n'), KeyModifiers::CONTROL);
    app.wait_frame(|frame| frame.text.contains("New thread"))
        .await;
    app.paste(&work_text);
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| {
        frame.text.contains("Existing worktree") && frame.text.contains("Current checkout")
    })
    .await;
    app.key(KeyCode::Down);
    app.key(KeyCode::Enter);
    let _existing = app
        .wait_frame(|frame| {
            frame.text.contains("Existing worktree")
                && frame.text.contains("main")
                && frame.text.contains("1 matches")
        })
        .await;
    app.key(KeyCode::Enter);
    let keys = timeout(PATIENCE, async {
        loop {
            let keys = daemon.wait_thread_count(2).await;
            if keys.len() == 2 {
                return keys;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("second thread appears");
    let other = keys
        .iter()
        .find(|candidate| candidate.id != key.id)
        .expect("second key");
    let detail = daemon
        .wait_thread(&other.id, "main checkout thread", |detail| {
            detail.summary.worktree.is_none()
        })
        .await;
    let canonical_work = daemon.work.canonicalize()?;
    assert_eq!(
        std::path::Path::new(&detail.summary.cwd),
        canonical_work.as_path()
    );
    assert_eq!(detail.summary.worktree, None);
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rename_archive_unarchive_unread_and_delete_with_confirmation() -> Result<()> {
    let mut daemon = TestDaemon::start("local").await;
    let thread = daemon
        .launch(&daemon.work.clone(), "Original", Some("archive me"))
        .await;
    daemon.wait_entry_text(&thread, "echo: archive me").await;
    daemon
        .wait_thread(&thread, "initial idle", |detail| {
            detail.summary.status == ThreadStatus::Idle && detail.running_turn.is_none()
        })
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

    app.key_mod(KeyCode::Char('p'), KeyModifiers::CONTROL);
    app.wait_frame(|frame| frame.text.contains("Command palette"))
        .await;
    app.paste("Rename thread");
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| {
        frame.text.contains("Enter save · Esc cancel") && frame.text.contains("Original")
    })
    .await;
    app.key_mod(KeyCode::Char('u'), KeyModifiers::CONTROL);
    app.type_text("Renamed");
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| frame.text.contains("thread renamed"))
        .await;
    daemon
        .wait_thread(&thread, "renamed", |detail| {
            detail.summary.title == "Renamed"
        })
        .await;

    app.key_mod(KeyCode::Char('p'), KeyModifiers::CONTROL);
    app.wait_frame(|frame| frame.text.contains("Command palette"))
        .await;
    app.paste("Toggle unread");
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| frame.text.contains("marked unread"))
        .await;
    daemon
        .wait_thread(&thread, "unread", |detail| detail.summary.unread)
        .await;
    app.key_mod(KeyCode::Char('p'), KeyModifiers::CONTROL);
    app.wait_frame(|frame| frame.text.contains("Command palette"))
        .await;
    app.paste("Toggle unread");
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| frame.text.contains("marked read"))
        .await;
    daemon
        .wait_thread(&thread, "read", |detail| !detail.summary.unread)
        .await;

    app.key_mod(KeyCode::Char('p'), KeyModifiers::CONTROL);
    app.wait_frame(|frame| frame.text.contains("Command palette"))
        .await;
    app.paste("Archive thread");
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| frame.text.contains("thread archived"))
        .await;
    daemon
        .wait_thread(&thread, "archived", |detail| detail.summary.archived)
        .await;
    app.key_mod(KeyCode::Char('x'), KeyModifiers::ALT);
    app.wait_frame(|frame| {
        frame.text.contains("showing archived threads") && frame.text.contains("Renamed (archived)")
    })
    .await;
    app.key_mod(KeyCode::Char('x'), KeyModifiers::ALT);
    app.wait_frame(|frame| {
        frame.text.contains("hiding archived threads") && !frame.text.contains("Renamed (archived)")
    })
    .await;

    app.key_mod(KeyCode::Char('f'), KeyModifiers::CONTROL);
    app.wait_frame(|frame| frame.text.contains("Search transcripts"))
        .await;
    app.type_text("archive me");
    app.wait_frame(|frame| {
        frame.text.contains("Search transcripts") && frame.text.contains("echo: archive me")
    })
    .await;
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| {
        !frame.text.contains("Search transcripts") && frame.text.contains("echo: archive me")
    })
    .await;
    app.key_mod(KeyCode::Char('p'), KeyModifiers::CONTROL);
    app.wait_frame(|frame| frame.text.contains("Command palette"))
        .await;
    app.paste("Unarchive thread");
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| frame.text.contains("thread unarchived"))
        .await;
    daemon
        .wait_thread(&thread, "unarchived", |detail| !detail.summary.archived)
        .await;

    app.type_text("temporary draft");
    wait_drafts_contains(&client_config, &key, "temporary draft").await;
    app.key_mod(KeyCode::Char('p'), KeyModifiers::CONTROL);
    app.wait_frame(|frame| frame.text.contains("Command palette"))
        .await;
    app.paste("Delete thread");
    app.key(KeyCode::Enter);
    let confirm = app
        .wait_frame(|frame| {
            frame.text.contains("Delete thread")
                && frame.text.contains("Delete \"Renamed\"?")
                && frame.text.contains("permanently deletes")
        })
        .await;
    assert!(
        confirm.text.contains("[ Delete ]") && confirm.text.contains("[ Cancel ]"),
        "confirmation modal must show explicit buttons:\n{}",
        confirm.text
    );
    app.key(KeyCode::Esc);
    app.wait_frame(|frame| !frame.text.contains("permanently deletes"))
        .await;
    assert_eq!(daemon.thread_count(), 1, "Esc cancels deletion");
    app.key_mod(KeyCode::Char('p'), KeyModifiers::CONTROL);
    app.wait_frame(|frame| frame.text.contains("Command palette"))
        .await;
    app.paste("Delete thread");
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| frame.text.contains("permanently deletes"))
        .await;
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| frame.text.contains("thread deleted"))
        .await;
    let keys = daemon.wait_thread_count(0).await;
    assert!(keys.is_empty());
    wait_drafts_empty(&client_config, &key).await;
    app.wait_frame(|frame| frame.text.contains("Start a thread"))
        .await;
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}

async fn wait_drafts_contains(config: &std::path::Path, key: &ThreadKey, expected: &str) {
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

struct UsageFixture {
    listener: JoinHandle<()>,
    requests: Arc<AtomicUsize>,
}

impl UsageFixture {
    async fn start() -> (Self, String) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind http");
        let addr = listener.local_addr().expect("fixture addr");
        let requests = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&requests);
        let task = tokio::spawn(async move {
            let body = r#"{"five_hour":{"utilization":42.0,"resets_at":1700003600},"seven_day":{"utilization":66.5}}"#;
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let counter = Arc::clone(&counter);
                let body = body.to_owned();
                tokio::spawn(async move {
                    let mut read = Vec::new();
                    let mut buffer = [0_u8; 1024];
                    while !read.windows(4).any(|window| window == b"\r\n\r\n") {
                        let Ok(count) = stream.read(&mut buffer).await else {
                            return;
                        };
                        if count == 0 {
                            return;
                        }
                        read.extend_from_slice(&buffer[..count]);
                    }
                    let _ = counter.fetch_add(1, Ordering::AcqRel);
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ignored = stream.write_all(response.as_bytes()).await;
                    let _ignored = stream.shutdown().await;
                });
            }
        });
        (
            Self {
                listener: task,
                requests,
            },
            format!("http://{addr}/usage"),
        )
    }
}

impl Drop for UsageFixture {
    fn drop(&mut self) {
        self.listener.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn usage_overlay_renders_and_refreshes_real_provider_fixture() -> Result<()> {
    let (fixture, url) = UsageFixture::start().await;
    let secret_dir = tempdir().expect("usage fixture tempdir");
    let home = secret_dir.path().join("home");
    fs::create_dir_all(home.join(".claude")).expect("claude home");
    fs::write(
        home.join(".claude/.credentials.json"),
        r#"{"claudeAiOauth":{"accessToken":"fixture-token"}}"#,
    )
    .expect("claude credentials");
    let home_file = secret_dir.path().join("home.secret");
    fs::write(&home_file, home.to_string_lossy().as_bytes()).expect("home secret");
    let url_file = secret_dir.path().join("url.secret");
    fs::write(&url_file, url.as_bytes()).expect("url secret");
    let harness = mock_acp_harness("claude", "Claude fixture", &[]);
    let command = serde_json::to_string(&harness.config.command)?;
    let args = harness
        .config
        .args
        .iter()
        .map(serde_json::to_string)
        .collect::<Result<Vec<_>, _>>()?
        .join(", ");
    let home_secret = serde_json::to_string(home_file.to_str().expect("home UTF-8"))?;
    let url_secret = serde_json::to_string(url_file.to_str().expect("url UTF-8"))?;
    let extra = format!(
        "[server.harnesses.claude]\nname = \"Claude fixture\"\ncommand = {command}\nargs = [{args}]\n\
         [server.harnesses.claude.env]\nHOME = {{ file = {home_secret} }}\n\
         VIZ_CLAUDE_USAGE_URL = {{ file = {url_secret} }}\n"
    );
    let mut daemon = TestDaemon::start_with_extra("local", &extra).await;
    let thread = daemon.launch(&daemon.work.clone(), "Usage", None).await;
    let root = tempdir().expect("client tempdir");
    let proxy = Proxy::start(&daemon.socket, root.path(), ProxySpec::default());
    let client_config =
        write_client_config(root.path(), &proxy.socket, &root.path().join("state"), None);
    let mut app = TuiHarness::start(client_config, EnvId::local(), Some(thread), None, 132, 44);
    app.wait_frame(|frame| frame.text.contains("Type a message…"))
        .await;
    app.key_mod(KeyCode::Char('u'), KeyModifiers::ALT);
    app.wait_frame(|frame| {
        frame.text.contains("Subscription usage") && frame.text.contains("Claude")
    })
    .await;
    assert_eq!(
        proxy
            .requests()
            .iter()
            .filter(|request| matches!(request, Request::SubscriptionsRefresh(_)))
            .count(),
        0,
        "opening the overlay must not auto-refresh"
    );
    app.key(KeyCode::Char('r'));
    timeout(PATIENCE, async {
        loop {
            if proxy
                .requests()
                .iter()
                .any(|request| matches!(request, Request::SubscriptionsRefresh(_)))
            {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("r must invoke subscriptions.refresh");
    let refreshed = app
        .wait_frame(|frame| {
            frame.text.contains("Subscription usage")
                && frame.text.contains("✓ Available")
                && frame.text.contains("42%")
                && frame.text.contains("66.5%")
                && frame.text.contains("resets 2023-11-14 23:13 UTC")
        })
        .await;
    assert!(
        refreshed.text.contains("5h") && refreshed.text.contains("weekly"),
        "usage overlay must render provider windows:\n{}",
        refreshed.text
    );
    assert!(
        fixture.requests.load(Ordering::Acquire) > 0,
        "server must probe the provider fixture"
    );
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}
