//! Draft persistence and send-clearing tests over per-thread draft files.

mod support;

use std::time::Duration;

use support::{ServerData, TestServer, fast_options, sample_thread, sample_turn};
use tokio::sync::{mpsc, watch};
use viz_client::{
    Drafts, SendDraftError, WorkspaceClient,
    protocol::{Request, RpcError, ThreadId, TurnId, TurnStatus},
};
use viz_config::StateRoot;

async fn wait_thread_send(receiver: &mut mpsc::UnboundedReceiver<Request>) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let request = tokio::time::timeout_at(deadline, receiver.recv())
            .await
            .expect("request before timeout")
            .expect("server log open");
        if matches!(request, Request::ThreadSend { .. }) {
            return;
        }
    }
}

fn sent_texts(requests: &mut mpsc::UnboundedReceiver<Request>) -> Vec<String> {
    let mut texts = Vec::new();
    while let Ok(request) = requests.try_recv() {
        if let Request::ThreadSend { text, .. } = request {
            texts.push(text);
        }
    }
    texts
}

#[tokio::test]
async fn drafts_use_one_atomic_file_per_thread() {
    let directory = tempfile::tempdir().expect("tempdir");
    let state = StateRoot::new(Some(directory.path().to_owned())).expect("state root");
    let path = Drafts::path_for(&state);
    assert_eq!(path, state.client().join("drafts"));
    let first = Drafts::open(&path);
    let second = Drafts::open(&path);
    assert_eq!(first.directory(), path.as_path());
    let thread_one = ThreadId::new();
    let thread_two = ThreadId::new();
    assert_eq!(first.get(&thread_one).await.expect("get"), None);

    first
        .set(&thread_one, "hello\nworld")
        .await
        .expect("set first");
    second.set(&thread_two, "two").await.expect("set second");
    let file_one = path.join(format!("{thread_one}.md"));
    assert_eq!(first.path(&thread_one), file_one);
    assert_eq!(
        std::fs::read_to_string(&file_one).expect("read draft file"),
        "hello\nworld"
    );
    assert_eq!(
        first.get(&thread_one).await.expect("get first"),
        Some("hello\nworld".into())
    );
    assert_eq!(
        first.get(&thread_two).await.expect("get second"),
        Some("two".into())
    );

    second
        .set(&thread_one, "newer")
        .await
        .expect("overwrite same thread");
    assert_eq!(
        first.get(&thread_one).await.expect("get overwritten"),
        Some("newer".into())
    );
    first.remove(&thread_two).await.expect("remove second");
    assert_eq!(first.get(&thread_two).await.expect("get removed"), None);
    assert!(!path.join(format!("{thread_two}.md")).exists());
    first.set(&thread_one, "").await.expect("clear by empty");
    assert_eq!(first.get(&thread_one).await.expect("get cleared"), None);
    assert!(!file_one.exists());
    let names: Vec<String> = std::fs::read_dir(&path)
        .expect("read drafts directory")
        .map(|entry| {
            entry
                .expect("directory entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert_eq!(names.len(), 0);
}

#[tokio::test]
async fn send_draft_failure_preserves_and_success_clears() {
    let thread = sample_thread(ThreadId::new(), "Draft target");
    let mut data = ServerData::new(thread.clone());
    data.send_result = Err(RpcError::unavailable("harness offline"));
    let (log_tx, mut log_rx) = mpsc::unbounded_channel();
    data.log = Some(log_tx);
    let server = TestServer::start(data.clone());
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    let directory = tempfile::tempdir().expect("tempdir");
    let path = directory.path().join("drafts");
    let drafts = Drafts::open(&path);
    let other_store = Drafts::open(&path);
    let other_thread = ThreadId::new();
    other_store
        .set(&other_thread, "other draft")
        .await
        .expect("set other draft");
    drafts.set(&thread.id, "fix bug").await.expect("set draft");

    let error = client
        .send_draft(&drafts, thread.id.clone(), Vec::new())
        .await
        .expect_err("send fails");
    assert!(matches!(error, SendDraftError::Send(_)));
    assert_eq!(
        drafts.get(&thread.id).await.expect("get draft"),
        Some("fix bug".into())
    );
    assert!(drafts.path(&thread.id).exists());
    assert_eq!(sent_texts(&mut log_rx), vec!["fix bug".to_owned()]);

    let turn = sample_turn(&thread.id, TurnId::new(), 1, TurnStatus::Queued, "fix bug");
    let mut success = data;
    success.send_result = Ok(turn.clone());
    server.update(success);
    let sent = client
        .send_draft(&drafts, thread.id.clone(), Vec::new())
        .await
        .expect("send succeeds");
    assert_eq!(sent.turn, turn);
    assert!(sent.clear_error.is_none());
    assert_eq!(drafts.get(&thread.id).await.expect("get cleared"), None);
    assert!(!drafts.path(&thread.id).exists());
    assert_eq!(
        other_store.get(&other_thread).await.expect("get other"),
        Some("other draft".into())
    );
    assert_eq!(sent_texts(&mut log_rx), vec!["fix bug".to_owned()]);
}

#[tokio::test]
async fn send_draft_keeps_newer_edit_during_pending_send() {
    let thread = sample_thread(ThreadId::new(), "Draft target");
    let (gate_tx, gate_rx) = watch::channel(false);
    let mut data = ServerData::new(thread.clone());
    data.send_gate = Some(gate_rx);
    data.send_result = Ok(sample_turn(
        &thread.id,
        TurnId::new(),
        1,
        TurnStatus::Queued,
        "original",
    ));
    let (log_tx, mut log_rx) = mpsc::unbounded_channel();
    data.log = Some(log_tx);
    let server = TestServer::start(data);
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    let directory = tempfile::tempdir().expect("tempdir");
    let drafts = Drafts::open(directory.path().join("drafts"));
    drafts.set(&thread.id, "original").await.expect("set draft");

    let send_future = client.send_draft(&drafts, thread.id.clone(), Vec::new());
    let edit_future = async {
        wait_thread_send(&mut log_rx).await;
        drafts.set(&thread.id, "edited").await.expect("edit draft");
        let _sent = gate_tx.send(true);
    };
    let (sent, ()) = tokio::join!(send_future, edit_future);
    let sent = sent.expect("send succeeds");
    assert!(sent.clear_error.is_none());
    assert_eq!(
        drafts.get(&thread.id).await.expect("get draft"),
        Some("edited".into())
    );
}

#[tokio::test]
async fn send_draft_surfaces_clear_error_after_acceptance() {
    let thread = sample_thread(ThreadId::new(), "Draft target");
    let (gate_tx, gate_rx) = watch::channel(false);
    let mut data = ServerData::new(thread.clone());
    data.send_gate = Some(gate_rx);
    data.send_result = Ok(sample_turn(
        &thread.id,
        TurnId::new(),
        1,
        TurnStatus::Queued,
        "original",
    ));
    let (log_tx, mut log_rx) = mpsc::unbounded_channel();
    data.log = Some(log_tx);
    let server = TestServer::start(data);
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");
    let directory = tempfile::tempdir().expect("tempdir");
    let drafts = Drafts::open(directory.path().join("drafts"));
    drafts.set(&thread.id, "original").await.expect("set draft");
    let path = drafts.path(&thread.id);

    let send_future = client.send_draft(&drafts, thread.id.clone(), Vec::new());
    let sabotage = async {
        wait_thread_send(&mut log_rx).await;
        std::fs::remove_file(&path).expect("remove draft file");
        std::fs::create_dir(&path).expect("replace draft with directory");
        let _sent = gate_tx.send(true);
    };
    let (sent, ()) = tokio::join!(send_future, sabotage);
    let sent = sent.expect("accepted prompt");
    assert!(sent.clear_error.is_some());
}
