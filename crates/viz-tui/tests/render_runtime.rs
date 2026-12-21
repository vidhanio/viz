//! Runtime regressions for async render data: delayed thread baselines,
//! viewport-driven attachment demand, in-flight completion tokens, and
//! refreshable read-only bot timers.
#![expect(
    clippy::panic,
    clippy::too_many_lines,
    clippy::wildcard_enum_match_arm,
    reason = "runtime scenarios coordinate real daemon, proxy, and TUI frames"
)]

mod support;

use std::{
    collections::BTreeSet,
    io::Cursor,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::Result;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use crossterm::event::{KeyCode, KeyModifiers};
use image::{ImageFormat, RgbImage};
use support::{
    PATIENCE, Proxy, ProxySpec, TestDaemon, TuiHarness, proxy::ProxyMethod, write_client_config,
};
use tempfile::tempdir;
use tokio::time::{Instant, sleep, timeout};
use viz_app::{
    EnvId,
    protocol::{AttachmentInput, Request, ThreadId, ThreadStatus, methods},
};
use viz_tui::Images;

fn png_attachment_with_color(name: &str, color: [u8; 3]) -> AttachmentInput {
    let mut bytes = Vec::new();
    RgbImage::from_fn(8, 4, |x, y| {
        let x = u8::try_from(x).expect("fixture x fits u8");
        let y = u8::try_from(y).expect("fixture y fits u8");
        image::Rgb([color[0] ^ x, color[1] ^ y, color[2] ^ x.wrapping_mul(17)])
    })
    .write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)
    .expect("encode png");
    AttachmentInput {
        name: name.into(),
        mime: "image/png".into(),
        data_base64: STANDARD.encode(bytes),
    }
}

fn png_attachment(name: &str) -> AttachmentInput {
    png_attachment_with_color(name, [200, 30, 40])
}

fn png_attachment_wide(name: &str, color: [u8; 3]) -> AttachmentInput {
    let mut bytes = Vec::new();
    RgbImage::from_fn(200, 10, |x, y| {
        let x = u8::try_from(x % 256).expect("fixture x fits u8");
        let y = u8::try_from(y).expect("fixture y fits u8");
        image::Rgb([color[0] ^ x, color[1] ^ y, color[2] ^ x.wrapping_mul(17)])
    })
    .write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)
    .expect("encode png");
    AttachmentInput {
        name: name.into(),
        mime: "image/png".into(),
        data_base64: STANDARD.encode(bytes),
    }
}

fn future_deadline_ms() -> i64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after epoch")
        .as_millis();
    let due = now.saturating_add(86_400_000);
    i64::try_from(due).expect("future deadline fits i64")
}

fn has_image_glyph(text: &str) -> bool {
    text.contains('▀') || text.contains('▄')
}

