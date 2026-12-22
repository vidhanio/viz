//! Integration tests driving the server over a temporary Unix socket.

use std::{
    collections::BTreeMap,
    fs,
    net::TcpListener,
    os::unix::fs::{PermissionsExt as _, symlink},
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use viz_protocol::{
    AttachmentData, AttachmentInput, EntryCursor, ErrorCode, FileContent, FileEntry, FileEntryKind,
    GitBranch, GitTarget, GitWorktree, HarnessCapabilities, HarnessProbeState, Hello, OptionValue,
    PROTOCOL_VERSION, Patch, Request, Response, RpcError, SearchHit, SendOutcome, ThreadDeleted,
    ThreadDetail, ThreadId, ThreadSettings, Timer, TurnSummary, WaitOutcome, WireMessage,
    WorkspaceSnapshot, methods,
};
use viz_rpc::{Client, Error as RpcClientError};
use viz_server::{ServeError, Server};

fn echo_harness() -> String {
    viz_testkit::mock_acp_harness("echo", "Echo fixture", &[])
        .to_toml()
        .expect("serialize echo harness")
}

struct Sandbox {
    dir: TempDir,
    config: PathBuf,
    socket: PathBuf,
    state: PathBuf,
}

fn config_text(socket: &Path, state: &Path, top_level: &str, extra: &str) -> String {
    format!(
        "{top_level}\n[server]\nenvironment = \"test\"\nsocket = {:?}\nstate_dir = {:?}\nprobe_settle_ms = 20\n{extra}",
        socket.to_str().expect("UTF-8 socket path"),
        state.to_str().expect("UTF-8 state path"),
    )
}

impl Sandbox {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let sandbox = Self {
            socket: root.join("run/rpc.sock"),
            state: root.join("state"),
            config: root.join("config.toml"),
            dir,
        };
        sandbox.configure("", &echo_harness());
        sandbox
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    fn configure(&self, top_level: &str, extra: &str) {
        fs::write(
            &self.config,
            config_text(&self.socket, &self.state, top_level, extra),
        )
        .expect("write config");
    }

    async fn start(&self) -> (Server, Client) {
        let server = Server::start(Some(&self.config))
            .await
            .expect("start server");
        let client = viz_rpc::RawClient::connect_unix(&self.socket)
            .await
            .expect("connect client")
            .negotiate()
            .await
            .expect("negotiate hello");
        (server, client)
    }
}

macro_rules! extract {
    ($name:ident, $ty:ty, $pattern:pat => $value:expr) => {
        fn $name(self) -> $ty {
            match self {
                $pattern => $value,
                other => panic!("unexpected response: {other:?}"),
            }
        }
    };
}

trait ResponseExt {
    fn hello(self) -> Hello;
    fn snapshot(self) -> WorkspaceSnapshot;
    fn thread_detail(self) -> ThreadDetail;
    fn file_content(self) -> FileContent;
    fn files(self) -> Vec<FileEntry>;
    fn git_branches(self) -> Vec<GitBranch>;
    fn git_worktrees(self) -> Vec<GitWorktree>;
    fn attachment(self) -> AttachmentData;
    fn search_hits(self) -> Vec<SearchHit>;
    fn timer(self) -> Timer;
    fn timers(self) -> Vec<Timer>;
}

impl ResponseExt for Response {
    extract!(hello, Hello, Response::Hello(value) => value);

    extract!(snapshot, WorkspaceSnapshot, Response::WorkspaceSnapshot(value) => value);

    extract!(thread_detail, ThreadDetail, Response::Thread(detail) => *detail);

    extract!(file_content, FileContent, Response::FileContent(value) => value);

    extract!(files, Vec<FileEntry>, Response::Files { entries } => entries);

    extract!(git_branches, Vec<GitBranch>, Response::GitBranches { branches } => branches);

    extract!(git_worktrees, Vec<GitWorktree>, Response::GitWorktrees { worktrees } => worktrees);

    extract!(attachment, AttachmentData, Response::Attachment(value) => value);

    extract!(search_hits, Vec<SearchHit>, Response::SearchHits { hits } => hits);

    extract!(timer, Timer, Response::Timer(value) => value);

    extract!(timers, Vec<Timer>, Response::Timers { timers } => timers);
}

#[expect(clippy::panic, reason = "test helper asserts the RPC error variant")]
async fn rpc_err(client: &Client, request: Request) -> RpcError {
    match client.call_raw(request).await {
        Err(RpcClientError::Rpc(error)) => error,
        other => panic!("expected RPC error, got {other:?}"),
    }
}

async fn rpc_ok(client: &Client, request: Request) -> Response {
    client.call_raw(request).await.expect("RPC succeeds")
}

async fn expect_code(client: &Client, request: Request, code: ErrorCode) {
    assert_eq!(rpc_err(client, request).await.code, code);
}

async fn detail(client: &Client, id: &ThreadId) -> ThreadDetail {
    rpc_ok(
        client,
        Request::ThreadGet(methods::ThreadGet { id: id.clone() }),
    )
    .await
    .thread_detail()
}

fn assert_refused(error: &ServeError, needle: &str) {
    assert!(matches!(error, ServeError::Refused(_)), "{error}");
    assert!(error.to_string().contains(needle), "{error}");
}

fn launch_request(cwd: &Path, title: &str, prompt: Option<&str>) -> Request {
    Request::ThreadLaunch(methods::ThreadLaunch {
        cwd: cwd.to_string_lossy().into_owned(),
        parent: None,
        thread_id: None,
        turn_id: None,
        title: (!title.is_empty()).then(|| title.to_owned()),
        worktree_branch: None,
        harness: Some("echo".to_owned()),
        settings: ThreadSettings::default(),
        prompt: prompt.map(str::to_owned),
        attachments: Vec::new(),
    })
}

async fn launch_id(client: &Client, cwd: &Path, title: &str, prompt: Option<&str>) -> ThreadId {
    rpc_ok(client, launch_request(cwd, title, prompt))
        .await
        .thread_detail()
        .summary
        .id
}

#[expect(clippy::panic, reason = "test helper asserts the response variant")]
async fn wait_completed(client: &Client, id: &ThreadId) -> String {
    let response = rpc_ok(
        client,
        Request::ThreadWait(methods::ThreadWait {
            id: id.clone(),
            timeout_ms: Some(10_000),
        }),
    )
    .await;
    let Response::Wait { outcome } = response else {
        panic!("expected wait response");
    };
    let WaitOutcome::Completed {
        status: viz_protocol::TurnOutcome::Completed,
        answer,
        error: None,
    } = outcome
    else {
        panic!("expected completed wait, got {outcome:?}");
    };
    answer.unwrap_or_default()
}

#[expect(clippy::panic, reason = "test helper asserts the response variant")]
async fn send_prompt(
    client: &Client,
    id: &ThreadId,
    text: &str,
    attachments: Vec<AttachmentInput>,
) -> TurnSummary {
    let response = rpc_ok(
        client,
        Request::ThreadSend(methods::ThreadSend {
            id: id.clone(),
            text: text.to_owned(),
            attachments,
            turn_id: None,
        }),
    )
    .await;
    let Response::Send(SendOutcome::Started(turn)) = response else {
        panic!("expected started send response");
    };
    turn
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args([
            "-C",
            dir.to_str().expect("UTF-8 git path"),
            "-c",
            "user.name=viz",
            "-c",
            "user.email=viz@example.invalid",
        ])
        .args(args)
        .env("LC_ALL", "C")
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn thread_move(id: &ThreadId, cwd: &Path) -> Request {
    Request::ThreadMove(methods::ThreadMove {
        id: id.clone(),
        cwd: cwd.to_string_lossy().into_owned(),
    })
}

fn git_path(path: &Path) -> GitTarget {
    GitTarget::Path {
        path: path.to_string_lossy().into_owned(),
    }
}

fn file_read(root: &Path, path: &str, max_bytes: Option<u64>) -> Request {
    Request::FileRead(methods::FileRead {
        root: root.to_string_lossy().into_owned(),
        path: path.to_owned(),
        max_bytes,
    })
}

fn file_browse(root: &Path, path: Option<&str>) -> Request {
    Request::FileBrowse(methods::FileBrowse {
        root: root.to_string_lossy().into_owned(),
        path: path.map(str::to_owned),
    })
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "handshake, snapshot, and socket checks"
)]
async fn handshake_snapshot_catalog_and_socket_permissions() {
    let sandbox = Sandbox::new();
    sandbox.configure(
        "projects = [\"/srv/pinned\"]",
        "[server.harnesses.echo]\ncommand = \"echo-acp\"\n\n[bots.sample]\n",
    );
    let (server, client) = sandbox.start().await;
    let snapshot = rpc_ok(
        &client,
        Request::WorkspaceSnapshot(methods::WorkspaceSnapshot),
    )
    .await
    .snapshot();
    let bot = snapshot
        .bots
        .iter()
        .find(|bot| bot.handle == "sample")
        .expect("configured bot is admitted regardless of harness readiness");
    assert!(
        snapshot
            .threads
            .iter()
            .any(|thread| thread.id == bot.home_thread && thread.bot.as_deref() == Some("sample")),
        "bot home thread row is created synchronously"
    );

    let mode = |path: &Path| fs::metadata(path).expect("metadata").permissions().mode() & 0o777;
    assert_eq!(
        (
            mode(&sandbox.socket),
            mode(sandbox.socket.parent().expect("parent")),
        ),
        (0o600, 0o700)
    );
    expect_code(
        &client,
        Request::Hello(methods::Hello {
            protocol_version: PROTOCOL_VERSION + 1,
        }),
        ErrorCode::InvalidInput,
    )
    .await;
    let hello = rpc_ok(
        &client,
        Request::Hello(methods::Hello {
            protocol_version: PROTOCOL_VERSION,
        }),
    )
    .await
    .hello();
    assert_eq!(
        (hello.environment.as_str(), hello.protocol_version),
        ("test", PROTOCOL_VERSION)
    );
    let snapshot = rpc_ok(
        &client,
        Request::WorkspaceSnapshot(methods::WorkspaceSnapshot),
    )
    .await
    .snapshot();
    assert_eq!(snapshot.pinned_repos, vec!["/srv/pinned"]);
    assert_eq!(snapshot.harnesses.len(), 1);
    let echo = &snapshot.harnesses[0];
    assert_eq!(
        (
            echo.id.as_str(),
            echo.name.as_str(),
            echo.default,
            echo.options.len(),
            echo.commands.len(),
            echo.model_thinking.len(),
        ),
        ("echo", "echo", true, 0, 0, 0)
    );
    assert!(
        matches!(
            &echo.probe_state,
            HarnessProbeState::Unavailable { message } if message.contains("echo-acp")
        ),
        "missing harness binary must be reported unavailable: {:?}",
        echo.probe_state
    );
    assert_eq!(echo.capabilities, HarnessCapabilities::default());
    let error = rpc_err(
        &client,
        Request::ThreadWait(methods::ThreadWait {
            id: ThreadId::new(),
            timeout_ms: None,
        }),
    )
    .await;
    assert_eq!(error.code, ErrorCode::NotFound);
    server.shutdown().await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one RPC update and cancellation workflow"
)]
async fn thread_update_move_steer_stop_and_delete() {
    let sandbox = Sandbox::new();
    let work = sandbox.root().join("work");
    let moved = sandbox.root().join("moved");
    fs::create_dir_all(&work).expect("create work directory");
    fs::create_dir_all(&moved).expect("create moved directory");
    let (server, client) = sandbox.start().await;
    let thread_id = launch_id(&client, &work, "Original", None).await;
    let updated = rpc_ok(
        &client,
        Request::ThreadUpdate(methods::ThreadUpdate {
            id: thread_id.clone(),
            title: Some("Renamed".to_owned()),
            archived: Some(true),
            unread: None,
            harness: Patch::Set("echo".to_owned()),
            settings: Some(ThreadSettings {
                model: Some("deep".to_owned()),
                thinking: Some("low".to_owned()),
                options: BTreeMap::from([(
                    "speed".to_owned(),
                    OptionValue::Select("fast".to_owned()),
                )]),
            }),
        }),
    )
    .await
    .thread_detail();
    assert_eq!(
        (
            updated.summary.title.as_str(),
            updated.summary.archived,
            updated.summary.harness.as_deref(),
            updated.summary.settings.options.get("speed").cloned(),
        ),
        (
            "Renamed",
            true,
            Some("echo"),
            Some(OptionValue::Select("fast".to_owned()))
        )
    );
    let moved_detail = rpc_ok(&client, thread_move(&thread_id, &moved))
        .await
        .thread_detail();
    assert_eq!(moved_detail.summary.cwd, moved.to_string_lossy());
    assert_eq!(moved_detail.summary.repo, moved.to_string_lossy());
    expect_code(
        &client,
        Request::ThreadMove(methods::ThreadMove {
            id: thread_id.clone(),
            cwd: "relative".to_owned(),
        }),
        ErrorCode::InvalidInput,
    )
    .await;

    let gate = sandbox.root().join("steer-gate");
    let first = send_prompt(
        &client,
        &thread_id,
        &format!("steer-tool {}", gate.display()),
        Vec::new(),
    )
    .await;
    let tool_open = PathBuf::from(format!("{}.tool_open", gate.display()));
    tokio::time::timeout(Duration::from_secs(10), async {
        while !tool_open.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("steer tool opened");
    let steering = rpc_ok(
        &client,
        Request::ThreadSend(methods::ThreadSend {
            id: thread_id.clone(),
            text: "steered".to_owned(),
            attachments: Vec::new(),
            turn_id: None,
        }),
    )
    .await;
    let Response::Send(SendOutcome::Steering { turn_id: steer_id }) = steering else {
        panic!("expected steering outcome, got {steering:?}");
    };
    expect_code(
        &client,
        Request::ThreadUpdate(methods::ThreadUpdate {
            id: thread_id.clone(),
            title: None,
            archived: None,
            unread: None,
            harness: Patch::Clear,
            settings: None,
        }),
        ErrorCode::Conflict,
    )
    .await;
    let detail = detail(&client, &thread_id).await;
    assert_eq!(detail.running_turn.expect("running turn").id, first.id);
    let wait_steer = rpc_ok(
        &client,
        Request::ThreadWaitTurn(methods::ThreadWaitTurn {
            id: thread_id.clone(),
            turn_id: steer_id.clone(),
            timeout_ms: Some(10_000),
        }),
    );
    let stop = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        rpc_ok(
            &client,
            Request::ThreadStop(methods::ThreadStop {
                id: thread_id.clone(),
            }),
        )
        .await;
    };
    let (steer_wait, ()) = tokio::join!(wait_steer, stop);
    let Response::Wait { outcome } = rpc_ok(
        &client,
        Request::ThreadWaitTurn(methods::ThreadWaitTurn {
            id: thread_id.clone(),
            turn_id: first.id.clone(),
            timeout_ms: Some(10_000),
        }),
    )
    .await
    else {
        panic!("expected wait response");
    };
    assert!(matches!(outcome, WaitOutcome::Completed { .. }));
    let Response::Wait { outcome } = steer_wait else {
        panic!("expected wait response");
    };
    assert_eq!(
        outcome,
        WaitOutcome::Discarded { error: None },
        "pending steer that never persisted a turn is discarded on stop"
    );
    assert_eq!(
        rpc_ok(
            &client,
            Request::ThreadDelete(methods::ThreadDelete {
                id: thread_id.clone(),
            }),
        )
        .await,
        Response::ThreadDeleted(ThreadDeleted::NoWorktree)
    );
    expect_code(
        &client,
        Request::ThreadGet(methods::ThreadGet {
            id: thread_id.clone(),
        }),
        ErrorCode::NotFound,
    )
    .await;
    server.shutdown().await;
}

#[tokio::test]
async fn configured_bot_home_cannot_move_or_delete() {
    let sandbox = Sandbox::new();
    sandbox.configure("", &format!("{}[bots.keeper]\n", echo_harness()));
    let work = sandbox.root().join("work");
    fs::create_dir(&work).expect("create work directory");
    let (server, client) = sandbox.start().await;
    let snapshot = rpc_ok(
        &client,
        Request::WorkspaceSnapshot(methods::WorkspaceSnapshot),
    )
    .await
    .snapshot();
    let home = snapshot
        .bots
        .iter()
        .find(|bot| bot.handle == "keeper")
        .expect("bot catalog entry")
        .home_thread
        .clone();
    expect_code(&client, thread_move(&home, &work), ErrorCode::Conflict).await;
    expect_code(
        &client,
        Request::ThreadDelete(methods::ThreadDelete { id: home.clone() }),
        ErrorCode::Conflict,
    )
    .await;
    let snapshot = rpc_ok(
        &client,
        Request::WorkspaceSnapshot(methods::WorkspaceSnapshot),
    )
    .await
    .snapshot();
    assert!(
        snapshot
            .bots
            .iter()
            .any(|bot| bot.handle == "keeper" && bot.home_thread == home)
    );
    let timer = rpc_ok(
        &client,
        Request::BotRemind(methods::BotRemind {
            bot: "keeper".to_owned(),
            due_at: 1_700_000_000_000,
            recurrence: None,
            prompt: "Check home.".to_owned(),
            reply_to: Some("123456789012345678".to_owned()),
        }),
    )
    .await
    .timer();
    assert_eq!(timer.bot, "keeper");
    server.shutdown().await;
}

#[tokio::test]
async fn git_handlers_read_repository_state() {
    let sandbox = Sandbox::new();
    let repo = sandbox.root().join("repo");
    fs::create_dir_all(&repo).expect("create repo directory");
    git(&repo, &["init", "--quiet", "--initial-branch=main"]);
    fs::write(repo.join("README.md"), "hello\n").expect("write readme");
    git(&repo, &["add", "--all"]);
    git(&repo, &["commit", "--quiet", "-m", "initial"]);
    git(&repo, &["branch", "feature"]);
    let (server, client) = sandbox.start().await;
    let thread_id = launch_id(&client, &repo, "", None).await;
    let canonical_repo = fs::canonicalize(&repo)
        .expect("canonical repo")
        .to_string_lossy()
        .into_owned();
    let branches = rpc_ok(
        &client,
        Request::GitBranches(methods::GitBranches {
            target: git_path(&repo),
        }),
    )
    .await
    .git_branches();
    assert!(
        branches
            .iter()
            .any(|branch| { branch.name == "main" && branch.current && !branch.remote })
    );
    assert!(
        branches
            .iter()
            .any(|branch| { branch.name == "feature" && !branch.current && !branch.remote })
    );
    let worktrees = rpc_ok(
        &client,
        Request::GitWorktrees(methods::GitWorktrees {
            target: git_path(&repo),
        }),
    )
    .await
    .git_worktrees();
    assert_eq!(worktrees.len(), 1);
    assert!(worktrees[0].main && !worktrees[0].bare);
    let nested = repo.join("nested");
    fs::create_dir_all(&nested).expect("create nested directory");
    let moved = rpc_ok(&client, thread_move(&thread_id, &nested))
        .await
        .thread_detail();
    assert_eq!(moved.summary.repo, canonical_repo);
    let plain = sandbox.root().join("plain");
    fs::create_dir_all(&plain).expect("create plain directory");
    expect_code(
        &client,
        Request::GitBranches(methods::GitBranches {
            target: git_path(&plain),
        }),
        ErrorCode::InvalidInput,
    )
    .await;
    server.shutdown().await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "bounded reads, browse metadata, and path confinement"
)]
async fn file_handlers_read_browse_and_confine_paths() {
    let sandbox = Sandbox::new();
    let root = sandbox.root().join("files");
    fs::create_dir_all(root.join("sub")).expect("create files root");
    fs::write(root.join("alpha.txt"), "alpha\n").expect("write alpha");
    fs::write(root.join("sub").join("beta.txt"), "0123456789").expect("write beta");
    fs::write(root.join("unicode.txt"), "ééé").expect("write unicode");
    fs::write(root.join("big.txt"), "x".repeat(512 * 1024 + 10)).expect("write big");
    let outside = sandbox.root().join("outside.txt");
    fs::write(&outside, "secret").expect("write outside");
    symlink(&outside, root.join("sub").join("escape.txt")).expect("symlink outside");
    symlink("alpha.txt", root.join("link.txt")).expect("symlink inside");
    assert!(
        Command::new("mkfifo")
            .arg(root.join("pipe"))
            .status()
            .expect("run mkfifo")
            .success()
    );
    let (server, client) = sandbox.start().await;

    for (path, max, expected, truncated) in [
        ("alpha.txt", None, "alpha\n", false),
        ("sub/beta.txt", Some(4), "0123", true),
        ("unicode.txt", Some(3), "é", true),
    ] {
        let content = rpc_ok(&client, file_read(&root, path, max))
            .await
            .file_content();
        assert_eq!(
            (
                content.path.as_str(),
                content.content.as_str(),
                content.truncated
            ),
            (path, expected, truncated)
        );
    }
    let big = rpc_ok(&client, file_read(&root, "big.txt", None))
        .await
        .file_content();
    assert_eq!((big.content.len(), big.truncated), (512 * 1024, true));
    for (path, code) in [
        ("../outside.txt", ErrorCode::InvalidInput),
        ("sub/escape.txt", ErrorCode::InvalidInput),
        ("sub", ErrorCode::InvalidInput),
        ("pipe", ErrorCode::InvalidInput),
        ("missing.txt", ErrorCode::NotFound),
    ] {
        expect_code(&client, file_read(&root, path, None), code).await;
    }
    let entries = rpc_ok(&client, file_browse(&root, None)).await.files();
    assert_eq!(entries.len(), 5);
    let entry = |name: &str| {
        entries
            .iter()
            .find(|entry| entry.name == name)
            .expect("entry")
    };
    assert_eq!(entry("sub").kind, FileEntryKind::Directory);
    assert_eq!(entry("link.txt").kind, FileEntryKind::Symlink);
    let entries = rpc_ok(&client, file_browse(&root, Some("sub")))
        .await
        .files();
    assert_eq!(entries.len(), 2);
    let beta = entries
        .iter()
        .find(|entry| entry.name == "beta.txt")
        .expect("beta entry");
    assert_eq!(beta.path, "sub/beta.txt");
    expect_code(
        &client,
        file_browse(&root, Some("../")),
        ErrorCode::InvalidInput,
    )
    .await;
    let many = root.join("many");
    fs::create_dir_all(&many).expect("create many directory");
    for index in 0..=1000 {
        fs::write(many.join(format!("{index}.txt")), "").expect("write entry");
    }
    expect_code(
        &client,
        file_browse(&root, Some("many")),
        ErrorCode::InvalidInput,
    )
    .await;
    server.shutdown().await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    clippy::wildcard_enum_match_arm,
    reason = "attachment, search, timer handler checks"
)]
async fn attachment_search_and_timer_handlers() {
    let sandbox = Sandbox::new();
    sandbox.configure(
        "",
        &format!("{}\n[bots.keeper]\n[bots.other]\n", echo_harness()),
    );
    let work = sandbox.root().join("work");
    fs::create_dir_all(&work).expect("create work directory");
    let (server, client) = sandbox.start().await;
    let thread_a = launch_id(&client, &work, "Alpha", Some("quick brown fox jump")).await;
    let _ = wait_completed(&client, &thread_a).await;
    let thread_b = launch_id(&client, &work, "Beta", Some("quick blue fox")).await;
    let _ = wait_completed(&client, &thread_b).await;
    let input = AttachmentInput {
        name: "note.txt".to_owned(),
        mime: "text/plain".to_owned(),
        data_base64: STANDARD.encode(b"hello attachment"),
    };
    let _ = send_prompt(&client, &thread_a, "see attached", vec![input]).await;
    let _ = wait_completed(&client, &thread_a).await;
    let Response::Entries(viz_protocol::EntryPage { entries, .. }) = rpc_ok(
        &client,
        Request::ThreadEntries(methods::ThreadEntries {
            id: thread_a.clone(),
            cursor: EntryCursor::Latest,
            limit: Some(50),
        }),
    )
    .await
    else {
        panic!("expected entries");
    };
    let digest = entries
        .iter()
        .find_map(|entry| match &entry.data {
            viz_protocol::EntryData::Prompt { attachments, .. } => attachments
                .first()
                .map(|attachment| attachment.digest.clone()),
            _ => None,
        })
        .expect("attachment digest");
    let data = rpc_ok(
        &client,
        Request::AttachmentGet(methods::AttachmentGet {
            thread_id: thread_a.clone(),
            digest: digest.clone(),
        }),
    )
    .await
    .attachment();
    assert_eq!(data.name, "note.txt");
    assert_eq!(data.data_base64, STANDARD.encode(b"hello attachment"));
    expect_code(
        &client,
        Request::AttachmentGet(methods::AttachmentGet {
            thread_id: thread_a.clone(),
            digest: "missing".to_owned(),
        }),
        ErrorCode::NotFound,
    )
    .await;
    let hits = rpc_ok(
        &client,
        Request::Search(methods::Search {
            query: "quick".to_owned(),
            thread_id: None,
            limit: None,
        }),
    )
    .await
    .search_hits();
    assert!(
        hits.iter()
            .any(|hit| hit.thread_id == thread_a && hit.thread_title == "Alpha")
    );
    assert!(
        hits.iter()
            .any(|hit| hit.thread_id == thread_b && hit.thread_title == "Beta")
    );

    let remind = |bot: &str, due_at: i64, prompt: &str, recurrence: Option<&str>| {
        Request::BotRemind(methods::BotRemind {
            bot: bot.to_owned(),
            due_at,
            recurrence: recurrence.map(str::to_owned),
            prompt: prompt.to_owned(),
            reply_to: None,
        })
    };
    expect_code(
        &client,
        remind("ghost", 100, "ghost", None),
        ErrorCode::InvalidInput,
    )
    .await;
    expect_code(
        &client,
        remind("keeper", 100, "bad cron", Some("0 0 * * * *")),
        ErrorCode::InvalidInput,
    )
    .await;
    expect_code(
        &client,
        Request::BotRemind(methods::BotRemind {
            bot: "keeper".to_owned(),
            due_at: 100,
            recurrence: None,
            prompt: "bad target".to_owned(),
            reply_to: Some("0".to_owned()),
        }),
        ErrorCode::InvalidInput,
    )
    .await;
    let _second = rpc_ok(&client, remind("keeper", 200, "second", None))
        .await
        .timer();
    let first = rpc_ok(&client, remind("keeper", 100, "first", None))
        .await
        .timer();
    let _other = rpc_ok(&client, remind("other", 150, "third", Some("0 9 * * *")))
        .await
        .timer();
    let timers = rpc_ok(
        &client,
        Request::BotReminders(methods::BotReminders { bot: None }),
    )
    .await
    .timers();
    assert_eq!(
        timers
            .iter()
            .map(|timer| timer.prompt.as_str())
            .collect::<Vec<_>>(),
        vec!["first", "third", "second"]
    );
    assert_eq!(
        rpc_ok(
            &client,
            Request::BotCancelReminder(methods::BotCancelReminder {
                id: first.id.clone()
            })
        )
        .await,
        Response::Ok
    );
    expect_code(
        &client,
        Request::BotCancelReminder(methods::BotCancelReminder { id: first.id }),
        ErrorCode::NotFound,
    )
    .await;
    server.shutdown().await;
}

