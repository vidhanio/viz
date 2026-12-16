//! Integration tests driving the server over a temporary Unix socket.

use std::{
    collections::BTreeMap,
    fs,
    net::TcpListener,
    os::unix::fs::{PermissionsExt as _, symlink},
    path::{Path, PathBuf},
    process::Command,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use tempfile::TempDir;
use viz_protocol::{
    AttachmentData, AttachmentInput, AttachmentRef, BotInfo, EntryCursor, EntryData, EntryId,
    ErrorCode, FileContent, FileEntry, FileEntryKind, GitBranch, GitChangeKind, GitDiff, GitStatus,
    GitTarget, GitWorktree, HarnessInfo, Hello, OptionValue, PROTOCOL_VERSION, Patch,
    PermissionPolicy, Request, Response, RpcError, SearchHit, ThreadDeleted, ThreadDetail,
    ThreadId, Timer, TurnId, TurnOrigin, TurnStatus, TurnSummary, WorkspaceSnapshot,
};
use viz_rpc::{Client, Error as RpcClientError};
use viz_server::{
    ServeError, Server,
    store::{NewThread, Store, StoreError},
};

struct Sandbox {
    dir: TempDir,
    config: PathBuf,
    socket: PathBuf,
    state: PathBuf,
    database: PathBuf,
}

fn config_text(socket: &Path, state: &Path, top_level: &str, extra: &str) -> String {
    format!(
        "{top_level}\n[server]\nenvironment = \"test\"\nsocket = {:?}\nstate_dir = {:?}\n{extra}",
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
            database: root.join("state/test/viz.sqlite"),
            dir,
        };
        sandbox.configure("", "");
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

    async fn open_store(&self) -> Store {
        fs::create_dir_all(self.database.parent().expect("database parent")).expect("state dir");
        Store::open(&self.database).await.expect("open store")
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
    fn git_status(self) -> GitStatus;
    fn git_diff(self) -> GitDiff;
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

    extract!(git_status, GitStatus, Response::GitStatus(value) => value);

    extract!(git_diff, GitDiff, Response::GitDiff(value) => value);

    extract!(git_branches, Vec<GitBranch>, Response::GitBranches { branches } => branches);

    extract!(git_worktrees, Vec<GitWorktree>, Response::GitWorktrees { worktrees } => worktrees);

    extract!(attachment, AttachmentData, Response::Attachment(value) => value);

    extract!(search_hits, Vec<SearchHit>, Response::SearchHits { hits } => hits);

    extract!(timer, Timer, Response::Timer(value) => value);

    extract!(timers, Vec<Timer>, Response::Timers { timers } => timers);
}

#[expect(clippy::panic, reason = "test helper asserts the RPC error variant")]
async fn rpc_err(client: &Client, request: Request) -> RpcError {
    match client.call(request).await {
        Err(RpcClientError::Rpc(error)) => error,
        other => panic!("expected RPC error, got {other:?}"),
    }
}

async fn rpc_ok(client: &Client, request: Request) -> Response {
    client.call(request).await.expect("RPC succeeds")
}

async fn expect_code(client: &Client, request: Request, code: ErrorCode) {
    assert_eq!(rpc_err(client, request).await.code, code);
}

async fn detail(client: &Client, id: &ThreadId) -> ThreadDetail {
    rpc_ok(client, Request::ThreadGet { id: id.clone() })
        .await
        .thread_detail()
}

fn assert_refused(error: &ServeError, needle: &str) {
    assert!(matches!(error, ServeError::Refused(_)), "{error}");
    assert!(error.to_string().contains(needle), "{error}");
}

trait PutAttachment {
    async fn put_attachment(
        &self,
        thread_id: ThreadId,
        input: &AttachmentInput,
    ) -> Result<AttachmentRef, StoreError>;
}

impl PutAttachment for Store {
    async fn put_attachment(
        &self,
        thread_id: ThreadId,
        input: &AttachmentInput,
    ) -> Result<AttachmentRef, StoreError> {
        let batch = Self::validate_attachments(std::slice::from_ref(input))?;
        Ok(self
            .put_attachments(thread_id, &batch)
            .await?
            .pop()
            .expect("validated attachment"))
    }
}

async fn make_thread(store: &Store, cwd: &str, title: &str, bot: Option<&str>) -> ThreadId {
    let mut thread = NewThread::new(cwd, cwd);
    thread.title = title.to_owned();
    thread.bot = bot.map(str::to_owned);
    store
        .create_thread(thread)
        .await
        .expect("create thread")
        .summary
        .id
}

async fn seed_thread(store: &Store, cwd: &Path) -> ThreadId {
    make_thread(store, &cwd.to_string_lossy(), "", None).await
}

async fn enqueue(store: &Store, thread_id: &ThreadId, text: &str) -> TurnSummary {
    store
        .enqueue_turn(
            thread_id.clone(),
            viz_protocol::Prompt {
                text: text.to_owned(),
                attachments: Vec::new(),
            },
            TurnOrigin::User,
            None,
        )
        .await
        .expect("enqueue turn")
}

async fn insert_text(store: &Store, thread_id: &ThreadId, text: &str) {
    store
        .upsert_entry(
            thread_id.clone(),
            EntryId::new(),
            None,
            EntryData::Text {
                text: text.to_owned(),
            },
        )
        .await
        .expect("upsert entry");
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
    Request::ThreadMove {
        id: id.clone(),
        cwd: cwd.to_string_lossy().into_owned(),
    }
}

fn cancel_queued(id: &ThreadId, turn_id: &TurnId) -> Request {
    Request::ThreadCancelQueued {
        id: id.clone(),
        turn_id: turn_id.clone(),
    }
}

fn git_path(path: &Path) -> GitTarget {
    GitTarget::Path {
        path: path.to_string_lossy().into_owned(),
    }
}

fn file_read(root: &Path, path: &str, max_bytes: Option<u64>) -> Request {
    Request::FileRead {
        root: root.to_string_lossy().into_owned(),
        path: path.to_owned(),
        max_bytes,
    }
}

fn file_browse(root: &Path, path: Option<&str>) -> Request {
    Request::FileBrowse {
        root: root.to_string_lossy().into_owned(),
        path: path.map(str::to_owned),
    }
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
    let work = sandbox.root().join("work");
    fs::create_dir_all(&work).expect("create work directory");
    let store = sandbox.open_store().await;
    let work_text = work.to_string_lossy().into_owned();
    let bot_thread_id = make_thread(&store, &work_text, "", Some("sample")).await;
    drop(store);
    let (server, client) = sandbox.start().await;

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
        Request::Hello {
            protocol_version: PROTOCOL_VERSION + 1,
        },
        ErrorCode::InvalidInput,
    )
    .await;
    let hello = rpc_ok(
        &client,
        Request::Hello {
            protocol_version: PROTOCOL_VERSION,
        },
    )
    .await
    .hello();
    assert_eq!(
        (hello.environment.as_str(), hello.protocol_version),
        ("test", PROTOCOL_VERSION)
    );
    let snapshot = rpc_ok(&client, Request::WorkspaceSnapshot).await.snapshot();
    assert_eq!(snapshot.pinned_repos, vec!["/srv/pinned"]);
    assert_eq!(
        snapshot.harnesses,
        vec![HarnessInfo {
            id: "echo".to_owned(),
            name: "echo".to_owned(),
            default: true,
            options: Vec::new(),
            commands: Vec::new(),
        }]
    );
    assert_eq!(
        snapshot.bots,
        vec![BotInfo {
            handle: "sample".to_owned(),
            name: "sample".to_owned(),
            home_thread: bot_thread_id,
            avatar: None,
            discord_connected: false,
        }]
    );
    let error = rpc_err(
        &client,
        Request::ThreadWait {
            id: ThreadId::new(),
            timeout_ms: None,
        },
    )
    .await;
    assert_eq!(error.code, ErrorCode::NotFound);
    server.shutdown().await;
}

#[tokio::test]
async fn startup_interrupts_running_turns() {
    let sandbox = Sandbox::new();
    let work = sandbox.root().join("work");
    fs::create_dir_all(&work).expect("create work directory");
    let store = sandbox.open_store().await;
    let thread_id = make_thread(&store, &work.to_string_lossy(), "Seeded", None).await;
    let running = enqueue(&store, &thread_id, "run").await;
    store
        .start_next_turn(thread_id.clone())
        .await
        .expect("start turn")
        .expect("turn to start");
    store
        .upsert_entry(
            thread_id.clone(),
            EntryId::new(),
            Some(running.id.clone()),
            EntryData::Text {
                text: "live output".to_owned(),
            },
        )
        .await
        .expect("upsert running entry");
    drop(store);
    let (server, client) = sandbox.start().await;

    let Response::Entries { turns, .. } = rpc_ok(
        &client,
        Request::ThreadEntries {
            id: thread_id.clone(),
            cursor: EntryCursor::Latest,
            limit: Some(1),
        },
    )
    .await
    else {
        panic!("expected entries");
    };
    let interrupted = turns
        .iter()
        .find(|turn| turn.id == running.id)
        .expect("turn");
    assert_eq!(interrupted.status, TurnStatus::Interrupted);
    assert!(interrupted.ended_at.is_some());
    server.shutdown().await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "update, move, cancel, and delete checks"
)]
async fn thread_update_move_cancel_queued_and_delete() {
    let sandbox = Sandbox::new();
    let work = sandbox.root().join("work");
    let moved = sandbox.root().join("moved");
    fs::create_dir_all(&work).expect("create work directory");
    fs::create_dir_all(&moved).expect("create moved directory");
    let store = sandbox.open_store().await;
    let thread_id = make_thread(&store, &work.to_string_lossy(), "Original", None).await;
    drop(store);
    let (server, client) = sandbox.start().await;

    let updated = rpc_ok(
        &client,
        Request::ThreadUpdate {
            id: thread_id.clone(),
            title: Some("Renamed".to_owned()),
            archived: Some(true),
            unread: None,
            harness: Patch::Set("echo".to_owned()),
            model: Patch::Set("model-1".to_owned()),
            options: Some(BTreeMap::from([(
                "thinking".to_owned(),
                OptionValue::Boolean(true),
            )])),
            permissions: Some(PermissionPolicy::Allow),
        },
    )
    .await
    .thread_detail();
    assert_eq!(
        (
            updated.summary.title.as_str(),
            updated.summary.archived,
            updated.summary.harness.as_deref(),
            updated.permissions,
            updated.options.get("thinking").cloned(),
        ),
        (
            "Renamed",
            true,
            Some("echo"),
            PermissionPolicy::Allow,
            Some(OptionValue::Boolean(true))
        )
    );
    let moved_detail = rpc_ok(&client, thread_move(&thread_id, &moved))
        .await
        .thread_detail();
    assert_eq!(moved_detail.summary.cwd, moved.to_string_lossy());
    assert_eq!(moved_detail.summary.repo, moved.to_string_lossy());
    expect_code(
        &client,
        Request::ThreadMove {
            id: thread_id.clone(),
            cwd: "relative".to_owned(),
        },
        ErrorCode::InvalidInput,
    )
    .await;

    let store = sandbox.open_store().await;
    let turn_a = enqueue(&store, &thread_id, "a").await;
    let turn_b = enqueue(&store, &thread_id, "b").await;
    drop(store);
    expect_code(
        &client,
        Request::ThreadUpdate {
            id: thread_id.clone(),
            title: None,
            archived: None,
            unread: None,
            harness: Patch::Set("other".to_owned()),
            model: Patch::Unchanged,
            options: None,
            permissions: None,
        },
        ErrorCode::Conflict,
    )
    .await;
    assert_eq!(
        rpc_ok(&client, cancel_queued(&thread_id, &turn_a.id)).await,
        Response::Ok
    );
    let drained = detail(&client, &thread_id).await;
    assert_eq!(drained.queued_turns, Vec::new());
    assert!(drained.running_turn.is_none());
    let store = sandbox.open_store().await;
    let turns = store.list_turns(thread_id.clone()).await.expect("turns");
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0].status, TurnStatus::Cancelled);
    assert_eq!(turns[1].id, turn_b.id);
    assert_eq!(turns[1].status, TurnStatus::Failed);
    drop(store);
    expect_code(
        &client,
        cancel_queued(&thread_id, &turn_a.id),
        ErrorCode::Conflict,
    )
    .await;
    expect_code(
        &client,
        cancel_queued(&thread_id, &TurnId::new()),
        ErrorCode::NotFound,
    )
    .await;
    assert_eq!(
        rpc_ok(
            &client,
            Request::ThreadDelete {
                id: thread_id.clone(),
            },
        )
        .await,
        Response::ThreadDeleted(ThreadDeleted::NoWorktree)
    );
    expect_code(
        &client,
        Request::ThreadGet {
            id: thread_id.clone(),
        },
        ErrorCode::NotFound,
    )
    .await;
    server.shutdown().await;
}

