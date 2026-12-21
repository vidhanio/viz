//! Runtime regressions for async render data: delayed thread baselines,
//! attachment retry, and read-only bot timers.
#![expect(
    clippy::panic,
    clippy::too_many_lines,
    reason = "runtime scenarios coordinate real daemon, proxy, and TUI frames"
)]

mod support;

use std::{io::Cursor, time::Duration};

use anyhow::Result;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use crossterm::event::{KeyCode, KeyModifiers};
use image::{ImageFormat, RgbImage};
use support::{
    PATIENCE, Proxy, ProxySpec, TestDaemon, TuiHarness, proxy::ProxyMethod, write_client_config,
};
use tempfile::tempdir;
use tokio::time::{sleep, timeout};
use viz_app::{
    EnvId,
    protocol::{AttachmentInput, Request},
};
use viz_tui::Images;

fn png_attachment(name: &str) -> AttachmentInput {
    let mut bytes = Vec::new();
    RgbImage::from_pixel(8, 4, image::Rgb([200, 30, 40]))
        .write_to(&mut Cursor::new(&mut bytes), ImageFormat::Png)
        .expect("encode png");
    AttachmentInput {
        name: name.into(),
        mime: "image/png".into(),
        data_base64: STANDARD.encode(bytes),
    }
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
    daemon
        .wait_thread(&thread, "baseline prompt", |detail| {
            detail.summary.id == thread && detail.pending_question.is_none()
        })
        .await;
    let root = tempdir().expect("client tempdir");
    let proxy = Proxy::start(&daemon.socket, root.path(), ProxySpec::default());
    let (gate_tx, gate_rx) = tokio::sync::watch::channel(false);
    proxy.hold_next(ProxyMethod::Subscribe, gate_rx);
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
    daemon
        .wait_thread(&first, "first prompt", |detail| {
            detail.summary.id == first && detail.pending_question.is_none()
        })
        .await;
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
        Some(first.clone()),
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
async fn real_bot_timers_render_in_context_panel() -> Result<()> {
    let mut daemon = TestDaemon::start_with_extra(
        "local",
        "[bots.maya]\nname = \"Maya\"\nharness = \"echo\"\n",
    )
    .await;
    let home = daemon.bot_home("maya").await;
    daemon
        .remind("maya", 1_700_000_000_000, "Check the deployment")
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