#[tokio::test]
async fn second_daemon_same_state_fails_and_preserves_running_turn() {
    let sandbox = Sandbox::new();
    let work = sandbox.root().join("work");
    fs::create_dir_all(&work).expect("create work directory");
    let (server, client) = sandbox.start().await;
    let hold = sandbox.root().join("hold-second-daemon");
    let thread_id = launch_id(
        &client,
        &work,
        "Seeded",
        Some(&format!("hold {}", hold.display())),
    )
    .await;
    let started = PathBuf::from(format!("{}.started", hold.display()));
    tokio::time::timeout(Duration::from_secs(10), async {
        while !started.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("held turn started");
    let detail_now = detail(&client, &thread_id).await;
    let running = detail_now.running_turn.expect("running turn");
    let other_socket = sandbox.root().join("other.sock");
    let other_config = sandbox.root().join("other.toml");
    fs::write(
        &other_config,
        config_text(&other_socket, &sandbox.state, "", ""),
    )
    .expect("write other config");
    let error = Server::start(Some(&other_config))
        .await
        .expect_err("second daemon must fail");
    assert_refused(&error, "already owned");
    assert!(!other_socket.exists());
    assert_eq!(
        detail(&client, &thread_id)
            .await
            .running_turn
            .expect("running turn survives")
            .id,
        running.id
    );
    rpc_ok(
        &client,
        Request::ThreadStop(methods::ThreadStop { id: thread_id }),
    )
    .await;
    server.shutdown().await;
}

#[tokio::test]
async fn socket_lifecycle_rejects_unsafe_dirs_and_active_sockets() {
    let sandbox = Sandbox::new();
    let open = sandbox.root().join("open");
    fs::create_dir(&open).expect("create open directory");
    fs::set_permissions(&open, fs::Permissions::from_mode(0o755)).expect("chmod open");
    let open_socket = open.join("rpc.sock");
    let open_config = sandbox.root().join("open.toml");
    fs::write(
        &open_config,
        config_text(&open_socket, &sandbox.state, "", ""),
    )
    .expect("write config");
    let error = Server::start(Some(&open_config))
        .await
        .expect_err("public socket directory must fail");
    assert_refused(&error, "private directory");
    assert!(!open_socket.exists());

    let (server, _client) = sandbox.start().await;
    assert!(sandbox.socket.exists());
    let other_config = sandbox.root().join("other.toml");
    fs::write(
        &other_config,
        config_text(&sandbox.socket, &sandbox.root().join("other-state"), "", ""),
    )
    .expect("write other config");
    let error = Server::start(Some(&other_config))
        .await
        .expect_err("active socket must fail");
    assert_refused(&error, "already active");
    server.shutdown().await;
    assert!(!sandbox.socket.exists());
    let (restarted, client) = sandbox.start().await;
    assert_eq!(
        rpc_ok(
            &client,
            Request::Hello(methods::Hello {
                protocol_version: PROTOCOL_VERSION,
            }),
        )
        .await
        .hello()
        .environment,
        "test"
    );
    restarted.shutdown().await;
}

#[tokio::test]
async fn tailnet_bind_failure_cleans_up_socket() {
    let sandbox = Sandbox::new();
    let occupied = TcpListener::bind("127.0.0.1:0").expect("bind occupied port");
    let addr = occupied.local_addr().expect("occupied address");
    let localapi = sandbox.root().join("tailscaled.sock");
    sandbox.configure(
        "",
        &format!(
            "[server.tailnet]\nlisten = \"{addr}\"\nlocalapi = {:?}\n",
            localapi.to_str().expect("UTF-8 localapi path")
        ),
    );
    let error = Server::start(Some(&sandbox.config))
        .await
        .expect_err("occupied tailnet address must fail");
    assert_refused(&error, "binding tailnet listener");
    assert!(!sandbox.socket.exists());
}

#[tokio::test]
async fn rejects_invalid_and_reserved_environment_identifiers() {
    let sandbox = Sandbox::new();
    for invalid in [
        "",
        "../escape",
        "/tmp/abs",
        "a/b",
        "a\\b",
        "..",
        "bad name",
        "worktrees",
        "bots",
        "probe",
        "client",
        "logs",
    ] {
        let config = sandbox.root().join("invalid.toml");
        let text = format!(
            "[server]\nenvironment = {invalid:?}\nsocket = {:?}\nstate_dir = {:?}\n",
            sandbox.socket.to_str().expect("UTF-8 socket path"),
            sandbox.state.to_str().expect("UTF-8 state path"),
        );
        fs::write(&config, text).expect("write config");
        let error = Server::start(Some(&config))
            .await
            .expect_err("invalid environment must fail");
        assert_refused(&error, "environment name");
        assert!(!sandbox.state.exists());
    }
}

#[tokio::test]
async fn rejects_mismatched_database_schema_with_actionable_error() {
    let sandbox = Sandbox::new();
    let database = sandbox.state.join("test/viz.sqlite");
    fs::create_dir_all(database.parent().expect("database parent")).expect("create state dir");
    fs::File::create(&database).expect("create foreign database file");
    {
        use sqlx::Connection as _;
        let mut connection =
            sqlx::SqliteConnection::connect(&format!("sqlite:{}", database.display()))
                .await
                .expect("create foreign database");
        // A database whose applied migration 1 differs from ours (e.g. an
        // older viz schema) fails sqlx's checksum validation.
        #[expect(
            clippy::disallowed_methods,
            reason = "black-box test plants a foreign migration table in the sandbox SQLite database to test schema mismatch handling"
        )]
        sqlx::query(
            "CREATE TABLE _sqlx_migrations (version BIGINT PRIMARY KEY, description TEXT NOT NULL, \
             installed_on TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP, success BOOLEAN NOT NULL, \
             checksum BLOB NOT NULL, execution_time BIGINT NOT NULL)",
        )
        .execute(&mut connection)
        .await
        .expect("create migrations table");
        #[expect(
            clippy::disallowed_methods,
            reason = "black-box test plants a foreign migration table in the sandbox SQLite database to test schema mismatch handling"
        )]
        sqlx::query(
            "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
             VALUES (1, 'schema', TRUE, x'00', 0)",
        )
        .execute(&mut connection)
        .await
        .expect("record foreign migration");
        connection.close().await.expect("close foreign database");
    }
    let error = Server::start(Some(&sandbox.config))
        .await
        .expect_err("mismatched database must be rejected");
    let message = error.to_string();
    assert!(message.contains("incompatible SQLite schema"), "{message}");
    assert!(message.contains("move this state directory"), "{message}");
    assert!(message.contains("matching viz version"), "{message}");
    assert!(!message.contains("delete"), "{message}");
    assert!(!sandbox.socket.exists());

    fs::remove_file(&database).expect("remove foreign database");
    let (server, _client) = sandbox.start().await;
    server.shutdown().await;
}