async fn wait_for<F>(label: &str, mut condition: F)
where
    F: FnMut() -> bool,
{
    timeout(PATIENCE, async {
        loop {
            if condition() {
                return;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {label}"));
}

fn attachment_requests(proxy: &Proxy) -> usize {
    proxy
        .requests()
        .iter()
        .filter(|request| matches!(request, Request::AttachmentGet(_)))
        .count()
}

fn attachment_digests(proxy: &Proxy) -> BTreeSet<String> {
    proxy
        .requests()
        .into_iter()
        .filter_map(|request| match request {
            Request::AttachmentGet(methods::AttachmentGet { digest, .. }) => Some(digest),
            _ => None,
        })
        .collect()
}

async fn wait_attachment_idle(proxy: &Proxy, quiet: Duration) -> usize {
    let deadline = Instant::now() + PATIENCE;
    loop {
        let count = attachment_requests(proxy);
        sleep(quiet).await;
        if attachment_requests(proxy) == count {
            return count;
        }
        assert!(
            Instant::now() < deadline,
            "attachment fetches did not settle: {} requests",
            attachment_requests(proxy)
        );
    }
}

async fn wait_thread_idle(daemon: &TestDaemon, thread: &ThreadId) {
    daemon
        .wait_thread(thread, "idle thread", |detail| {
            detail.summary.status == ThreadStatus::Idle && detail.running_turn.is_none()
        })
        .await;
}

async fn thread_with_image_prompts(daemon: &TestDaemon, count: usize) -> ThreadId {
    let thread = daemon
        .launch_with_attachments(
            &daemon.work.clone(),
            "Gallery",
            Some("prompt-0"),
            vec![png_attachment_with_color("img-0.png", [0, 80, 160])],
        )
        .await;
    daemon.wait_prompts(&thread, 1).await;
    for index in 1..count {
        wait_thread_idle(daemon, &thread).await;
        let channel = u8::try_from(index).expect("fixture index fits u8");
        daemon
            .send_with_attachments(
                &thread,
                &format!("prompt-{index}"),
                vec![png_attachment_with_color(
                    &format!("img-{index}.png"),
                    [channel, 80, 160],
                )],
            )
            .await;
        daemon.wait_prompts(&thread, index + 1).await;
    }
    wait_thread_idle(daemon, &thread).await;
    thread
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_thread_baseline_loads_image_attachment_automatically() -> Result<()> {
    let mut daemon = TestDaemon::start("local").await;
    let thread = daemon
        .launch_with_attachments(
            &daemon.work.clone(),
            "Image",
            Some("inspect baseline"),
            vec![png_attachment("baseline.png")],
        )
        .await;
    daemon.wait_prompts(&thread, 1).await;
    let root = tempdir().expect("client tempdir");
    let proxy = Proxy::start(&daemon.socket, root.path(), ProxySpec::default());
    let (gate_tx, gate_rx) = tokio::sync::watch::channel(false);
    proxy.hold_next(ProxyMethod::Subscribe, gate_rx);
    let client_config =
        write_client_config(root.path(), &proxy.socket, &root.path().join("state"), None);
    let mut app = TuiHarness::start_with_images(
        client_config,
        EnvId::local(),
        Some(thread),
        None,
        140,
        32,
        Images::halfblocks(),
    );
    wait_for("thread subscribe request", || {
        proxy
            .requests()
            .iter()
            .any(|request| matches!(request, Request::ThreadSubscribe(_)))
    })
    .await;
    sleep(Duration::from_millis(120)).await;
    assert_eq!(
        attachment_requests(&proxy),
        0,
        "attachment must not be fetched before its baseline arrives"
    );
    let _ignored = gate_tx.send(true);
    wait_for("attachment request after baseline", || {
        attachment_requests(&proxy) > 0
    })
    .await;
    app.wait_frame(|frame| {
        frame.text.contains("inspect baseline") && !frame.text.contains("[image: baseline.png]")
    })
    .await;
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_attachment_fetch_retries_after_switching_back() -> Result<()> {
    let mut daemon = TestDaemon::start("local").await;
    let first = daemon
        .launch_with_attachments(
            &daemon.work.clone(),
            "First image",
            Some("first prompt"),
            vec![png_attachment("fail.png")],
        )
        .await;
    let second = daemon
        .launch(&daemon.work.clone(), "Second thread", None)
        .await;
    daemon.wait_prompts(&first, 1).await;
    let root = tempdir().expect("client tempdir");
    let proxy = Proxy::start(
        &daemon.socket,
        root.path(),
        ProxySpec {
            attachment_failures: 1,
            ..ProxySpec::default()
        },
    );
    let client_config =
        write_client_config(root.path(), &proxy.socket, &root.path().join("state"), None);
    let mut app = TuiHarness::start_with_images(
        client_config,
        EnvId::local(),
        Some(first),
        None,
        160,
        40,
        Images::halfblocks(),
    );
    wait_for("first failed attachment request", || {
        attachment_requests(&proxy) >= 1
    })
    .await;
    app.wait_frame(|frame| {
        frame.text.contains("first prompt") && frame.text.contains("[image: fail.png]")
    })
    .await;
    sleep(Duration::from_millis(120)).await;
    assert_eq!(attachment_requests(&proxy), 1);

    app.key_mod(KeyCode::Char('p'), KeyModifiers::CONTROL);
    app.wait_frame(|frame| frame.text.contains("Command palette"))
        .await;
    app.paste(second.as_ref());
    app.wait_frame(|frame| frame.text.contains(second.as_ref()))
        .await;
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| frame.text.contains("Second thread"))
        .await;
    app.key_mod(KeyCode::Char('w'), KeyModifiers::CONTROL);
    app.wait_frame(|frame| frame.text.contains("first prompt"))
        .await;
    wait_for("retried attachment request", || {
        attachment_requests(&proxy) >= 2
    })
    .await;
    app.wait_frame(|frame| {
        frame.text.contains("first prompt") && !frame.text.contains("[image: fail.png]")
    })
    .await;
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn many_images_transcript_reaches_attachment_idle_state() -> Result<()> {
    let mut daemon = TestDaemon::start("local").await;
    let thread = thread_with_image_prompts(&daemon, 17).await;
    let root = tempdir().expect("client tempdir");
    let proxy = Proxy::start(&daemon.socket, root.path(), ProxySpec::default());
    let client_config =
        write_client_config(root.path(), &proxy.socket, &root.path().join("state"), None);
    let mut app = TuiHarness::start_with_images(
        client_config,
        EnvId::local(),
        Some(thread),
        None,
        140,
        28,
        Images::halfblocks(),
    );
    app.wait_frame(|frame| {
        frame.text.contains("prompt-16") && !frame.text.contains("[image: img-16.png]")
    })
    .await;
    let settled = wait_attachment_idle(&proxy, Duration::from_millis(300)).await;
    assert!(
        (1..=17).contains(&settled),
        "viewport demand fetched {settled} requests for 17 distinct images"
    );
    sleep(Duration::from_millis(300)).await;
    assert_eq!(
        attachment_requests(&proxy),
        settled,
        "transcript with >16 images must not continuously refetch"
    );
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn single_prompt_image_stack_settles_without_cache_transition_oscillation() -> Result<()> {
    let mut daemon = TestDaemon::start("local").await;
    let attachments = (0..17)
        .map(|index| {
            let channel = u8::try_from(index).expect("stack index fits u8");
            png_attachment_wide(&format!("stack-{index}.png"), [channel, 90, 150])
        })
        .collect();
    let thread = daemon
        .launch_with_attachments(
            &daemon.work.clone(),
            "Image stack",
            Some("stack prompt"),
            attachments,
        )
        .await;
    daemon.wait_prompts(&thread, 1).await;
    let root = tempdir().expect("client tempdir");
    let proxy = Proxy::start(&daemon.socket, root.path(), ProxySpec::default());
    let client_config =
        write_client_config(root.path(), &proxy.socket, &root.path().join("state"), None);
    let mut app = TuiHarness::start_with_images(
        client_config,
        EnvId::local(),
        Some(thread),
        None,
        140,
        24,
        Images::halfblocks(),
    );
    wait_for("initial stack image fetch", || {
        attachment_requests(&proxy) > 0
    })
    .await;
    // Partial viewport at the bottom of the stack (prompt scrolled off top).
    let bottom_count = wait_attachment_idle(&proxy, Duration::from_millis(300)).await;
    assert!(
        bottom_count >= 1,
        "partially visible stack should fetch its visible slice"
    );
    sleep(Duration::from_millis(300)).await;
    assert_eq!(
        attachment_requests(&proxy),
        bottom_count,
        "partially visible stack must not oscillate at the bottom"
    );
    assert!(
        attachment_digests(&proxy).len() < 17,
        "offscreen stack images must not be fetched from the prompt chip row"
    );
    // Scroll to the top: prompt plus 15 visible image rows, while one cached
    // image is offscreen. A positional placeholder keeps evictions offscreen.
    for _ in 0..6 {
        app.key(KeyCode::PageUp);
        sleep(Duration::from_millis(30)).await;
    }
    app.wait_frame(|frame| frame.text.contains("stack prompt"))
        .await;
    let top_count = wait_attachment_idle(&proxy, Duration::from_millis(300)).await;
    assert!(top_count >= bottom_count);
    sleep(Duration::from_millis(300)).await;
    assert_eq!(
        attachment_requests(&proxy),
        top_count,
        "one-prompt image stack must settle without cache-transition oscillation"
    );
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn evicted_image_reloads_when_scrolled_back_into_view() -> Result<()> {
    let mut daemon = TestDaemon::start("local").await;
    let thread = thread_with_image_prompts(&daemon, 17).await;
    let root = tempdir().expect("client tempdir");
    let proxy = Proxy::start(&daemon.socket, root.path(), ProxySpec::default());
    let client_config =
        write_client_config(root.path(), &proxy.socket, &root.path().join("state"), None);
    let mut app = TuiHarness::start_with_images(
        client_config,
        EnvId::local(),
        Some(thread),
        None,
        140,
        24,
        Images::halfblocks(),
    );
    app.wait_frame(|frame| {
        frame.text.contains("prompt-16") && !frame.text.contains("[image: img-16.png]")
    })
    .await;
    for _ in 0..40 {
        app.key(KeyCode::PageUp);
        sleep(Duration::from_millis(25)).await;
    }
    wait_for("all 17 image digests requested", || {
        attachment_digests(&proxy).len() == 17
    })
    .await;
    let top_count = wait_attachment_idle(&proxy, Duration::from_millis(200)).await;
    app.wait_frame(|frame| frame.text.contains("prompt-0"))
        .await;
    for _ in 0..40 {
        app.key(KeyCode::PageDown);
        sleep(Duration::from_millis(25)).await;
    }
    wait_for("evicted image reload after scrolling back", || {
        attachment_requests(&proxy) > top_count
    })
    .await;
    let reloaded_count = wait_attachment_idle(&proxy, Duration::from_millis(250)).await;
    assert!(
        reloaded_count > top_count,
        "scrolling an evicted image back into view must reload it"
    );
    app.wait_frame(|frame| {
        frame.text.contains("prompt-16")
            && !frame.text.contains("[image: img-16.png]")
            && has_image_glyph(&frame.text)
    })
    .await;
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn close_and_reopen_during_inflight_fetch_keeps_new_load() -> Result<()> {
    let mut daemon = TestDaemon::start("local").await;
    let thread = daemon
        .launch_with_attachments(
            &daemon.work.clone(),
            "Reopen image",
            Some("reopen prompt"),
            vec![png_attachment("reopen.png")],
        )
        .await;
    daemon.wait_prompts(&thread, 1).await;
    let root = tempdir().expect("client tempdir");
    let proxy = Proxy::start(&daemon.socket, root.path(), ProxySpec::default());
    let (gate_one_tx, gate_one_rx) = tokio::sync::watch::channel(false);
    let (gate_two_tx, gate_two_rx) = tokio::sync::watch::channel(false);
    proxy.hold_next(ProxyMethod::Attachment, gate_one_rx);
    proxy.hold_next(ProxyMethod::Attachment, gate_two_rx);
    let client_config =
        write_client_config(root.path(), &proxy.socket, &root.path().join("state"), None);
    let mut app = TuiHarness::start_with_images(
        client_config,
        EnvId::local(),
        Some(thread.clone()),
        None,
        140,
        32,
        Images::halfblocks(),
    );
    wait_for("initial held fetch", || attachment_requests(&proxy) == 1).await;
    app.key_mod(KeyCode::Char('w'), KeyModifiers::CONTROL);
    app.wait_frame(|frame| !frame.text.contains("reopen prompt"))
        .await;
    app.key_mod(KeyCode::Char('p'), KeyModifiers::CONTROL);
    app.wait_frame(|frame| frame.text.contains("Command palette"))
        .await;
    app.paste(thread.as_ref());
    app.wait_frame(|frame| frame.text.contains(thread.as_ref()))
        .await;
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| frame.text.contains("reopen prompt"))
        .await;
    wait_for("reopened held fetch", || attachment_requests(&proxy) == 2).await;
    let _ignored = gate_one_tx.send(true);
    sleep(Duration::from_millis(150)).await;
    app.wait_quiet().await;
    let stale = app.snapshot();
    assert!(stale.contains("reopen prompt"));
    assert!(
        stale.contains("[image: reopen.png]"),
        "stale completion must not populate the newer request: {stale}"
    );
    assert!(
        !has_image_glyph(&stale),
        "stale completion must not render an inline image: {stale}"
    );
    let _ignored = gate_two_tx.send(true);
    app.wait_frame(|frame| {
        frame.text.contains("reopen prompt")
            && !frame.text.contains("[image: reopen.png]")
            && has_image_glyph(&frame.text)
    })
    .await;
    let settled = wait_attachment_idle(&proxy, Duration::from_millis(150)).await;
    assert_eq!(
        settled, 2,
        "reopening while a fetch is in flight must not trigger extra refetches"
    );
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_bot_timers_render_in_context_panel() -> Result<()> {
    let mut daemon = TestDaemon::start_with_extra(
        "local",
        "[bots.maya]\nname = \"Maya\"\nharness = \"echo\"\n",
    )
    .await;
    let home = daemon.bot_home("maya").await;
    let _timer = daemon
        .remind("maya", future_deadline_ms(), "Check the deployment")
        .await;
    let root = tempdir().expect("client tempdir");
    let client_config = write_client_config(
        root.path(),
        &daemon.socket,
        &root.path().join("state"),
        None,
    );
    let mut app = TuiHarness::start(client_config, EnvId::local(), Some(home), None, 180, 48);
    app.wait_frame(|frame| {
        frame.text.contains("BOT")
            && frame.text.contains("Next timer")
            && frame.text.contains("Check the deployment")
    })
    .await;
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bot_timers_refresh_when_context_panel_reopens() -> Result<()> {
    let mut daemon = TestDaemon::start_with_extra(
        "local",
        "[bots.maya]\nname = \"Maya\"\nharness = \"echo\"\n",
    )
    .await;
    let home = daemon.bot_home("maya").await;
    let initial = daemon
        .remind("maya", future_deadline_ms(), "Initial timer")
        .await;
    let root = tempdir().expect("client tempdir");
    let client_config = write_client_config(
        root.path(),
        &daemon.socket,
        &root.path().join("state"),
        None,
    );
    let mut app = TuiHarness::start(client_config, EnvId::local(), Some(home), None, 160, 48);
    app.wait_frame(|frame| frame.text.contains("@local")).await;
    app.key_mod(KeyCode::Char(']'), KeyModifiers::CONTROL);
    app.wait_frame(|frame| {
        frame.text.contains("BOT")
            && frame.text.contains("Next timer")
            && frame.text.contains("Initial timer")
    })
    .await;
    daemon.cancel_reminder(initial.id).await;
    let _updated = daemon
        .remind("maya", future_deadline_ms(), "Updated timer")
        .await;
    app.key_mod(KeyCode::Char(']'), KeyModifiers::CONTROL);
    app.wait_frame(|frame| !frame.text.contains("Next timer"))
        .await;
    app.key_mod(KeyCode::Char(']'), KeyModifiers::CONTROL);
    app.wait_frame(|frame| {
        frame.text.contains("Updated timer") && !frame.text.contains("Initial timer")
    })
    .await;
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_only_images_skip_attachment_fetch_entirely() -> Result<()> {
    let mut daemon = TestDaemon::start("local").await;
    let thread = daemon
        .launch_with_attachments(
            &daemon.work.clone(),
            "Fallback image",
            Some("fallback prompt"),
            vec![png_attachment("fallback.png")],
        )
        .await;
    let root = tempdir().expect("client tempdir");
    let proxy = Proxy::start(&daemon.socket, root.path(), ProxySpec::default());
    let client_config =
        write_client_config(root.path(), &proxy.socket, &root.path().join("state"), None);
    let mut app = TuiHarness::start(client_config, EnvId::local(), Some(thread), None, 140, 32);
    app.wait_frame(|frame| {
        frame.text.contains("fallback prompt") && frame.text.contains("[image: fallback.png]")
    })
    .await;
    sleep(Duration::from_millis(150)).await;
    assert_eq!(
        attachment_requests(&proxy),
        0,
        "text-only rendering must not fetch image payloads"
    );
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}
