//! Thread actor behavior over the real RPC transport and `echo_acp.py` fixture.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use tempfile::TempDir;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::UnixStream,
};
use viz_protocol::{
    AttachmentInput, EntryData, ErrorCode, Event, Prompt, Question, QuestionAnswer, Request,
    Response, RpcError, ThreadDetail, ThreadStatus, TurnOrigin, TurnOutcome, TurnStatus,
    WaitOutcome, WireMessage,
};
use viz_rpc::{Client, Error as RpcClientError, decode_message, encode_message};
use viz_server::{Server, store::Store};

const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../viz/tests/fixtures/echo_acp.py"
);
const PATIENCE: Duration = Duration::from_secs(20);

struct Sandbox {
    dir: TempDir,
    config: PathBuf,
    socket: PathBuf,
    state: PathBuf,
}

impl Sandbox {
    fn new(with_harness: bool) -> Self {
        let dir = tempfile::tempdir().expect("temporary directory");
        let root = dir.path();
        let sandbox = Self {
            socket: root.join("run/rpc.sock"),
            state: root.join("state"),
            config: root.join("config.toml"),
            dir,
        };
        let text = if with_harness {
            format!(
                "[server]\nenvironment = \"test\"\nsocket = {:?}\nstate_dir = {:?}\n\n\
                 [server.harnesses.echo]\ncommand = \"env\"\nargs = [\"python3\", {:?}]\n",
                sandbox.socket.to_str().expect("UTF-8 socket"),
                sandbox.state.to_str().expect("UTF-8 state"),
                FIXTURE,
            )
        } else {
            format!(
                "[server]\nenvironment = \"test\"\nsocket = {:?}\nstate_dir = {:?}\n",
                sandbox.socket.to_str().expect("UTF-8 socket"),
                sandbox.state.to_str().expect("UTF-8 state"),
            )
        };
        fs::write(&sandbox.config, text).expect("write config");
        sandbox
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    fn extend_config(&self, extra: &str) {
        let mut text = fs::read_to_string(&self.config).expect("read config");
        text.push_str(extra);
        fs::write(&self.config, text).expect("write config");
    }

    async fn start(&self) -> (Server, Client) {
        let server = Server::start(Some(&self.config))
            .await
            .expect("start server");
        let client = Client::connect_unix(&self.socket)
            .await
            .expect("connect client");
        (server, client)
    }

    async fn store(&self) -> Store {
        fs::create_dir_all(self.state.join("test")).expect("state directory");
        Store::open(self.state.join("test/viz.sqlite"))
            .await
            .expect("open store")
    }
}

async fn rpc_ok(client: &Client, request: Request) -> Response {
    client.call(request).await.expect("RPC succeeds")
}

#[expect(
    clippy::panic,
    clippy::wildcard_enum_match_arm,
    reason = "test helper extracts the expected wire variant"
)]
fn thread(response: Response) -> ThreadDetail {
    match response {
        Response::Thread(detail) => *detail,
        other => panic!("expected thread detail, got {other:?}"),
    }
}

#[expect(
    clippy::panic,
    clippy::wildcard_enum_match_arm,
    reason = "test helper extracts the expected wire variant"
)]
fn subscribed(response: Response) -> (ThreadDetail, Vec<viz_protocol::Entry>, bool) {
    match response {
        Response::ThreadSubscribed {
            detail,
            entries,
            has_more,
            ..
        } => (*detail, entries, has_more),
        other => panic!("expected thread subscription, got {other:?}"),
    }
}

#[expect(
    clippy::panic,
    clippy::wildcard_enum_match_arm,
    reason = "test helper extracts the expected wire variant"
)]
fn wait_outcome(response: Response) -> WaitOutcome {
    match response {
        Response::Wait { outcome } => outcome,
        other => panic!("expected wait response, got {other:?}"),
    }
}

#[expect(clippy::panic, reason = "test helper reports an unexpected RPC error")]
async fn rpc_err(client: &Client, request: Request) -> RpcError {
    match client.call(request).await {
        Err(RpcClientError::Rpc(error)) => error,
        other => panic!("expected RPC error, got {other:?}"),
    }
}