#[tokio::test]
async fn shutdown_preserves_replaced_socket_path() {
    let sandbox = Sandbox::new();
    let (server, _client) = sandbox.start().await;
    fs::remove_file(&sandbox.socket).expect("remove socket path");
    fs::write(&sandbox.socket, "replacement").expect("write replacement");
    server.shutdown().await;
    assert_eq!(
        fs::read_to_string(&sandbox.socket).expect("replacement survives"),
        "replacement"
    );
}

async fn write_wire(
    stream: &mut tokio::net::UnixStream,
    message: &WireMessage,
) -> Result<(), Box<dyn std::error::Error>> {
    let payload = viz_rpc::encode_message(message)?;
    let length = u32::try_from(payload.len())?;
    stream.write_all(&length.to_be_bytes()).await?;
    stream.write_all(&payload).await?;
    Ok(())
}

async fn read_wire(
    stream: &mut tokio::net::UnixStream,
) -> Result<WireMessage, Box<dyn std::error::Error>> {
    let mut length = [0_u8; 4];
    stream.read_exact(&mut length).await?;
    let length = u32::from_be_bytes(length) as usize;
    let mut payload = vec![0_u8; length];
    stream.read_exact(&mut payload).await?;
    Ok(viz_rpc::decode_message(&payload)?)
}

