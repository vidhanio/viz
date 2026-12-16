//! Snapshot scenes rendered by the real runtime against a sandboxed daemon.

mod support;

use crossterm::event::KeyCode;
use support::{TestDaemon, TuiHarness};
use viz_tui::TuiError;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_workspace_scene() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let mut app = TuiHarness::new(daemon, None, None, 80, 24, None).await;
    app.wait_frame(|frame| {
        frame.text.contains("viz · test") && frame.text.contains("No threads yet")
    })
    .await;
    insta::assert_snapshot!("empty_workspace_scene", app.snapshot());
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn thread_echo_scene() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let id = daemon
        .launch(&daemon.work.clone(), "Echo scene", Some("hello"))
        .await;
    daemon
        .wait_thread(&id, "echo answer", |detail| {
            detail.running_turn.is_none() && detail.queued_turns.is_empty()
        })
        .await;
    let mut app = TuiHarness::new(daemon, Some(id), None, 80, 24, None).await;
    app.wait_text("echo: hello").await;
    insta::assert_snapshot!("thread_echo_scene", app.snapshot());
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn permission_prompt_scene() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let id = daemon
        .launch(
            &daemon.work.clone(),
            "Permission scene",
            Some("approve-choices"),
        )
        .await;
    daemon
        .wait_thread(&id, "pending permission", |detail| {
            detail.pending_question.is_some()
        })
        .await;
    let mut app = TuiHarness::new(daemon, Some(id), None, 80, 24, None).await;
    app.wait_frame(|frame| {
        frame.text.contains("permission")
            && frame.text.contains("Allow once")
            && frame.text.contains("Reject always")
    })
    .await;
    insta::assert_snapshot!("permission_prompt_scene", app.snapshot());
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slash_completion_popup_scene() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let app = TuiHarness::new(daemon, None, None, 80, 24, None).await;
    let mut app = app;
    app.wait_frame(|frame| frame.text.contains("No threads yet"))
        .await;
    app.key(KeyCode::Char('/'));
    app.wait_frame(|frame| frame.text.contains("/new") && frame.text.contains("/stop"))
        .await;
    insta::assert_snapshot!("slash_completion_popup_scene", app.snapshot());
    app.shutdown_ok().await;
    Ok(())
}
