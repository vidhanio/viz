//! Dropped-acknowledgement retry through the real daemon and `WorkspaceClient`.

mod support;

use std::{
    fs,
    sync::{Arc, atomic::AtomicBool},
    time::Duration,
};

use support::{Proxy, ProxySpec, TestDaemon};
use tokio::time::{sleep, timeout};
use viz_client::{
    ClientOptions, ExponentialBuilder, PromptSubmission, WorkspaceClient,
    protocol::{EntryCursor, EntryData, methods},
};

const PATIENCE: Duration = Duration::from_secs(20);

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one dropped-acknowledgement retry scenario reads in order"
)]
async fn dropped_acknowledgement_retries_same_turn_once() {
    let dir = tempfile::tempdir().expect("tempdir");
    let log_path = dir.path().join("prompts.jsonl");
    let log_text = log_path.to_string_lossy().into_owned();
    let mut daemon = TestDaemon::start(&[("VIZ_MOCK_ACP_PROMPT_LOG", &log_text)]).await;
    let thread = daemon.launch(&daemon.work.clone(), "Retry", None).await;
    let proxy = Proxy::start(
        daemon.socket.clone(),
        daemon.root(),
        ProxySpec {
            drop_send_ack: Arc::new(AtomicBool::new(true)),
            ..ProxySpec::default()
        },
    );
    let options = ClientOptions {
        reconnect: ExponentialBuilder::new()
            .with_min_delay(Duration::from_millis(5))
            .with_max_delay(Duration::from_millis(20))
            .without_max_times(),
        ..ClientOptions::default()
    };
    let client = WorkspaceClient::connect(proxy.endpoint.clone(), options);
    client.wait_connected().await.expect("connect proxy client");
    let submission = PromptSubmission::new(thread.clone(), "retry once");
    let turn_id = submission.turn_id.clone();

    let _dropped = client
        .send(submission.clone())
        .await
        .expect_err("acknowledgement was dropped");
    timeout(PATIENCE, async {
        loop {
            if client
                .call(methods::ThreadGet { id: thread.clone() })
                .await
                .is_ok()
            {
                return;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("reconnected client");

    let turn = client.send(submission).await.expect("retry accepted");
    assert_eq!(turn.turn_id(), &turn_id, "retry returns the committed turn");
    let page = timeout(PATIENCE, async {
        loop {
            let page = daemon
                .client
                .call(methods::ThreadEntries {
                    id: thread.clone(),
                    cursor: EntryCursor::Latest,
                    limit: Some(100),
                })
                .await
                .expect("entries");
            if page.entries.iter().any(|entry| {
                matches!(
                    &entry.data,
                    EntryData::Text { text } if text.contains("echo: retry once")
                )
            }) {
                return page;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("completed turn before timeout");
    let prompts = page
        .entries
        .iter()
        .filter(
            |entry| matches!(&entry.data, EntryData::Prompt { text, .. } if text == "retry once"),
        )
        .count();
    assert_eq!(prompts, 1, "one prompt entry was persisted");

    let log = fs::read_to_string(&log_path).expect("prompt log");
    let executions = log
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|entry| {
            entry["prompt"]
                .as_str()
                .is_some_and(|prompt| prompt.contains("retry once"))
        })
        .count();
    assert_eq!(executions, 1, "the harness executed the prompt once");

    client.close();
    daemon.shutdown().await;
}
