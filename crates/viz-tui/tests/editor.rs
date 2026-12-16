//! Plain composer editing, mouse positioning, and `$EDITOR` handoff through
//! the real runtime seam.
#![expect(
    clippy::panic,
    clippy::wildcard_enum_match_arm,
    reason = "integration tests assert against known fixtures"
)]

mod support;

use std::time::Duration;

use crossterm::event::{KeyCode, KeyModifiers};
use support::{TestDaemon, TuiHarness};
use tokio::time::{sleep, timeout};
use viz_client::protocol::{EntryCursor, EntryData, Request, Response, ThreadId};
use viz_tui::TuiError;

async fn prompt_texts(daemon: &TestDaemon, id: &ThreadId) -> Vec<String> {
    let response = daemon
        .client
        .request(Request::ThreadEntries {
            id: id.clone(),
            cursor: EntryCursor::Latest,
            limit: Some(100),
        })
        .await
        .expect("thread entries");
    match response {
        Response::Entries { entries, .. } => entries
            .into_iter()
            .filter_map(|entry| match entry.data {
                EntryData::Prompt { text, .. } => Some(text),
                _ => None,
            })
            .collect(),
        other => panic!("unexpected entries response: {other:?}"),
    }
}

async fn wait_prompts(daemon: &TestDaemon, id: &ThreadId, count: usize) -> Vec<String> {
    timeout(Duration::from_secs(10), async {
        loop {
            let texts = prompt_texts(daemon, id).await;
            if texts.len() == count {
                return texts;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {count} prompts"))
}

async fn submit_and_expect(app: &mut TuiHarness, id: &ThreadId, count: usize, expected: &str) {
    app.key(KeyCode::Enter);
    let texts = wait_prompts(&app.daemon, id, count).await;
    assert_eq!(texts.last().map(String::as_str), Some(expected));
    app.wait_frame(|frame| frame.raw.contains("Type a message"))
        .await;
    app.daemon
        .wait_thread(id, "turn finished", |detail| {
            detail.running_turn.is_none() && detail.queued_turns.is_empty()
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plain_editing_keys_and_newlines() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let id = daemon.launch(&daemon.work.clone(), "Input", None).await;
    let mut app = TuiHarness::new(daemon, Some(id.clone()), None, 80, 24, None).await;
    app.wait_text("Input · idle").await;

    // Home/End and Delete/Backspace.
    app.type_text("hello");
    app.key(KeyCode::Home);
    app.key(KeyCode::Delete);
    app.key(KeyCode::End);
    app.key(KeyCode::Backspace);
    submit_and_expect(&mut app, &id, 1, "ell").await;

    // Ctrl+Left word motion.
    app.type_text("one two");
    app.key_mod(KeyCode::Left, KeyModifiers::CONTROL);
    app.type_text("X");
    submit_and_expect(&mut app, &id, 2, "one Xtwo").await;

    // Alt+b word motion.
    app.type_text("one two");
    app.key_mod(KeyCode::Char('b'), KeyModifiers::ALT);
    app.type_text("Y");
    submit_and_expect(&mut app, &id, 3, "one Ytwo").await;

    // Shift+Enter and Alt+Enter insert newlines; Enter submits.
    app.type_text("line1");
    app.key_mod(KeyCode::Enter, KeyModifiers::SHIFT);
    app.type_text("line2");
    app.key_mod(KeyCode::Enter, KeyModifiers::ALT);
    app.type_text("line3");
    submit_and_expect(&mut app, &id, 4, "line1\nline2\nline3").await;

    // tui-textarea defaults for undo/redo.
    app.type_text("abc");
    app.key_mod(KeyCode::Char('u'), KeyModifiers::CONTROL);
    app.key_mod(KeyCode::Char('r'), KeyModifiers::CONTROL);
    submit_and_expect(&mut app, &id, 5, "abc").await;

    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn paste_sanitization_and_unsupported_slash_preserve_input() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let id = daemon.launch(&daemon.work.clone(), "Paste", None).await;
    let mut app = TuiHarness::new(daemon, Some(id.clone()), None, 80, 24, None).await;
    app.wait_text("Paste · idle").await;
    app.paste("\x1bhello\x07");
    app.wait_frame(|frame| frame.raw.contains("hello")).await;
    app.key(KeyCode::Enter);
    let texts = wait_prompts(&app.daemon, &id, 1).await;
    assert_eq!(texts, vec!["hello".to_owned()]);
    app.wait_frame(|frame| frame.raw.contains("Type a message"))
        .await;
    app.type_text("/usage");
    app.key(KeyCode::Enter);
    app.wait_text("not available in the TUI").await;
    let frame = app.last.as_ref().expect("frame");
    assert!(
        frame.raw.contains("/usage"),
        "input preserved:\n{}",
        frame.raw
    );
    assert_eq!(
        prompt_texts(&app.daemon, &id).await,
        vec!["hello".to_owned()]
    );
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wrapped_single_line_arrow_motion_across_display_rows() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let id = daemon.launch(&daemon.work.clone(), "Wrapped", None).await;
    let mut app = TuiHarness::new(daemon, Some(id.clone()), None, 80, 24, None).await;
    app.wait_text("Wrapped · idle").await;
    let original: String = (0..90)
        .map(|index| char::from(b'a' + u8::try_from(index % 26).unwrap()))
        .collect();
    let expected = format!("{}{}", &original[..55], &original[56..]);
    app.type_text(&original);
    app.wait_frame(|frame| frame.raw.contains(&original[10..25]))
        .await;
    app.key(KeyCode::Home);
    app.key(KeyCode::Down);
    app.key(KeyCode::Delete);
    submit_and_expect(&mut app, &id, 1, &expected).await;
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn composer_click_places_caret() -> Result<(), TuiError> {
    let daemon = TestDaemon::start(&[]).await;
    let id = daemon.launch(&daemon.work.clone(), "Click", None).await;
    let mut app = TuiHarness::new(daemon, Some(id.clone()), None, 80, 24, None).await;
    app.wait_text("Click · idle").await;
    app.type_text("hello");
    app.wait_frame(|frame| frame.raw.contains("hello")).await;
    let (column, row) = app.position_of("hello");
    app.click(column.saturating_add(2), row);
    app.type_text("X");
    submit_and_expect(&mut app, &id, 1, "heXllo").await;
    app.shutdown_ok().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[expect(
    unsafe_code,
    reason = "this isolated test process sets VISUAL to its editor fixture"
)]
async fn external_editor_handoff_rewrites_composer_and_draft() -> Result<(), TuiError> {
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/editor.sh");
    // SAFETY: nextest runs each integration test in its own process, and no
    // other test reads VISUAL.
    unsafe {
        std::env::set_var("VISUAL", &script);
    }
    let daemon = TestDaemon::start(&[]).await;
    let id = daemon.launch(&daemon.work.clone(), "Editor", None).await;
    let draft = daemon.drafts().join(format!("{id}.md"));
    let mut app = TuiHarness::new(daemon, Some(id.clone()), None, 80, 24, None).await;
    app.wait_text("Editor · idle").await;
    app.type_text("before");
    app.wait_frame(|frame| frame.raw.contains("before")).await;
    app.key_mod(KeyCode::Char('g'), KeyModifiers::CONTROL);
    let frame = app
        .wait_frame(|frame| {
            frame.raw.contains("edited via editor")
                && frame.raw.contains("second line")
                && frame.raw.contains("Ctrl+G")
        })
        .await;
    assert!(frame.raw.contains("edited via editor"), "{}", frame.raw);
    let raw = app.wait_raw_contains(b"<resume>").await;
    let suspend = raw
        .windows(b"<suspend>".len())
        .position(|window| window == b"<suspend>")
        .expect("suspend marker");
    let resume = raw
        .windows(b"<resume>".len())
        .position(|window| window == b"<resume>")
        .expect("resume marker");
    assert!(suspend < resume, "suspend/resume order: {raw:?}");
    timeout(Duration::from_secs(10), async {
        loop {
            if std::fs::read_to_string(&draft).ok().as_deref()
                == Some("edited via editor\nsecond line")
            {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("edited draft persisted");
    submit_and_expect(&mut app, &id, 1, "edited via editor\nsecond line").await;
    app.shutdown_ok().await;
    Ok(())
}
