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
    AttachmentInput, DeltaKind, ErrorCode, Event, Question, QuestionAnswer, Request, Response,
    RpcError, ThreadBaseline, ThreadDetail, ThreadEvent, ThreadStatus, TurnOutcome, TurnStatus,
    WaitOutcome, WireMessage, methods,
};
use viz_rpc::{Client, Error as RpcClientError, decode_message, encode_message};
use viz_server::Server;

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
        (server, self.connect().await)
    }

    async fn connect(&self) -> Client {
        viz_rpc::RawClient::connect_unix(&self.socket)
            .await
            .expect("connect client")
            .negotiate()
            .await
            .expect("negotiate hello")
    }
}

async fn rpc_ok(client: &Client, request: Request) -> Response {
    client.call_raw(request).await.expect("RPC succeeds")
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
        Response::ThreadSubscribed(baseline) => {
            (*baseline.detail, baseline.entries, baseline.has_more)
        }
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
    match client.call_raw(request).await {
        Err(RpcClientError::Rpc(error)) => error,
        other => panic!("expected RPC error, got {other:?}"),
    }
}

fn launch(cwd: &Path, prompt: &str) -> Request {
    Request::ThreadLaunch(methods::ThreadLaunch {
        thread_id: None,
        turn_id: None,
        cwd: cwd.to_string_lossy().into_owned(),
        parent: None,
        title: Some("Actor".to_owned()),
        worktree_branch: None,
        harness: Some("echo".to_owned()),
        settings: viz_protocol::ThreadSettings::default(),
        prompt: Some(prompt.to_owned()),
        attachments: Vec::new(),
    })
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

    let Response::WorkspaceSnapshot(snapshot) = rpc_ok(
        &client,
        Request::WorkspaceSnapshot(methods::WorkspaceSnapshot),
    )
    .await
    else {
        panic!("expected snapshot");
    };
    assert_eq!(snapshot.harnesses.len(), 1);
    assert_eq!(snapshot.harnesses[0].id, "echo");
    assert!(snapshot.harnesses[0].default);

    let launched = thread(rpc_ok(&client, launch(&work, "ask")).await);
    let thread_id = launched.summary.id.clone();
    assert_eq!(
        launched.summary.settings,
        viz_protocol::ThreadSettings::default()
    );
    let outcome = wait_outcome(
        rpc_ok(
            &client,
            Request::ThreadWait(methods::ThreadWait {
                id: thread_id.clone(),
                timeout_ms: Some(10_000),
            }),
        )
        .await,
    );
    let WaitOutcome::WaitingQuestion { question } = outcome else {
        panic!("expected pending question, got {outcome:?}");
    };
    let Response::WorkspaceSnapshot(snapshot) = rpc_ok(
        &client,
        Request::WorkspaceSnapshot(methods::WorkspaceSnapshot),
    )
    .await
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
            Request::ThreadGet(methods::ThreadGet {
                id: thread_id.clone(),
            }),
        )
        .await,
    );
    assert_eq!(detail.summary.status, ThreadStatus::WaitingQuestion);
    let Question::Form { id, .. } = question;
    rpc_ok(
        &client,
        Request::QuestionAnswer(methods::QuestionAnswer {
            thread_id: thread_id.clone(),
            request_id: id,
            answer: QuestionAnswer::Accept {
                fields: BTreeMap::from([("color".to_owned(), serde_json::json!("red"))]),
            },
        }),
    )
    .await;
    assert_eq!(
        wait_outcome(
            rpc_ok(
                &client,
                Request::ThreadWait(methods::ThreadWait {
                    id: thread_id.clone(),
                    timeout_ms: Some(10_000),
                }),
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
            Request::ThreadSubscribe(methods::ThreadSubscribe {
                id: thread_id.clone(),
            }),
        )
        .await,
    );
    assert_eq!(baseline.summary.id, thread_id);
    assert_eq!(baseline.queued_turns, Vec::new());

    let mut events = client.subscribe_events().expect("event stream");
    let turn = match rpc_ok(
        &client,
        Request::ThreadSend(methods::ThreadSend {
            id: thread_id.clone(),
            text: "mixed".to_owned(),
            attachments: Vec::new(),
            turn_id: None,
        }),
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
        if let Event::Thread {
            change: ThreadEvent::TurnUpserted { turn },
            ..
        } = &event
            && turn.id == turn_id
            && turn.status == TurnStatus::Completed
        {
            break;
        }
    }

    let updated = thread(
        rpc_ok(
            &client,
            Request::ThreadUpdate(methods::ThreadUpdate {
                id: thread_id.clone(),
                title: Some("Renamed".to_owned()),
                archived: None,
                unread: None,
                harness: viz_protocol::Patch::Unchanged,
                settings: Some(viz_protocol::ThreadSettings {
                    model: Some("deep".to_owned()),
                    ..viz_protocol::ThreadSettings::default()
                }),
            }),
        )
        .await,
    );
    assert_eq!(updated.summary.title, "Renamed");
    assert_eq!(updated.summary.settings.model.as_deref(), Some("deep"));

    let moved = sandbox.root().join("moved");
    fs::create_dir(&moved).expect("create moved directory");
    let moved_text = moved.to_string_lossy().into_owned();
    let moved = thread(
        rpc_ok(
            &client,
            Request::ThreadMove(methods::ThreadMove {
                id: thread_id.clone(),
                cwd: moved_text.clone(),
            }),
        )
        .await,
    );
    assert_eq!(moved.summary.cwd, moved_text);
    rpc_ok(
        &client,
        Request::ThreadStop(methods::ThreadStop {
            id: thread_id.clone(),
        }),
    )
    .await;
    rpc_ok(
        &client,
        Request::ThreadDelete(methods::ThreadDelete {
            id: thread_id.clone(),
        }),
    )
    .await;
    let error = rpc_err(
        &client,
        Request::ThreadGet(methods::ThreadGet { id: thread_id }),
    )
    .await;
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
    let Response::WorkspaceSnapshot(snapshot) = rpc_ok(
        &client,
        Request::WorkspaceSnapshot(methods::WorkspaceSnapshot),
    )
    .await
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
        Request::ThreadSend(methods::ThreadSend {
            id: home.clone(),
            text: "remember blocked".to_owned(),
            attachments: Vec::new(),
            turn_id: None,
        }),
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
        rpc_ok(
            &client,
            Request::WorkspaceSnapshot(methods::WorkspaceSnapshot),
        ),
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
            Request::ThreadStop(methods::ThreadStop {
                id: unrelated.summary.id,
            }),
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
                request: Request::ThreadGet(methods::ThreadGet { id: home.clone() }),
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
    let cancel = tokio_util::sync::CancellationToken::new();
    let committed = tokio::time::timeout(
        PATIENCE,
        repository.commit_all_cancellable("after shutdown", &cancel),
    )
    .await
    .expect("subsequent home commit finishes")
    .expect("subsequent home commit succeeds");
    assert!(committed, "subsequent home commit created a commit");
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
                request: Request::ThreadWait(methods::ThreadWait {
                    id: thread_id.clone(),
                    timeout_ms: None,
                }),
            },
        )
        .await;
    }
    write_frame(
        &mut raw,
        &WireMessage::Request {
            id: 257,
            request: Request::ThreadWait(methods::ThreadWait {
                id: thread_id.clone(),
                timeout_ms: None,
            }),
        },
    )
    .await;
    write_frame(
        &mut raw,
        &WireMessage::Request {
            id: 258,
            request: Request::ThreadStop(methods::ThreadStop {
                id: thread_id.clone(),
            }),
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
        request: Request::ThreadSubscribe(methods::ThreadSubscribe {
            id: launched.summary.id.clone(),
        }),
    };
    write_frame(&mut raw, &subscribe).await;
    let baseline_frame = read_frame(&mut raw).await;
    let WireMessage::Response {
        id: 7,
        result: Ok(Response::ThreadSubscribed(baseline)),
    } = baseline_frame
    else {
        panic!("first frame was not the subscription baseline: {baseline_frame:?}");
    };

    fs::write(&gate, "go").expect("release held turn");
    let event = tokio::time::timeout(PATIENCE, async {
        loop {
            let frame = read_frame(&mut raw).await;
            if let WireMessage::Event {
                event:
                    Event::Thread {
                        subscription_id,
                        thread_id,
                        change,
                        ..
                    },
            } = frame
                && subscription_id == baseline.subscription_id
                && thread_id == launched.summary.id
            {
                return change;
            }
        }
    })
    .await
    .expect("matching thread event after baseline before timeout");
    assert!(
        !matches!(event, ThreadEvent::Notice { .. }),
        "expected a state event, got notice: {event:?}"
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
        Request::ThreadLaunch(methods::ThreadLaunch {
            thread_id: None,
            turn_id: None,
            cwd: work.to_string_lossy().into_owned(),
            parent: None,
            title: None,
            worktree_branch: None,
            harness: Some("echo".to_owned()),
            settings: viz_protocol::ThreadSettings::default(),
            prompt: Some("hello".to_owned()),
            attachments,
        }),
    )
    .await;
    assert_eq!(error.code, ErrorCode::InvalidInput);
    let Response::WorkspaceSnapshot(snapshot) = rpc_ok(
        &client,
        Request::WorkspaceSnapshot(methods::WorkspaceSnapshot),
    )
    .await
    else {
        panic!("expected snapshot");
    };
    assert_eq!(snapshot.threads, Vec::new());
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
            Request::ThreadWait(methods::ThreadWait {
                id: thread_id.clone(),
                timeout_ms: Some(10_000),
            }),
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
    let client = sandbox.connect().await;
    let status = |snapshot: viz_protocol::WorkspaceSnapshot| {
        snapshot
            .threads
            .iter()
            .find(|thread| thread.id == thread_id)
            .map(|thread| thread.status)
    };
    let Response::WorkspaceSnapshot(snapshot) = rpc_ok(
        &client,
        Request::WorkspaceSnapshot(methods::WorkspaceSnapshot),
    )
    .await
    else {
        panic!("expected snapshot");
    };
    assert_eq!(status(snapshot), Some(ThreadStatus::Error));
    let detail = thread(
        rpc_ok(
            &client,
            Request::ThreadGet(methods::ThreadGet {
                id: thread_id.clone(),
            }),
        )
        .await,
    );
    assert_eq!(detail.summary.status, ThreadStatus::Error);
    let Response::WorkspaceSnapshot(snapshot) = rpc_ok(
        &client,
        Request::WorkspaceSnapshot(methods::WorkspaceSnapshot),
    )
    .await
    else {
        panic!("expected snapshot");
    };
    assert_eq!(status(snapshot), Some(ThreadStatus::Error));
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
            request: Request::ThreadSubscribe(methods::ThreadSubscribe {
                id: thread_id.clone(),
            }),
        },
    )
    .await;
    let first = baseline(read_response(&mut raw, 1).await);
    // The gate opens right after the harness writes its first chunk, so the
    // actor may inline it in the baseline or forward it as the next delta —
    // never both.
    if let Some(overlay) = &first.overlay {
        assert_eq!(overlay.kind, DeltaKind::Text);
        assert_eq!(overlay.text, "before ");
    } else {
        loop {
            let frame = tokio::time::timeout(PATIENCE, read_frame(&mut raw))
                .await
                .expect("first stream delta before timeout");
            if let WireMessage::Event {
                event:
                    Event::Thread {
                        change: ThreadEvent::StreamDelta { chunk, .. },
                        ..
                    },
            } = frame
            {
                assert_eq!(chunk, "before ");
                break;
            }
        }
    }
    write_frame(
        &mut raw,
        &WireMessage::Request {
            id: 2,
            request: Request::ThreadSubscribe(methods::ThreadSubscribe {
                id: thread_id.clone(),
            }),
        },
    )
    .await;
    let second = baseline(read_response(&mut raw, 2).await);
    assert_ne!(second.subscription_id, first.subscription_id);
    assert!(second.revision >= first.revision);
    assert_eq!(
        second.overlay.map(|overlay| overlay.text).as_deref(),
        Some("before ")
    );
    fs::write(format!("{}-0", gate.display()), "go").expect("release first gate");
    fs::write(format!("{}-1", gate.display()), "go").expect("release second gate");

    let mut last_revision = second.revision;
    loop {
        let frame = tokio::time::timeout(PATIENCE, read_frame(&mut raw))
            .await
            .expect("frame before timeout");
        let WireMessage::Event {
            event:
                Event::Thread {
                    subscription_id,
                    revision,
                    thread_id: id,
                    change,
                },
        } = frame
        else {
            continue;
        };
        assert_eq!(id, thread_id);
        assert_eq!(
            subscription_id, second.subscription_id,
            "event tagged with the replaced subscription"
        );
        assert_eq!(revision, last_revision + 1, "revisions are contiguous");
        last_revision = revision;
        match change {
            ThreadEvent::StreamDelta { chunk, .. } => assert_ne!(
                chunk, "before ",
                "replacement baseline replayed a stale stream delta"
            ),
            ThreadEvent::TurnUpserted { turn } if turn.status == TurnStatus::Completed => break,
            _ => {}
        }
    }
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
            Request::ThreadLaunch(methods::ThreadLaunch {
                thread_id: None,
                turn_id: None,
                cwd: work.to_string_lossy().into_owned(),
                parent: None,
                title: None,
                worktree_branch: None,
                harness: Some("echo".to_owned()),
                settings: viz_protocol::ThreadSettings::default(),
                prompt: None,
                attachments: Vec::new(),
            }),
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
            request: Request::ThreadSubscribe(methods::ThreadSubscribe {
                id: thread_id.clone(),
            }),
        },
    )
    .await;
    write_frame(
        &mut raw,
        &WireMessage::Request {
            id: 2,
            request: Request::ThreadUnsubscribe(methods::ThreadUnsubscribe {
                id: thread_id.clone(),
            }),
        },
    )
    .await;
    read_until_response(&mut raw, 2).await;

    rpc_ok(
        &client,
        Request::ThreadSend(methods::ThreadSend {
            id: thread_id.clone(),
            text: "mixed".to_owned(),
            attachments: Vec::new(),
            turn_id: None,
        }),
    )
    .await;
    rpc_ok(
        &client,
        Request::ThreadWait(methods::ThreadWait {
            id: thread_id.clone(),
            timeout_ms: Some(10_000),
        }),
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
                !matches!(event, Event::Thread { .. }),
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
#[expect(
    clippy::too_many_lines,
    clippy::wildcard_enum_match_arm,
    reason = "one lag workflow reads in order and skips unrelated frames"
)]
async fn thread_lag_skips_revisions_without_closing() {
    const BATCHES: usize = 40;
    const ENTRIES_PER_BATCH: usize = 30;
    let sandbox = Sandbox::new(true);
    let work = sandbox.root().join("work");
    fs::create_dir(&work).expect("create work directory");
    let (server, client) = sandbox.start().await;
    let launched = thread(
        rpc_ok(
            &client,
            Request::ThreadLaunch(methods::ThreadLaunch {
                thread_id: None,
                turn_id: None,
                cwd: work.to_string_lossy().into_owned(),
                parent: None,
                title: None,
                worktree_branch: None,
                harness: Some("echo".to_owned()),
                settings: viz_protocol::ThreadSettings::default(),
                prompt: None,
                attachments: Vec::new(),
            }),
        )
        .await,
    );
    let thread_id = launched.summary.id;
    // Each 32-byte tool entry event stays far below the frame cap. A tiny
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
            request: Request::ThreadSubscribe(methods::ThreadSubscribe {
                id: thread_id.clone(),
            }),
        },
    )
    .await;
    let baseline = baseline(read_response(&mut raw, 1).await);
    // Wait for every batch to finish so the harness event queue never holds
    // more than one batch; only the unread subscription can fall behind.
    for _ in 0..BATCHES {
        rpc_ok(
            &client,
            Request::ThreadSend(methods::ThreadSend {
                id: thread_id.clone(),
                text: format!("entries {ENTRIES_PER_BATCH} 32"),
                attachments: Vec::new(),
                turn_id: None,
            }),
        )
        .await;
        let outcome = tokio::time::timeout(
            Duration::from_secs(180),
            rpc_ok(
                &client,
                Request::ThreadWait(methods::ThreadWait {
                    id: thread_id.clone(),
                    timeout_ms: Some(120_000),
                }),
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
    }

    // The lagged subscriber skips the dropped revisions; the client sees the
    // gap and resubscribes that one thread, so the connection stays open.
    write_frame(
        &mut raw,
        &WireMessage::Request {
            id: 2,
            request: Request::ThreadGet(methods::ThreadGet {
                id: thread_id.clone(),
            }),
        },
    )
    .await;
    let mut last_revision = Some(baseline.revision);
    let mut gaps = 0;
    let mut answered = false;
    loop {
        let patience = if answered {
            Duration::from_secs(1)
        } else {
            PATIENCE
        };
        let Ok(frame) = tokio::time::timeout(patience, read_frame(&mut raw)).await else {
            assert!(answered, "lagged connection stays open and answers");
            break;
        };
        match frame {
            WireMessage::Event {
                event:
                    Event::Thread {
                        subscription_id,
                        revision,
                        ..
                    },
            } => {
                assert_eq!(subscription_id, baseline.subscription_id);
                if let Some(last) = last_revision
                    && revision != last + 1
                {
                    assert!(revision > last, "revisions never go backwards");
                    gaps += 1;
                }
                last_revision = Some(revision);
            }
            WireMessage::Response { id: 2, result } => {
                let Response::Thread(detail) = result.expect("thread.get after lag") else {
                    panic!("expected thread detail");
                };
                assert_eq!(detail.summary.status, ThreadStatus::Idle);
                assert!(detail.running_turn.is_none());
                assert_eq!(detail.queued_turns.len(), 0);
                answered = true;
            }
            _ => {}
        }
    }
    assert!(gaps > 0, "the unread subscriber lagged");
    assert!(
        last_revision.is_some_and(|revision| revision > baseline.revision),
        "events advanced past the subscription baseline"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn oversized_thread_event_closes_the_connection() {
    let sandbox = Sandbox::new(true);
    let work = sandbox.root().join("work");
    fs::create_dir(&work).expect("create work directory");
    let (server, client) = sandbox.start().await;
    let launched = client
        .call(methods::ThreadLaunch {
            thread_id: None,
            turn_id: None,
            cwd: work.to_string_lossy().into_owned(),
            parent: None,
            title: None,
            worktree_branch: None,
            harness: Some("echo".to_owned()),
            settings: viz_protocol::ThreadSettings::default(),
            prompt: None,
            attachments: Vec::new(),
        })
        .await
        .expect("launch thread");
    let thread_id = launched.summary.id;
    let mut raw = UnixStream::connect(&sandbox.socket)
        .await
        .expect("raw connection");
    write_frame(
        &mut raw,
        &WireMessage::Request {
            id: 1,
            request: Request::ThreadSubscribe(methods::ThreadSubscribe {
                id: thread_id.clone(),
            }),
        },
    )
    .await;
    read_until_response(&mut raw, 1).await;
    rpc_ok(
        &client,
        Request::ThreadSend(methods::ThreadSend {
            id: thread_id,
            text: "churn 1 34000000".to_owned(),
            attachments: Vec::new(),
            turn_id: None,
        }),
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

async fn read_response(stream: &mut UnixStream, expected: u64) -> Response {
    loop {
        let frame = tokio::time::timeout(PATIENCE, read_frame(stream))
            .await
            .expect("response before timeout");
        if let WireMessage::Response { id, result } = frame
            && id == expected
        {
            return result.expect("RPC succeeds");
        }
    }
}

#[expect(
    clippy::panic,
    clippy::wildcard_enum_match_arm,
    reason = "test helper extracts the expected wire variant"
)]
fn baseline(response: Response) -> ThreadBaseline {
    match response {
        Response::ThreadSubscribed(baseline) => baseline,
        other => panic!("expected thread subscription, got {other:?}"),
    }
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