fn launch(cwd: &Path, prompt: &str) -> Request {
    Request::ThreadLaunch {
        thread_id: None,
        turn_id: None,
        cwd: cwd.to_string_lossy().into_owned(),
        parent: None,
        title: Some("Actor".to_owned()),
        worktree_branch: None,
        harness: Some("echo".to_owned()),
        model: None,
        options: BTreeMap::new(),
        permissions: None,
        prompt: Some(prompt.to_owned()),
        attachments: Vec::new(),
    }
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    clippy::wildcard_enum_match_arm,
    reason = "one end-to-end actor workflow reads in order"
)]
async fn thread_rpc_lifecycle_goes_through_the_actor() {
    let sandbox = Sandbox::new(true);
    let work = sandbox.root().join("work");
    fs::create_dir(&work).expect("create work directory");
    let (server, client) = sandbox.start().await;

    let Response::WorkspaceSnapshot(snapshot) = rpc_ok(&client, Request::WorkspaceSnapshot).await
    else {
        panic!("expected snapshot");
    };
    assert_eq!(snapshot.harnesses.len(), 1);
    assert_eq!(snapshot.harnesses[0].id, "echo");
    assert!(snapshot.harnesses[0].default);

    let launched = thread(rpc_ok(&client, launch(&work, "ask")).await);
    let thread_id = launched.summary.id.clone();
    assert_eq!(launched.permissions, viz_protocol::PermissionPolicy::Ask);
    let outcome = wait_outcome(
        rpc_ok(
            &client,
            Request::ThreadWait {
                id: thread_id.clone(),
                timeout_ms: Some(10_000),
            },
        )
        .await,
    );
    let WaitOutcome::WaitingQuestion { question } = outcome else {
        panic!("expected pending question, got {outcome:?}");
    };
    let Response::WorkspaceSnapshot(snapshot) = rpc_ok(&client, Request::WorkspaceSnapshot).await
    else {
        panic!("expected snapshot");
    };
    assert_eq!(
        snapshot
            .threads
            .iter()
            .find(|thread| thread.id == thread_id)
            .map(|thread| thread.status),
        Some(ThreadStatus::WaitingQuestion)
    );
    let detail = thread(
        rpc_ok(
            &client,
            Request::ThreadGet {
                id: thread_id.clone(),
            },
        )
        .await,
    );
    assert_eq!(detail.summary.status, ThreadStatus::WaitingQuestion);
    let Question::Form { id, .. } = question else {
        panic!("expected form question");
    };
    rpc_ok(
        &client,
        Request::QuestionAnswer {
            thread_id: thread_id.clone(),
            request_id: id,
            answer: QuestionAnswer::Accept {
                fields: BTreeMap::from([("color".to_owned(), serde_json::json!("red"))]),
            },
        },
    )
    .await;
    assert_eq!(
        wait_outcome(
            rpc_ok(
                &client,
                Request::ThreadWait {
                    id: thread_id.clone(),
                    timeout_ms: Some(10_000),
                },
            )
            .await,
        ),
        WaitOutcome::Completed {
            status: TurnOutcome::Completed,
            answer: Some("echo: color red".to_owned()),
            error: None,
        }
    );

    let (baseline, _, _) = subscribed(
        rpc_ok(
            &client,
            Request::ThreadSubscribe {
                id: thread_id.clone(),
            },
        )
        .await,
    );
    assert_eq!(baseline.summary.id, thread_id);
    assert_eq!(baseline.queued_turns, Vec::new());

    let mut events = client.subscribe_events().expect("event stream");
    let turn = match rpc_ok(
        &client,
        Request::ThreadSend {
            id: thread_id.clone(),
            text: "mixed".to_owned(),
            attachments: Vec::new(),
        },
    )
    .await
    {
        Response::Turn(turn) => turn,
        other => panic!("expected turn, got {other:?}"),
    };
    assert_eq!(turn.status, TurnStatus::Queued);
    let turn_id = turn.id;
    loop {
        let event = tokio::time::timeout(PATIENCE, events.recv())
            .await
            .expect("event before timeout")
            .expect("event stream open");
        if let Event::TurnUpserted(turn) = &event
            && turn.id == turn_id
            && turn.status == TurnStatus::Completed
        {
            break;
        }
    }

    let updated = thread(
        rpc_ok(
            &client,
            Request::ThreadUpdate {
                id: thread_id.clone(),
                title: Some("Renamed".to_owned()),
                archived: None,
                unread: None,
                harness: viz_protocol::Patch::Unchanged,
                model: viz_protocol::Patch::Unchanged,
                options: None,
                permissions: Some(viz_protocol::PermissionPolicy::Allow),
            },
        )
        .await,
    );
    assert_eq!(updated.summary.title, "Renamed");
    assert_eq!(updated.permissions, viz_protocol::PermissionPolicy::Allow);

    let moved = sandbox.root().join("moved");
    fs::create_dir(&moved).expect("create moved directory");
    let moved_text = moved.to_string_lossy().into_owned();
    let moved = thread(
        rpc_ok(
            &client,
            Request::ThreadMove {
                id: thread_id.clone(),
                cwd: moved_text.clone(),
            },
        )
        .await,
    );
    assert_eq!(moved.summary.cwd, moved_text);
    rpc_ok(
        &client,
        Request::ThreadStop {
            id: thread_id.clone(),
        },
    )
    .await;
    rpc_ok(
        &client,
        Request::ThreadDelete {
            id: thread_id.clone(),
        },
    )
    .await;
    let error = rpc_err(&client, Request::ThreadGet { id: thread_id }).await;
    assert_eq!(error.code, ErrorCode::NotFound);
    server.shutdown().await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one stalled bot-home commit exercises snapshot and stop responsiveness"
)]
async fn stalled_home_commit_does_not_block_status_or_unrelated_stop() {
    use std::os::unix::fs::PermissionsExt as _;

    let sandbox = Sandbox::new(true);
    sandbox.extend_config("\n[bots.keeper]\nharness = \"echo\"\n");
    let work = sandbox.root().join("work");
    fs::create_dir(&work).expect("create work directory");
    let (server, client) = sandbox.start().await;
    let Response::WorkspaceSnapshot(snapshot) = rpc_ok(&client, Request::WorkspaceSnapshot).await
    else {
        panic!("expected snapshot");
    };
    let home = snapshot
        .bots
        .iter()
        .find(|bot| bot.handle == "keeper")
        .expect("bot catalog entry")
        .home_thread
        .clone();
    let home_path = sandbox.state.join("bots/keeper");
    let status = std::process::Command::new("git")
        .arg("init")
        .args(["--quiet", "--initial-branch=main"])
        .arg(&home_path)
        .status()
        .expect("git init");
    assert!(status.success());
    for (key, value) in [("user.name", "Test"), ("user.email", "test@example.com")] {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(&home_path)
            .args(["config", key, value])
            .status()
            .expect("git config");
        assert!(status.success());
    }
    let commit_gate = sandbox.root().join("commit-gate");
    let commit_started = sandbox.root().join("commit-started");
    let filter = sandbox.root().join("stall-filter.sh");
    fs::write(
        &filter,
        format!(
            "#!/bin/sh\ntouch {commit_started:?}\nwhile [ ! -f {commit_gate:?} ]; \
             do sleep 0.01; done\ncat\n"
        ),
    )
    .expect("write filter");
    fs::set_permissions(&filter, fs::Permissions::from_mode(0o755)).expect("chmod filter");
    let status = std::process::Command::new("git")
        .arg("-C")
        .arg(&home_path)
        .args(["config", "filter.stall.clean"])
        .arg(&filter)
        .status()
        .expect("configure filter");
    assert!(status.success());
    fs::write(home_path.join(".gitattributes"), "MEMORY.md filter=stall\n")
        .expect("write gitattributes");

    rpc_ok(
        &client,
        Request::ThreadSend {
            id: home.clone(),
            text: "remember blocked".to_owned(),
            attachments: Vec::new(),
        },
    )
    .await;
    tokio::time::timeout(PATIENCE, async {
        while !commit_started.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("home commit started");

    let snapshot = tokio::time::timeout(
        Duration::from_secs(2),
        rpc_ok(&client, Request::WorkspaceSnapshot),
    )
    .await
    .expect("snapshot is not blocked by the home commit");
    assert!(matches!(snapshot, Response::WorkspaceSnapshot(_)));

    let stop_gate = sandbox.root().join("stop-hold");
    let unrelated = thread(
        rpc_ok(
            &client,
            launch(&work, &format!("hold {}", stop_gate.display())),
        )
        .await,
    );
    let stop_started = PathBuf::from(format!("{}.started", stop_gate.display()));
    tokio::time::timeout(PATIENCE, async {
        while !stop_started.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("unrelated held turn started");
    let stopped = tokio::time::timeout(
        Duration::from_secs(2),
        rpc_ok(
            &client,
            Request::ThreadStop {
                id: unrelated.summary.id,
            },
        ),
    )
    .await
    .expect("unrelated stop is not blocked");
    assert!(matches!(stopped, Response::Ok));

    let mut saturated = UnixStream::connect(&sandbox.socket)
        .await
        .expect("ordinary saturation connection");
    for id in 1..=33 {
        write_frame(
            &mut saturated,
            &WireMessage::Request {
                id,
                request: Request::ThreadGet { id: home.clone() },
            },
        )
        .await;
    }
    let frame = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut saturated))
        .await
        .expect("rejected ordinary request answers promptly");
    let WireMessage::Response { id: 33, result } = frame else {
        panic!("expected ordinary saturation rejection, got {frame:?}");
    };
    assert_eq!(
        result.expect_err("ordinary saturation rejects").code,
        ErrorCode::Unavailable
    );

    tokio::time::timeout(Duration::from_secs(2), server.shutdown())
        .await
        .expect("shutdown cancels the stalled home commit");
    fs::write(&commit_gate, "go").expect("release home commit");
    let repository = viz_git::Repository::open(&home_path)
        .await
        .expect("open home repository after shutdown");
    let committed = tokio::time::timeout(PATIENCE, repository.commit_all("after shutdown"))
        .await
        .expect("subsequent home commit finishes")
        .expect("subsequent home commit succeeds");
    assert!(
        committed.is_some(),
        "subsequent home commit created a commit"
    );
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    clippy::wildcard_enum_match_arm,
    reason = "one saturated wait workflow reads in order"
)]
async fn saturated_waits_reject_excess_and_still_stop() {
    let sandbox = Sandbox::new(true);
    let work = sandbox.root().join("work");
    fs::create_dir(&work).expect("create work directory");
    let gate = sandbox.root().join("hold-closed");
    let (server, client) = sandbox.start().await;
    let launched =
        thread(rpc_ok(&client, launch(&work, &format!("hold {}", gate.display()))).await);
    let thread_id = launched.summary.id;
    let started = PathBuf::from(format!("{}.started", gate.display()));
    tokio::time::timeout(PATIENCE, async {
        while !started.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("held turn started");

    let mut raw = UnixStream::connect(&sandbox.socket)
        .await
        .expect("raw connection");
    for id in 1..=256 {
        write_frame(
            &mut raw,
            &WireMessage::Request {
                id,
                request: Request::ThreadWait {
                    id: thread_id.clone(),
                    timeout_ms: None,
                },
            },
        )
        .await;
    }
    write_frame(
        &mut raw,
        &WireMessage::Request {
            id: 257,
            request: Request::ThreadWait {
                id: thread_id.clone(),
                timeout_ms: None,
            },
        },
    )
    .await;
    write_frame(
        &mut raw,
        &WireMessage::Request {
            id: 258,
            request: Request::ThreadStop {
                id: thread_id.clone(),
            },
        },
    )
    .await;

    let mut rejected = false;
    let mut stopped = false;
    while !rejected || !stopped {
        let frame = tokio::time::timeout(PATIENCE, read_frame(&mut raw))
            .await
            .expect("response before timeout");
        match frame {
            WireMessage::Response { id: 257, result } => {
                let error = result.expect_err("excess wait rejected");
                assert_eq!(error.code, ErrorCode::Unavailable);
                rejected = true;
            }
            WireMessage::Response { id: 258, result } => {
                assert_eq!(result.expect("stop succeeds"), Response::Ok);
                stopped = true;
            }
            WireMessage::Event { .. } => {}
            other => panic!("unexpected frame: {other:?}"),
        }
    }
    server.shutdown().await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one oversized-frame workflow reads in order"
)]
async fn oversized_subscribe_baseline_does_not_start_forwarding() {
    let sandbox = Sandbox::new(false);
    let work = sandbox.root().join("work");
    fs::create_dir(&work).expect("create work directory");
    let store = sandbox.store().await;
    let thread = store
        .create_thread({
            let mut thread = viz_server::store::NewThread::new(
                work.to_string_lossy().into_owned(),
                work.to_string_lossy().into_owned(),
            );
            thread.title = "oversized".to_owned();
            thread
        })
        .await
        .expect("create thread");
    store
        .upsert_entry(
            thread.summary.id.clone(),
            viz_protocol::EntryId::new(),
            None,
            EntryData::Text {
                text: "x".repeat(33 * 1024 * 1024),
            },
        )
        .await
        .expect("store oversized entry");
    drop(store);
    let (server, client) = sandbox.start().await;
    let mut events = client.subscribe_events().expect("event stream");

    let error = rpc_err(
        &client,
        Request::ThreadSubscribe {
            id: thread.summary.id.clone(),
        },
    )
    .await;
    assert_eq!(error.code, ErrorCode::Internal);
    assert!(
        error.message.contains("response could not be sent"),
        "{error}"
    );
    rpc_ok(
        &client,
        Request::ThreadSend {
            id: thread.summary.id.clone(),
            text: "after oversized baseline".to_owned(),
            attachments: Vec::new(),
        },
    )
    .await;

    let deadline = tokio::time::Instant::now() + Duration::from_millis(300);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        let Ok(event) = tokio::time::timeout(remaining, events.recv()).await else {
            break;
        };
        let event = event.expect("event stream open");
        assert!(
            matches!(event, Event::ThreadsChanged),
            "thread event forwarded after oversized baseline: {event:?}"
        );
    }
    server.shutdown().await;
}

#[tokio::test]
async fn subscribe_enqueues_its_baseline_before_forwarding_events() {
    let sandbox = Sandbox::new(true);
    let work = sandbox.root().join("work");
    fs::create_dir(&work).expect("create work directory");
    let gate = sandbox.root().join("hold-baseline");
    let (server, client) = sandbox.start().await;
    let launched =
        thread(rpc_ok(&client, launch(&work, &format!("hold {}", gate.display()))).await);
    let started = PathBuf::from(format!("{}.started", gate.display()));
    tokio::time::timeout(PATIENCE, async {
        while !started.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("held turn started");

    let mut raw = UnixStream::connect(&sandbox.socket)
        .await
        .expect("raw connection");
    let subscribe = WireMessage::Request {
        id: 7,
        request: Request::ThreadSubscribe {
            id: launched.summary.id.clone(),
        },
    };
    write_frame(&mut raw, &subscribe).await;
    let baseline = read_frame(&mut raw).await;
    assert!(
        matches!(
            baseline,
            WireMessage::Response {
                id: 7,
                result: Ok(Response::ThreadSubscribed { .. })
            }
        ),
        "first frame was not the subscription baseline: {baseline:?}"
    );

    fs::write(&gate, "go").expect("release held turn");
    let next = read_frame(&mut raw).await;
    assert!(
        !matches!(next, WireMessage::Response { .. }),
        "unexpected extra response: {next:?}"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn invalid_launch_attachment_leaves_no_thread() {
    let sandbox = Sandbox::new(true);
    let work = sandbox.root().join("work");
    fs::create_dir(&work).expect("create work directory");
    let (server, client) = sandbox.start().await;
    let attachments = vec![
        AttachmentInput {
            name: "ok.txt".to_owned(),
            mime: "text/plain".to_owned(),
            data_base64: "aGk=".to_owned(),
        },
        AttachmentInput {
            name: "bad.txt".to_owned(),
            mime: "text/plain".to_owned(),
            data_base64: "not base64".to_owned(),
        },
    ];
    let error = rpc_err(
        &client,
        Request::ThreadLaunch {
            thread_id: None,
            turn_id: None,
            cwd: work.to_string_lossy().into_owned(),
            parent: None,
            title: None,
            worktree_branch: None,
            harness: Some("echo".to_owned()),
            model: None,
            options: BTreeMap::new(),
            permissions: None,
            prompt: Some("hello".to_owned()),
            attachments,
        },
    )
    .await;
    assert_eq!(error.code, ErrorCode::InvalidInput);
    let store = sandbox.store().await;
    assert_eq!(store.list_threads().await.expect("threads"), Vec::new());
    drop(store);
    server.shutdown().await;
}

#[tokio::test]
async fn failed_thread_stays_error_after_restart_and_materialization() {
    let sandbox = Sandbox::new(true);
    let work = sandbox.root().join("work");
    fs::create_dir(&work).expect("create work directory");
    let (server, client) = sandbox.start().await;
    let launched = thread(rpc_ok(&client, launch(&work, "crash")).await);
    let thread_id = launched.summary.id;
    let WaitOutcome::Completed { status, .. } = wait_outcome(
        rpc_ok(
            &client,
            Request::ThreadWait {
                id: thread_id.clone(),
                timeout_ms: Some(10_000),
            },
        )
        .await,
    ) else {
        panic!("expected completed wait outcome");
    };
    assert_eq!(status, TurnOutcome::Failed);
    server.shutdown().await;

    let server = Server::start(Some(&sandbox.config))
        .await
        .expect("restart server");
    let client = Client::connect_unix(&sandbox.socket)
        .await
        .expect("reconnect client");
    let status = |snapshot: viz_protocol::WorkspaceSnapshot| {
        snapshot
            .threads
            .iter()
            .find(|thread| thread.id == thread_id)
            .map(|thread| thread.status)
    };
    let Response::WorkspaceSnapshot(snapshot) = rpc_ok(&client, Request::WorkspaceSnapshot).await
    else {
        panic!("expected snapshot");
    };
    assert_eq!(status(snapshot), Some(ThreadStatus::Error));
    let detail = thread(
        rpc_ok(
            &client,
            Request::ThreadGet {
                id: thread_id.clone(),
            },
        )
        .await,
    );
    assert_eq!(detail.summary.status, ThreadStatus::Error);
    let Response::WorkspaceSnapshot(snapshot) = rpc_ok(&client, Request::WorkspaceSnapshot).await
    else {
        panic!("expected snapshot");
    };
    assert_eq!(status(snapshot), Some(ThreadStatus::Error));
    server.shutdown().await;
}

#[tokio::test]
async fn shutdown_stops_the_old_actor_before_restart() {
    let sandbox = Sandbox::new(true);
    let work = sandbox.root().join("work");
    fs::create_dir(&work).expect("create work directory");
    let gate = sandbox.root().join("hold-shutdown");
    let (server, client) = sandbox.start().await;
    let launched =
        thread(rpc_ok(&client, launch(&work, &format!("hold {}", gate.display()))).await);
    let thread_id = launched.summary.id;
    let started = PathBuf::from(format!("{}.started", gate.display()));
    tokio::time::timeout(PATIENCE, async {
        while !started.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("held turn started");

    server.shutdown().await;
    fs::write(&gate, "go").expect("release old harness");
    tokio::time::sleep(Duration::from_millis(200)).await;

    let server = Server::start(Some(&sandbox.config))
        .await
        .expect("restart server");
    let _client = Client::connect_unix(&sandbox.socket)
        .await
        .expect("reconnect client");
    let store = sandbox.store().await;
    let turns = store.list_turns(thread_id).await.expect("turns");
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].status, TurnStatus::Interrupted);
    drop(store);
    server.shutdown().await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    clippy::wildcard_enum_match_arm,
    reason = "one re-subscription workflow reads in order"
)]
async fn resubscribe_during_streaming_has_no_stale_delta() {
    let sandbox = Sandbox::new(true);
    let work = sandbox.root().join("work");
    fs::create_dir(&work).expect("create work directory");
    let gate = sandbox.root().join("resubscribe");
    let (server, client) = sandbox.start().await;
    let launched = thread(
        rpc_ok(
            &client,
            launch(&work, &format!("partial-prose {}", gate.display())),
        )
        .await,
    );
    let thread_id = launched.summary.id;
    let first_gate = PathBuf::from(format!("{}-0.started", gate.display()));
    tokio::time::timeout(PATIENCE, async {
        while !first_gate.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("first streamed chunk arrived");

    let mut raw = UnixStream::connect(&sandbox.socket)
        .await
        .expect("raw connection");
    write_frame(
        &mut raw,
        &WireMessage::Request {
            id: 1,
            request: Request::ThreadSubscribe {
                id: thread_id.clone(),
            },
        },
    )
    .await;
    read_until_response(&mut raw, 1).await;
    loop {
        let frame = tokio::time::timeout(PATIENCE, read_frame(&mut raw))
            .await
            .expect("old stream delta before timeout");
        if let WireMessage::Event {
            event: Event::StreamDelta { chunk, .. },
        } = frame
            && chunk.contains("before")
        {
            break;
        }
    }
    write_frame(
        &mut raw,
        &WireMessage::Request {
            id: 2,
            request: Request::ThreadSubscribe {
                id: thread_id.clone(),
            },
        },
    )
    .await;
    read_until_response(&mut raw, 2).await;
    fs::write(format!("{}-0", gate.display()), "go").expect("release first gate");
    fs::write(format!("{}-1", gate.display()), "go").expect("release second gate");

    let mut before_deltas = 0;
    loop {
        let frame = tokio::time::timeout(PATIENCE, read_frame(&mut raw))
            .await
            .expect("frame before timeout");
        match frame {
            WireMessage::Event {
                event:
                    Event::StreamDelta {
                        thread_id: id,
                        chunk,
                        ..
                    },
            } if id == thread_id => {
                if chunk == "before " {
                    before_deltas += 1;
                }
            }
            WireMessage::Event {
                event: Event::TurnUpserted(turn),
            } if turn.thread_id == thread_id && turn.status == TurnStatus::Completed => break,
            _ => {}
        }
    }
    assert_eq!(
        before_deltas, 1,
        "replacement baseline replayed a stale stream delta"
    );
    server.shutdown().await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one unsubscribe workflow reads in order"
)]
async fn unsubscribe_ack_stops_thread_events() {
    let sandbox = Sandbox::new(true);
    let work = sandbox.root().join("work");
    fs::create_dir(&work).expect("create work directory");
    let (server, client) = sandbox.start().await;
    let launched = thread(
        rpc_ok(
            &client,
            Request::ThreadLaunch {
                thread_id: None,
                turn_id: None,
                cwd: work.to_string_lossy().into_owned(),
                parent: None,
                title: None,
                worktree_branch: None,
                harness: Some("echo".to_owned()),
                model: None,
                options: BTreeMap::new(),
                permissions: None,
                prompt: None,
                attachments: Vec::new(),
            },
        )
        .await,
    );
    let thread_id = launched.summary.id;

    let mut raw = UnixStream::connect(&sandbox.socket)
        .await
        .expect("raw connection");
    write_frame(
        &mut raw,
        &WireMessage::Request {
            id: 1,
            request: Request::ThreadSubscribe {
                id: thread_id.clone(),
            },
        },
    )
    .await;
    write_frame(
        &mut raw,
        &WireMessage::Request {
            id: 2,
            request: Request::ThreadUnsubscribe {
                id: thread_id.clone(),
            },
        },
    )
    .await;
    read_until_response(&mut raw, 2).await;

    rpc_ok(
        &client,
        Request::ThreadSend {
            id: thread_id.clone(),
            text: "mixed".to_owned(),
            attachments: Vec::new(),
        },
    )
    .await;
    rpc_ok(
        &client,
        Request::ThreadWait {
            id: thread_id.clone(),
            timeout_ms: Some(10_000),
        },
    )
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    loop {
        let Ok(frame) =
            tokio::time::timeout(Duration::from_millis(200), read_frame(&mut raw)).await
        else {
            break;
        };
        if let WireMessage::Event { event } = frame {
            assert!(
                !matches!(
                    event,
                    Event::ThreadLive { .. }
                        | Event::TurnUpserted(_)
                        | Event::EntryUpserted { .. }
                        | Event::StreamDelta { .. }
                ),
                "thread event after unsubscribe acknowledgement: {event:?}"
            );
        }
    }
    server.shutdown().await;
}

fn shrink_receive_buffer(stream: &UnixStream) {
    rustix::net::sockopt::set_socket_recv_buffer_size(stream, 1024)
        .expect("shrink socket receive buffer");
}

#[tokio::test]
#[expect(clippy::too_many_lines, reason = "one lag workflow reads in order")]
async fn thread_lag_closes_the_connection() {
    let sandbox = Sandbox::new(true);
    let work = sandbox.root().join("work");
    fs::create_dir(&work).expect("create work directory");
    let (server, client) = sandbox.start().await;
    let launched = thread(
        rpc_ok(
            &client,
            Request::ThreadLaunch {
                thread_id: None,
                turn_id: None,
                cwd: work.to_string_lossy().into_owned(),
                parent: None,
                title: None,
                worktree_branch: None,
                harness: Some("echo".to_owned()),
                model: None,
                options: BTreeMap::new(),
                permissions: None,
                prompt: None,
                attachments: Vec::new(),
            },
        )
        .await,
    );
    let thread_id = launched.summary.id;
    // 1000 distinct 32-byte tool entries stay far below the frame cap. A tiny
    // receive buffer makes the connection owner backpressure while the
    // subscriber is not reading, so the broadcast receiver must report Lagged.
    let mut raw = UnixStream::connect(&sandbox.socket)
        .await
        .expect("raw connection");
    shrink_receive_buffer(&raw);
    write_frame(
        &mut raw,
        &WireMessage::Request {
            id: 1,
            request: Request::ThreadSubscribe {
                id: thread_id.clone(),
            },
        },
    )
    .await;
    read_until_response(&mut raw, 1).await;
    rpc_ok(
        &client,
        Request::ThreadSend {
            id: thread_id.clone(),
            text: "entries 1000 32".to_owned(),
            attachments: Vec::new(),
        },
    )
    .await;
    let outcome = tokio::time::timeout(
        Duration::from_secs(180),
        rpc_ok(
            &client,
            Request::ThreadWait {
                id: thread_id,
                timeout_ms: Some(120_000),
            },
        ),
    )
    .await
    .expect("entry workload finished");
    let outcome = wait_outcome(outcome);
    assert!(
        matches!(
            outcome,
            WaitOutcome::Completed {
                status: TurnOutcome::Completed,
                ..
            }
        ),
        "{outcome:?}"
    );

    let mut buffer = [0_u8; 8192];
    let closed = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            match raw.read(&mut buffer).await {
                Ok(0) | Err(_) => return true,
                Ok(_) => {}
            }
        }
    })
    .await
    .expect("lagged connection closes");
    assert!(closed);
    server.shutdown().await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "the oversized event setup reads in one wire sequence"
)]
async fn oversized_thread_event_closes_the_connection() {
    let sandbox = Sandbox::new(true);
    let work = sandbox.root().join("work");
    fs::create_dir(&work).expect("create work directory");
    let (server, client) = sandbox.start().await;
    let launched = thread(
        rpc_ok(
            &client,
            Request::ThreadLaunch {
                thread_id: None,
                turn_id: None,
                cwd: work.to_string_lossy().into_owned(),
                parent: None,
                title: None,
                worktree_branch: None,
                harness: Some("echo".to_owned()),
                model: None,
                options: BTreeMap::new(),
                permissions: None,
                prompt: None,
                attachments: Vec::new(),
            },
        )
        .await,
    );
    let thread_id = launched.summary.id;
    let mut raw = UnixStream::connect(&sandbox.socket)
        .await
        .expect("raw connection");
    write_frame(
        &mut raw,
        &WireMessage::Request {
            id: 1,
            request: Request::ThreadSubscribe {
                id: thread_id.clone(),
            },
        },
    )
    .await;
    read_until_response(&mut raw, 1).await;
    rpc_ok(
        &client,
        Request::ThreadSend {
            id: thread_id,
            text: "churn 1 34000000".to_owned(),
            attachments: Vec::new(),
        },
    )
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    let mut buffer = [0_u8; 8192];
    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match raw.read(&mut buffer).await {
                Ok(0) | Err(_) => return true,
                Ok(_) => {}
            }
        }
    })
    .await
    .expect("oversized connection closes");
    assert!(closed);
    server.shutdown().await;
}