#[tokio::test]
async fn configured_bot_home_cannot_move_or_delete() {
    let sandbox = Sandbox::new();
    sandbox.configure("", "[bots.keeper]\n");
    let work = sandbox.root().join("work");
    fs::create_dir(&work).expect("create work directory");
    let (server, client) = sandbox.start().await;
    let snapshot = rpc_ok(&client, Request::WorkspaceSnapshot).await.snapshot();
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
        Request::ThreadDelete { id: home.clone() },
        ErrorCode::Conflict,
    )
    .await;
    let snapshot = rpc_ok(&client, Request::WorkspaceSnapshot).await.snapshot();
    assert!(
        snapshot
            .bots
            .iter()
            .any(|bot| bot.handle == "keeper" && bot.home_thread == home)
    );
    let timer = rpc_ok(
        &client,
        Request::BotRemind {
            bot: "keeper".to_owned(),
            due_at: 1_700_000_000_000,
            recurrence: None,
            prompt: "Check home.".to_owned(),
            reply_to: Some("123456789012345678".to_owned()),
        },
    )
    .await
    .timer();
    assert_eq!(timer.bot, "keeper");
    server.shutdown().await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "git handler coverage around one repository"
)]
async fn git_handlers_read_repository_state() {
    let sandbox = Sandbox::new();
    let repo = sandbox.root().join("repo");
    fs::create_dir_all(&repo).expect("create repo directory");
    git(&repo, &["init", "--quiet", "--initial-branch=main"]);
    fs::write(repo.join("README.md"), "hello\n").expect("write readme");
    git(&repo, &["add", "--all"]);
    git(&repo, &["commit", "--quiet", "-m", "initial"]);
    git(&repo, &["branch", "feature"]);
    let store = sandbox.open_store().await;
    let thread_id = seed_thread(&store, &repo).await;
    drop(store);
    let (server, client) = sandbox.start().await;

    fs::write(repo.join("README.md"), "hello\nworld\n").expect("modify readme");
    fs::write(repo.join("staged.txt"), "staged\n").expect("write staged file");
    git(&repo, &["add", "staged.txt"]);
    fs::write(repo.join("new.txt"), "new\n").expect("write untracked file");
    let canonical_repo = fs::canonicalize(&repo)
        .expect("canonical repo")
        .to_string_lossy()
        .into_owned();
    let status = rpc_ok(
        &client,
        Request::GitStatus {
            target: GitTarget::Thread {
                thread_id: thread_id.clone(),
            },
        },
    )
    .await
    .git_status();
    assert_eq!(status.root, canonical_repo);
    assert_eq!(status.branch.as_deref(), Some("main"));
    let file = |path: &str| {
        status
            .files
            .iter()
            .find(|file| file.path == path)
            .expect("status file")
    };
    assert_eq!(
        (file("staged.txt").status, file("staged.txt").staged),
        (GitChangeKind::Added, true)
    );
    assert_eq!(
        (file("README.md").status, file("README.md").staged),
        (GitChangeKind::Modified, false)
    );
    assert_eq!(
        (file("new.txt").status, file("new.txt").staged),
        (GitChangeKind::Untracked, false)
    );

    let diff = rpc_ok(
        &client,
        Request::GitDiff {
            target: git_path(&repo),
            path: None,
        },
    )
    .await
    .git_diff();
    assert_eq!(diff.root, canonical_repo);
    assert!(!diff.truncated && diff.patch.contains("+world") && diff.patch.contains("new.txt"));
    let branches = rpc_ok(
        &client,
        Request::GitBranches {
            target: git_path(&repo),
        },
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
        Request::GitWorktrees {
            target: git_path(&repo),
        },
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
        Request::GitStatus {
            target: git_path(&plain),
        },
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
    reason = "attachment, search, timer handler checks"
)]
async fn attachment_search_and_timer_handlers() {
    let sandbox = Sandbox::new();
    sandbox.configure("", "[bots.keeper]\n[bots.other]\n");
    let work = sandbox.root().join("work");
    fs::create_dir_all(&work).expect("create work directory");
    let store = sandbox.open_store().await;
    let work_text = work.to_string_lossy().into_owned();
    let thread_a = make_thread(&store, &work_text, "Alpha", None).await;
    let thread_b = make_thread(&store, &work_text, "Beta", None).await;
    insert_text(&store, &thread_a, "quick brown fox jump").await;
    insert_text(&store, &thread_b, "quick blue fox").await;
    let attachment = store
        .put_attachment(
            thread_a.clone(),
            &AttachmentInput {
                name: "note.txt".to_owned(),
                mime: "text/plain".to_owned(),
                data_base64: STANDARD.encode(b"hello attachment"),
            },
        )
        .await
        .expect("put attachment");
    drop(store);
    let (server, client) = sandbox.start().await;

    let data = rpc_ok(
        &client,
        Request::AttachmentGet {
            thread_id: thread_a.clone(),
            digest: attachment.digest.clone(),
        },
    )
    .await
    .attachment();
    assert_eq!(data.name, "note.txt");
    assert_eq!(data.data_base64, STANDARD.encode(b"hello attachment"));
    expect_code(
        &client,
        Request::AttachmentGet {
            thread_id: thread_a.clone(),
            digest: "missing".to_owned(),
        },
        ErrorCode::NotFound,
    )
    .await;
    let hits = rpc_ok(
        &client,
        Request::Search {
            query: "quick".to_owned(),
            thread_id: None,
            limit: None,
        },
    )
    .await
    .search_hits();
    assert_eq!(hits.len(), 2);
    assert!(hits.iter().any(|hit| {
        hit.thread_id == thread_a && hit.thread_title == "Alpha" && hit.snippet.contains("quick")
    }));

    let remind =
        |bot: &str, due_at: i64, prompt: &str, recurrence: Option<&str>| Request::BotRemind {
            bot: bot.to_owned(),
            due_at,
            recurrence: recurrence.map(str::to_owned),
            prompt: prompt.to_owned(),
            reply_to: None,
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
        Request::BotRemind {
            bot: "keeper".to_owned(),
            due_at: 100,
            recurrence: None,
            prompt: "bad target".to_owned(),
            reply_to: Some("0".to_owned()),
        },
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
    let timers = rpc_ok(&client, Request::BotReminders { bot: None })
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
            Request::BotCancelReminder {
                id: first.id.clone(),
            },
        )
        .await,
        Response::Ok
    );
    expect_code(
        &client,
        Request::BotCancelReminder { id: first.id },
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
    let store = sandbox.open_store().await;
    let thread_id = seed_thread(&store, &work).await;
    drop(store);
    let (server, client) = sandbox.start().await;
    let store = sandbox.open_store().await;
    let running = enqueue(&store, &thread_id, "run").await;
    store
        .start_next_turn(thread_id.clone())
        .await
        .expect("start turn")
        .expect("turn to start");
    drop(store);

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
            Request::Hello {
                protocol_version: PROTOCOL_VERSION,
            },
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
async fn rejects_invalid_environment_identifiers() {
    let sandbox = Sandbox::new();
    for invalid in ["", "../escape", "/tmp/abs", "a/b", "a\\b", "..", "bad name"] {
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
        assert_refused(&error, "invalid environment");
        assert!(!sandbox.state.exists());
    }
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
