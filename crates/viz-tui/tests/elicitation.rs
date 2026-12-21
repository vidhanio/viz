//! Real-daemon elicitation tests: failed answer preservation and clipped forms.
#![expect(
    clippy::too_many_lines,
    clippy::wildcard_enum_match_arm,
    reason = "integration scenarios stay linear and explicit"
)]

mod support;

use std::time::Duration;

use anyhow::Result;
use crossterm::event::KeyCode;
use support::{PATIENCE, Proxy, ProxySpec, TestDaemon, TuiHarness, write_client_config};
use tempfile::tempdir;
use tokio::time::{sleep, timeout};
use viz_app::{
    EnvId,
    protocol::{Request, methods},
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_elicitation_preserves_edits_and_shows_error() -> Result<()> {
    let mut daemon = TestDaemon::start("local").await;
    let thread = daemon
        .launch(&daemon.work.clone(), "Question", Some("ask"))
        .await;
    daemon
        .wait_thread(&thread, "pending question", |detail| {
            detail.pending_question.is_some()
        })
        .await;
    let root = tempdir().expect("client tempdir");
    let proxy = Proxy::start(
        &daemon.socket,
        root.path(),
        ProxySpec {
            answer_failures: 1,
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
    app.wait_frame(|frame| {
        frame.text.contains("Input requested")
            && frame.text.contains("Which color?")
            && frame.text.contains("Enter accept")
    })
    .await;
    app.type_text("blue");
    app.wait_frame(|frame| frame.text.contains("blue")).await;
    app.key(KeyCode::Enter);
    app.wait_frame(|frame| {
        frame.text.contains("injected answer failure")
            && frame.text.contains("blue")
            && frame.text.contains("Input requested")
            && frame.text.contains("Which color?")
    })
    .await;
    let detail = daemon.thread(&thread).await;
    assert!(
        detail.pending_question.is_some(),
        "failed answer must not close the server question"
    );
    app.key(KeyCode::Enter);
    daemon.wait_entry_text(&thread, "color blue").await;
    app.wait_frame(|frame| frame.text.contains("color blue"))
        .await;
    let answers = proxy
        .requests()
        .iter()
        .filter(|request| matches!(request, Request::QuestionAnswer(_)))
        .count();
    assert_eq!(answers, 2);
    assert_eq!(
        proxy
            .requests()
            .iter()
            .filter_map(|request| match request {
                Request::QuestionAnswer(methods::QuestionAnswer { answer, .. }) => {
                    Some(answer.clone())
                }
                _ => None,
            })
            .count(),
        2
    );
    daemon
        .wait_thread(&thread, "form closed", |detail| {
            detail.pending_question.is_none() && detail.running_turn.is_none()
        })
        .await;
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clipped_question_shows_resize_and_only_cancels() -> Result<()> {
    let mut daemon = TestDaemon::start("local").await;
    let thread = daemon
        .launch(&daemon.work.clone(), "Clipped", Some("question"))
        .await;
    daemon
        .wait_thread(&thread, "pending question", |detail| {
            detail.pending_question.is_some()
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
        24,
        6,
    );
    let frame = app
        .wait_frame(|frame| {
            frame.text.contains("resize") || frame.text.contains("terminal too small")
        })
        .await;
    assert!(frame.text.contains("resize"), "{}", frame.text);
    for key in [
        KeyCode::Char('y'),
        KeyCode::Char('1'),
        KeyCode::Enter,
        KeyCode::Down,
        KeyCode::Enter,
    ] {
        app.key(key);
    }
    sleep(Duration::from_millis(150)).await;
    let detail = daemon.thread(&thread).await;
    assert!(
        detail.pending_question.is_some(),
        "clipped form must not submit invisible answers"
    );
    assert!(detail.running_turn.is_some());
    app.wait_quiet().await;
    app.key(KeyCode::Esc);
    let detail = timeout(PATIENCE, async {
        loop {
            let detail = daemon.thread(&thread).await;
            if detail.pending_question.is_none() && detail.running_turn.is_none() {
                return detail;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("cancel completes");
    assert!(detail.pending_question.is_none());
    app.finish().await?;
    daemon.shutdown().await;
    Ok(())
}