#[tokio::test]
async fn client_half_close_receives_every_queued_reply() -> Result<(), Box<dyn std::error::Error>> {
    let sandbox = Sandbox::new();
    let (server, _client) = sandbox.start().await;
    let mut stream = tokio::net::UnixStream::connect(&sandbox.socket).await?;
    write_wire(
        &mut stream,
        &WireMessage::Request {
            id: 0,
            request: Request::Hello(methods::Hello {
                protocol_version: PROTOCOL_VERSION,
            }),
        },
    )
    .await?;
    for id in 1..100 {
        write_wire(
            &mut stream,
            &WireMessage::Request {
                id,
                request: Request::WorkspaceSnapshot(methods::WorkspaceSnapshot),
            },
        )
        .await?;
    }
    stream.shutdown().await?;
    let mut ids = Vec::new();
    for _ in 0..100 {
        let frame = tokio::time::timeout(Duration::from_secs(10), read_wire(&mut stream)).await??;
        let WireMessage::Response { id, result } = frame else {
            panic!("expected response frame, got {frame:?}");
        };
        if let Err(error) = result {
            assert!(
                error.code == ErrorCode::Unavailable,
                "response {id} failed unexpectedly: {error:?}"
            );
        }
        ids.push(id);
    }
    ids.sort_unstable();
    assert_eq!(ids, (0..100).collect::<Vec<_>>());
    server.shutdown().await;
    Ok(())
}