async fn read_until_response(stream: &mut UnixStream, expected: u64) {
    loop {
        let frame = tokio::time::timeout(PATIENCE, read_frame(stream))
            .await
            .expect("response before timeout");
        if let WireMessage::Response { id, .. } = frame
            && id == expected
        {
            return;
        }
    }
}

async fn write_frame(stream: &mut UnixStream, message: &WireMessage) {
    let payload = encode_message(message).expect("encode frame");
    let length = u32::try_from(payload.len()).expect("frame length fits");
    stream
        .write_all(&length.to_be_bytes())
        .await
        .expect("write length");
    stream.write_all(&payload).await.expect("write payload");
}

async fn read_frame(stream: &mut UnixStream) -> WireMessage {
    let mut length = [0_u8; 4];
    stream.read_exact(&mut length).await.expect("read length");
    let mut payload = vec![0_u8; usize::try_from(u32::from_be_bytes(length)).expect("length")];
    stream.read_exact(&mut payload).await.expect("read payload");
    decode_message(&payload).expect("decode frame")
}

#[tokio::test]
#[expect(clippy::too_many_lines, reason = "one startup sequence reads in order")]
async fn startup_interrupts_running_and_drains_queued_turns() {
    let sandbox = Sandbox::new(true);
    let work = sandbox.root().join("work");
    fs::create_dir(&work).expect("create work directory");
    let store = sandbox.store().await;
    let mut thread = viz_server::store::NewThread::new(
        work.to_string_lossy().into_owned(),
        work.to_string_lossy().into_owned(),
    );
    thread.harness = Some("echo".to_owned());
    let thread_id = store
        .create_thread(thread)
        .await
        .expect("create thread")
        .summary
        .id;
    let first = store
        .enqueue_turn(
            thread_id.clone(),
            Prompt {
                text: "never".to_owned(),
                attachments: Vec::new(),
            },
            TurnOrigin::User,
            None,
        )
        .await
        .expect("enqueue running turn");
    let second = store
        .enqueue_turn(
            thread_id.clone(),
            Prompt {
                text: "second".to_owned(),
                attachments: Vec::new(),
            },
            TurnOrigin::User,
            None,
        )
        .await
        .expect("enqueue queued turn");
    store
        .start_next_turn(thread_id.clone())
        .await
        .expect("start first turn")
        .expect("first turn started");
    drop(store);

    let (server, client) = sandbox.start().await;
    assert_eq!(
        wait_outcome(
            rpc_ok(
                &client,
                Request::ThreadWait {
                    id: thread_id.clone(),
                    timeout_ms: Some(10_000),
                },
            )
            .await,
        ),
        WaitOutcome::Completed {
            status: TurnOutcome::Completed,
            answer: Some("echo: second".to_owned()),
            error: None,
        }
    );
    let store = sandbox.store().await;
    let turns = store.list_turns(thread_id).await.expect("turns");
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0].id, first.id);
    assert_eq!(turns[0].status, TurnStatus::Interrupted);
    assert_eq!(turns[1].id, second.id);
    assert_eq!(turns[1].status, TurnStatus::Completed);
    server.shutdown().await;
}
