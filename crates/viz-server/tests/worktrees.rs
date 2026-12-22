//! Managed worktrees and thread forking over the real RPC transport and
//! `viz-mock-acp` fixture, using temporary Git repositories.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use tempfile::TempDir;
use viz_protocol::{
    AttachmentInput, ErrorCode, OptionValue, Patch, Request, Response, ThreadDeleted, ThreadDetail,
    ThreadSettings, WaitOutcome, WorktreeMode, methods,
};
use viz_rpc::{Client, Error as RpcClientError};
use viz_server::Server;

struct Sandbox {
    dir: TempDir,
    config: PathBuf,
    socket: PathBuf,
    state: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("temporary directory");
        let root = dir.path();
        let sandbox = Self {
            socket: root.join("run/rpc.sock"),
            state: root.join("state"),
            config: root.join("config.toml"),
            dir,
        };
        let harness = viz_testkit::mock_acp_harness("echo", "Echo fixture", &[])
            .to_toml()
            .expect("serialize echo harness");
        let text = format!(
            "[server]\nenvironment = \"test\"\nsocket = {:?}\nstate_dir = {:?}\nprobe_settle_ms = 20\n\n{harness}",
            sandbox.socket.to_str().expect("UTF-8 socket"),
            sandbox.state.to_str().expect("UTF-8 state"),
        );
        fs::write(&sandbox.config, text).expect("write config");
        sandbox
    }

    fn root(&self) -> &Path {
        self.dir.path()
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

    fn worktrees_root(&self) -> PathBuf {
        fs::canonicalize(&self.state)
            .expect("canonical state")
            .join("worktrees")
    }
}

#[expect(
    clippy::panic,
    clippy::wildcard_enum_match_arm,
    reason = "test helpers extract the expected wire variants"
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
    reason = "test helper extracts the delete outcome"
)]
fn deleted(response: Response) -> ThreadDeleted {
    match response {
        Response::ThreadDeleted(outcome) => outcome,
        other => panic!("expected thread deleted, got {other:?}"),
    }
}

#[expect(clippy::panic, reason = "test helper reports an unexpected RPC error")]
async fn rpc_err(client: &Client, request: Request) -> viz_protocol::RpcError {
    match client.call_raw(request).await {
        Err(RpcClientError::Rpc(error)) => error,
        other => panic!("expected RPC error, got {other:?}"),
    }
}

async fn rpc_ok(client: &Client, request: Request) -> Response {
    client.call_raw(request).await.expect("RPC succeeds")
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

fn init_repo(dir: &Path) {
    fs::create_dir_all(dir).expect("create repo directory");
    git(dir, &["init", "--quiet", "--initial-branch=main"]);
    fs::write(dir.join("README.md"), "hello\n").expect("write readme");
    git(dir, &["add", "--all"]);
    git(dir, &["commit", "--quiet", "-m", "initial"]);
}

fn launch_worktree(cwd: &Path, branch: &str, title: &str) -> Request {
    Request::ThreadLaunch(methods::ThreadLaunch {
        thread_id: None,
        turn_id: None,
        cwd: cwd.to_string_lossy().into_owned(),
        parent: None,
        title: Some(title.to_owned()),
        worktree_branch: Some(branch.to_owned()),
        harness: Some("echo".to_owned()),
        settings: ThreadSettings::default(),
        prompt: None,
        attachments: Vec::new(),
    })
}

fn launch(cwd: &Path, title: &str) -> Request {
    Request::ThreadLaunch(methods::ThreadLaunch {
        thread_id: None,
        turn_id: None,
        cwd: cwd.to_string_lossy().into_owned(),
        parent: None,
        title: Some(title.to_owned()),
        worktree_branch: None,
        harness: Some("echo".to_owned()),
        settings: ThreadSettings::default(),
        prompt: None,
        attachments: Vec::new(),
    })
}

#[expect(
    clippy::panic,
    clippy::wildcard_enum_match_arm,
    reason = "test helper extracts the expected wait response"
)]
fn wait_outcome(response: Response) -> WaitOutcome {
    match response {
        Response::Wait { outcome } => outcome,
        other => panic!("expected wait response, got {other:?}"),
    }
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one worktree launch and branch-reuse workflow reads in order"
)]
async fn worktree_launch_uses_main_repo_and_managed_path() {
    let sandbox = Sandbox::new();
    let repo = sandbox.root().join("repo");
    init_repo(&repo);
    let canonical_repo = fs::canonicalize(&repo).expect("canonical repo");
    let (server, client) = sandbox.start().await;

    let launched =
        thread(rpc_ok(&client, launch_worktree(&repo, "feature/build", "Worktree")).await);
    let expected_path = PathBuf::from(launched.summary.cwd.clone());
    assert!(
        expected_path
            .parent()
            .and_then(|parent| parent.file_name())
            .is_some_and(|name| name.to_string_lossy().starts_with("repo-")),
        "managed path keeps readable repository prefix: {}",
        expected_path.display()
    );
    assert!(
        expected_path
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with("feature-build-")),
        "managed path sanitizes branch and adds a collision hash: {}",
        expected_path.display()
    );
    assert_eq!(launched.summary.title, "Worktree");
    assert_eq!(launched.summary.repo, canonical_repo.to_string_lossy());
    assert_eq!(
        launched.summary.cwd,
        expected_path.to_string_lossy().into_owned()
    );
    assert_eq!(
        launched.summary.worktree.as_deref(),
        Some(expected_path.to_string_lossy().as_ref())
    );
    assert!(expected_path.join("README.md").is_file());
    assert_eq!(
        git(&expected_path, &["branch", "--show-current"]).trim(),
        "feature/build"
    );

    let normal = thread(rpc_ok(&client, launch(&repo, "Main")).await);
    assert_eq!(normal.summary.repo, launched.summary.repo);
    let Response::WorkspaceSnapshot(snapshot) = rpc_ok(
        &client,
        Request::WorkspaceSnapshot(methods::WorkspaceSnapshot),
    )
    .await
    else {
        panic!("expected workspace snapshot");
    };
    assert_eq!(
        snapshot
            .threads
            .iter()
            .filter(|thread| thread.repo == canonical_repo.to_string_lossy())
            .count(),
        2
    );

    git(&repo, &["branch", "existing"]);
    let existing = thread(rpc_ok(&client, launch_worktree(&repo, "existing", "Existing")).await);
    assert_eq!(
        git(
            Path::new(&existing.summary.cwd),
            &["branch", "--show-current"]
        )
        .trim(),
        "existing"
    );
    let error = rpc_err(&client, launch_worktree(&repo, "existing", "Again")).await;
    assert_eq!(error.code, ErrorCode::Conflict);
    let error = rpc_err(&client, launch_worktree(&repo, "main", "Main")).await;
    assert_eq!(error.code, ErrorCode::Conflict);
    let Response::GitWorktrees { worktrees } = rpc_ok(
        &client,
        Request::GitWorktrees(methods::GitWorktrees {
            target: viz_protocol::GitTarget::Path {
                path: repo.to_string_lossy().into_owned(),
            },
        }),
    )
    .await
    else {
        panic!("expected worktrees response");
    };
    assert_eq!(worktrees.len(), 3);
    assert!(
        worktrees
            .iter()
            .any(|worktree| worktree.branch.as_deref() == Some("feature/build"))
    );
    assert!(
        worktrees
            .iter()
            .any(|worktree| worktree.branch.as_deref() == Some("existing"))
    );
    server.shutdown().await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one clean-delete and dirty-keep workflow reads in order"
)]
async fn deleting_a_thread_removes_a_clean_worktree_and_keeps_a_dirty_one() {
    let sandbox = Sandbox::new();
    let repo = sandbox.root().join("repo");
    init_repo(&repo);
    let (server, client) = sandbox.start().await;

    let clean = thread(rpc_ok(&client, launch_worktree(&repo, "clean", "Clean")).await);
    let clean_path = PathBuf::from(clean.summary.cwd.clone());
    assert!(clean_path.is_dir());
    let outcome = deleted(
        rpc_ok(
            &client,
            Request::ThreadDelete(methods::ThreadDelete {
                id: clean.summary.id.clone(),
            }),
        )
        .await,
    );
    assert_eq!(
        outcome,
        ThreadDeleted::Removed {
            path: clean_path.to_string_lossy().into_owned(),
        }
    );
    assert!(!clean_path.exists());
    assert!(
        git(&repo, &["branch", "--list", "clean"])
            .trim()
            .contains("clean")
    );

    let dirty = thread(rpc_ok(&client, launch_worktree(&repo, "dirty", "Dirty")).await);
    let dirty_path = PathBuf::from(dirty.summary.cwd.clone());
    fs::write(dirty_path.join("scratch.txt"), "not committed\n").expect("dirty worktree");
    let outcome = deleted(
        rpc_ok(
            &client,
            Request::ThreadDelete(methods::ThreadDelete {
                id: dirty.summary.id.clone(),
            }),
        )
        .await,
    );
    assert!(
        matches!(&outcome, ThreadDeleted::Kept { path, reason }
            if path == &dirty_path.to_string_lossy() && reason.contains("local changes")),
        "expected kept dirty worktree, got {outcome:?}"
    );
    assert!(dirty_path.join("scratch.txt").is_file());
    assert!(
        git(&repo, &["branch", "--list", "dirty"])
            .trim()
            .contains("dirty")
    );
    assert!(
        git(&repo, &["worktree", "list", "--porcelain"])
            .contains(dirty_path.to_string_lossy().as_ref())
    );
    let error = rpc_err(
        &client,
        Request::ThreadGet(methods::ThreadGet {
            id: dirty.summary.id,
        }),
    )
    .await;
    assert_eq!(error.code, ErrorCode::NotFound);

    let modified = thread(rpc_ok(&client, launch_worktree(&repo, "modified", "Modified")).await);
    let modified_path = PathBuf::from(modified.summary.cwd.clone());
    fs::write(modified_path.join("README.md"), "changed\n").expect("modify tracked file");
    let outcome = deleted(
        rpc_ok(
            &client,
            Request::ThreadDelete(methods::ThreadDelete {
                id: modified.summary.id.clone(),
            }),
        )
        .await,
    );
    assert!(
        matches!(&outcome, ThreadDeleted::Kept { path, reason }
            if path == &modified_path.to_string_lossy() && reason.contains("local changes")),
        "expected kept modified worktree, got {outcome:?}"
    );
    assert_eq!(
        fs::read_to_string(modified_path.join("README.md")).expect("read modified file"),
        "changed\n"
    );
    assert!(
        git(&repo, &["branch", "--list", "modified"])
            .trim()
            .contains("modified")
    );
    assert!(
        git(&repo, &["worktree", "list", "--porcelain"])
            .contains(modified_path.to_string_lossy().as_ref())
    );
    server.shutdown().await;
}

#[tokio::test]
async fn deletion_keeps_untracked_worktree_when_status_hides_untracked() {
    let sandbox = Sandbox::new();
    let repo = sandbox.root().join("repo");
    init_repo(&repo);
    git(&repo, &["config", "status.showUntrackedFiles", "no"]);
    let (server, client) = sandbox.start().await;

    let hidden = thread(rpc_ok(&client, launch_worktree(&repo, "hidden", "Hidden")).await);
    let hidden_path = PathBuf::from(hidden.summary.cwd.clone());
    fs::write(hidden_path.join("untracked.txt"), "keep me\n").expect("write untracked file");
    assert_eq!(
        git(&hidden_path, &["status", "--porcelain"]).trim(),
        "",
        "fixture Git config must hide untracked files from status"
    );
    let outcome = deleted(
        rpc_ok(
            &client,
            Request::ThreadDelete(methods::ThreadDelete {
                id: hidden.summary.id.clone(),
            }),
        )
        .await,
    );
    assert!(
        matches!(&outcome, ThreadDeleted::Kept { path, reason }
            if path == &hidden_path.to_string_lossy() && reason.contains("local changes")),
        "expected kept worktree, got {outcome:?}"
    );
    assert_eq!(
        fs::read_to_string(hidden_path.join("untracked.txt")).expect("read untracked file"),
        "keep me\n"
    );
    assert!(
        git(&repo, &["worktree", "list", "--porcelain"])
            .contains(hidden_path.to_string_lossy().as_ref())
    );
    assert!(
        git(&repo, &["branch", "--list", "hidden"])
            .trim()
            .contains("hidden")
    );
    server.shutdown().await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one restart sweep covers empty, nonempty, referenced, Git-known, and broken checkouts"
)]
async fn startup_sweep_removes_only_empty_orphan_directories() {
    let sandbox = Sandbox::new();
    let repo = sandbox.root().join("repo");
    init_repo(&repo);
    let (server, client) = sandbox.start().await;
    let referenced =
        thread(rpc_ok(&client, launch_worktree(&repo, "referenced", "Referenced")).await);
    let referenced_path = PathBuf::from(referenced.summary.cwd.clone());
    let dirty = thread(rpc_ok(&client, launch_worktree(&repo, "dirty", "Dirty")).await);
    let dirty_path = PathBuf::from(dirty.summary.cwd.clone());
    fs::write(dirty_path.join("scratch.txt"), "uncommitted\n").expect("dirty worktree");
    let outcome = deleted(
        rpc_ok(
            &client,
            Request::ThreadDelete(methods::ThreadDelete {
                id: dirty.summary.id.clone(),
            }),
        )
        .await,
    );
    assert!(
        matches!(&outcome, ThreadDeleted::Kept { .. }),
        "dirty worktree must be kept: {outcome:?}"
    );
    server.shutdown().await;

    fs::write(dirty_path.join(".git"), "gitdir: /nonexistent/worktree\n")
        .expect("break worktree git link");
    let root = referenced_path
        .parent()
        .expect("referenced worktree repository directory")
        .to_path_buf();
    let outside = sandbox.root().join("outside");
    fs::create_dir_all(outside.join("empty-target")).expect("outside dir");
    let linked_repository = sandbox.worktrees_root().join("linked-repo");
    std::os::unix::fs::symlink(&outside, &linked_repository).expect("symlink repository");
    let linked_worktree = root.join("linked-worktree");
    std::os::unix::fs::symlink(&outside, &linked_worktree).expect("symlink worktree");
    let empty_orphan = root.join("empty-orphan");
    fs::create_dir_all(&empty_orphan).expect("create empty orphan directory");
    let nonempty_orphan = root.join("nonempty-orphan");
    fs::create_dir_all(&nonempty_orphan).expect("create nonempty orphan directory");
    fs::write(nonempty_orphan.join("leftover.txt"), "stale\n").expect("write leftover file");
    let known = root.join("known");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "known",
            known.to_str().expect("UTF-8 known worktree"),
            "HEAD",
        ],
    );

    let (server, client) = sandbox.start().await;
    assert!(
        !empty_orphan.exists(),
        "empty orphan directory must be swept"
    );
    assert!(
        nonempty_orphan.join("leftover.txt").is_file(),
        "nonempty orphan directory must stay"
    );
    assert!(known.join(".git").exists(), "git-known worktree must stay");
    assert!(referenced_path.is_dir(), "referenced worktree must stay");
    assert!(
        dirty_path.join("scratch.txt").is_file(),
        "dirty checkout with a broken Git link must stay"
    );
    assert!(
        outside.join("empty-target").is_dir(),
        "sweep must not traverse repository symlinks"
    );
    assert!(
        fs::symlink_metadata(&linked_worktree)
            .is_ok_and(|metadata| metadata.file_type().is_symlink()),
        "sweep must not remove worktree symlinks"
    );
    let _ = client;
    server.shutdown().await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one fork workflow checks settings, transcript copy, and seeding in order"
)]
async fn fork_copies_settings_and_seeds_the_transcript() {
    let sandbox = Sandbox::new();
    let work = sandbox.root().join("work");
    fs::create_dir(&work).expect("create working directory");
    let (server, client) = sandbox.start().await;

    let source = thread(
        rpc_ok(
            &client,
            Request::ThreadLaunch(methods::ThreadLaunch {
                thread_id: None,
                turn_id: None,
                cwd: work.to_string_lossy().into_owned(),
                parent: None,
                title: Some("Source".to_owned()),
                worktree_branch: None,
                harness: Some("echo".to_owned()),
                settings: ThreadSettings::default(),
                prompt: None,
                attachments: Vec::new(),
            }),
        )
        .await,
    );
    let source_id = source.summary.id.clone();
    let settings = ThreadSettings {
        model: Some("deep".to_owned()),
        thinking: Some("low".to_owned()),
        options: BTreeMap::from([("speed".to_owned(), OptionValue::Select("fast".to_owned()))]),
    };
    let updated = thread(
        rpc_ok(
            &client,
            Request::ThreadUpdate(methods::ThreadUpdate {
                id: source_id.clone(),
                title: None,
                archived: None,
                unread: None,
                harness: Patch::Unchanged,
                settings: Some(settings.clone()),
            }),
        )
        .await,
    );
    assert_eq!(updated.summary.settings, settings);

    rpc_ok(
        &client,
        Request::ThreadSend(methods::ThreadSend {
            id: source_id.clone(),
            text: "hello".to_owned(),
            attachments: Vec::new(),
            turn_id: None,
        }),
    )
    .await;
    let outcome = wait_outcome(
        rpc_ok(
            &client,
            Request::ThreadWait(methods::ThreadWait {
                id: source_id.clone(),
                timeout_ms: Some(10_000),
            }),
        )
        .await,
    );
    assert!(
        matches!(&outcome, WaitOutcome::Completed { answer: Some(answer), .. } if answer == "echo: hello"),
        "source turn outcome: {outcome:?}"
    );

    let forked = thread(
        rpc_ok(
            &client,
            Request::ThreadFork(methods::ThreadFork {
                id: source_id.clone(),
                up_to_seq: None,
                title: Some("Fork".to_owned()),
                worktree_branch: None,
            }),
        )
        .await,
    );
    assert_ne!(forked.summary.id, source_id);
    assert_eq!(forked.summary.title, "Fork");
    assert_eq!(forked.summary.cwd, source.summary.cwd);
    assert_eq!(forked.summary.repo, source.summary.repo);
    assert_eq!(forked.summary.harness, source.summary.harness);
    assert_eq!(forked.summary.settings, settings, "a fork copies settings");

    let Response::Entries(viz_protocol::EntryPage { entries, .. }) = rpc_ok(
        &client,
        Request::ThreadEntries(methods::ThreadEntries {
            id: forked.summary.id.clone(),
            cursor: viz_protocol::EntryCursor::Latest,
            limit: Some(50),
        }),
    )
    .await
    else {
        panic!("expected entries response");
    };
    assert!(
        entries
            .iter()
            .any(|entry| matches!(&entry.data, viz_protocol::EntryData::Prompt { text, .. } if text == "hello"))
    );
    assert!(
        entries
            .iter()
            .any(|entry| matches!(&entry.data, viz_protocol::EntryData::Text { text } if text == "echo: hello"))
    );
    let Response::SearchHits { hits } = rpc_ok(
        &client,
        Request::Search(methods::Search {
            query: "hello".to_owned(),
            thread_id: Some(forked.summary.id.clone()),
            limit: Some(10),
        }),
    )
    .await
    else {
        panic!("expected search response");
    };
    assert!(
        hits.iter().any(|hit| hit.thread_id == forked.summary.id),
        "forked transcript must be indexed: {hits:?}"
    );

    rpc_ok(
        &client,
        Request::ThreadSend(methods::ThreadSend {
            id: forked.summary.id.clone(),
            text: "continue".to_owned(),
            attachments: Vec::new(),
            turn_id: None,
        }),
    )
    .await;
    let outcome = wait_outcome(
        rpc_ok(
            &client,
            Request::ThreadWait(methods::ThreadWait {
                id: forked.summary.id.clone(),
                timeout_ms: Some(10_000),
            }),
        )
        .await,
    );
    let WaitOutcome::Completed {
        answer: Some(answer),
        ..
    } = outcome
    else {
        panic!("expected completed fork turn, got {outcome:?}");
    };
    assert!(
        answer.contains("</context>")
            && answer.contains("user: hello")
            && answer.contains("assistant: echo: hello"),
        "fork must seed the source transcript: {answer}"
    );
    assert!(
        answer.ends_with("\n</context>\n\ncontinue") || answer.contains("</context>\n\ncontinue"),
        "fork prompt must follow the seed: {answer}"
    );

    let Response::Entries(viz_protocol::EntryPage { entries, .. }) = rpc_ok(
        &client,
        Request::ThreadEntries(methods::ThreadEntries {
            id: source_id.clone(),
            cursor: viz_protocol::EntryCursor::Latest,
            limit: Some(50),
        }),
    )
    .await
    else {
        panic!("expected source entries response");
    };
    let prompt_seq = entries
        .iter()
        .find(|entry| matches!(&entry.data, viz_protocol::EntryData::Prompt { text, .. } if text == "hello"))
        .expect("source prompt entry")
        .seq;
    let partial = thread(
        rpc_ok(
            &client,
            Request::ThreadFork(methods::ThreadFork {
                id: source_id,
                up_to_seq: Some(prompt_seq),
                title: None,
                worktree_branch: None,
            }),
        )
        .await,
    );
    assert_eq!(partial.summary.title, "Source");
    let Response::Entries(viz_protocol::EntryPage { entries, .. }) = rpc_ok(
        &client,
        Request::ThreadEntries(methods::ThreadEntries {
            id: partial.summary.id,
            cursor: viz_protocol::EntryCursor::Latest,
            limit: Some(50),
        }),
    )
    .await
    else {
        panic!("expected partial entries response");
    };
    assert_eq!(
        entries.len(),
        1,
        "only the entry through the cut may be copied: {entries:?}"
    );
    assert!(
        matches!(&entries[0].data, viz_protocol::EntryData::Prompt { text, .. } if text == "hello")
    );
    server.shutdown().await;
}

#[tokio::test]
async fn fork_with_worktree_branch_creates_an_isolated_worktree() {
    let sandbox = Sandbox::new();
    let repo = sandbox.root().join("repo");
    init_repo(&repo);
    let canonical_repo = fs::canonicalize(&repo).expect("canonical repo");
    let (server, client) = sandbox.start().await;
    let source = thread(rpc_ok(&client, launch(&repo, "Source")).await);
    assert_eq!(
        source.summary.repo,
        canonical_repo.to_string_lossy().into_owned()
    );
    let forked = thread(
        rpc_ok(
            &client,
            Request::ThreadFork(methods::ThreadFork {
                id: source.summary.id.clone(),
                up_to_seq: None,
                title: Some("Fork".to_owned()),
                worktree_branch: Some("fork/work".to_owned()),
            }),
        )
        .await,
    );
    let expected_path = PathBuf::from(&forked.summary.cwd);
    assert!(
        expected_path
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with("fork-work-")),
        "fork worktree path uses the sanitized branch plus hash: {}",
        expected_path.display()
    );
    assert_eq!(forked.summary.title, "Fork");
    assert_eq!(
        forked.summary.repo,
        canonical_repo.to_string_lossy().into_owned()
    );
    assert_eq!(
        forked.summary.cwd,
        expected_path.to_string_lossy().into_owned()
    );
    assert_eq!(
        forked.summary.worktree.as_deref(),
        Some(expected_path.to_string_lossy().as_ref())
    );
    assert!(expected_path.join("README.md").is_file());
    assert_eq!(
        git(&expected_path, &["branch", "--show-current"]).trim(),
        "fork/work"
    );
    assert_ne!(forked.summary.id, source.summary.id);
    server.shutdown().await;
}

#[tokio::test]
async fn moving_an_owned_worktree_thread_is_rejected() {
    let sandbox = Sandbox::new();
    let repo = sandbox.root().join("repo");
    init_repo(&repo);
    let (server, client) = sandbox.start().await;
    let owned = thread(rpc_ok(&client, launch_worktree(&repo, "owned", "Owned")).await);
    let worktree = PathBuf::from(owned.summary.cwd.clone());
    let outside = sandbox.root().join("outside");
    fs::create_dir(&outside).expect("create outside directory");
    let error = rpc_err(
        &client,
        Request::ThreadMove(methods::ThreadMove {
            id: owned.summary.id.clone(),
            cwd: outside.to_string_lossy().into_owned(),
        }),
    )
    .await;
    assert_eq!(error.code, ErrorCode::Conflict);
    let shown = thread(
        rpc_ok(
            &client,
            Request::ThreadGet(methods::ThreadGet {
                id: owned.summary.id.clone(),
            }),
        )
        .await,
    );
    assert_eq!(shown.summary.cwd, worktree.to_string_lossy());
    assert_eq!(
        shown.summary.worktree.as_deref(),
        Some(worktree.to_string_lossy().as_ref())
    );
    let outcome = deleted(
        rpc_ok(
            &client,
            Request::ThreadDelete(methods::ThreadDelete {
                id: owned.summary.id,
            }),
        )
        .await,
    );
    assert_eq!(
        outcome,
        ThreadDeleted::Removed {
            path: worktree.to_string_lossy().into_owned(),
        }
    );
    assert!(!worktree.exists());
    server.shutdown().await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    clippy::wildcard_enum_match_arm,
    reason = "one fork attachment workflow reads in order and extracts a prompt digest"
)]
async fn fork_copies_referenced_attachments_and_survives_source_delete() {
    let sandbox = Sandbox::new();
    let work = sandbox.root().join("work");
    fs::create_dir(&work).expect("create working directory");
    let (server, client) = sandbox.start().await;
    let source = thread(rpc_ok(&client, launch(&work, "Source")).await);
    let source_id = source.summary.id.clone();
    rpc_ok(
        &client,
        Request::ThreadSend(methods::ThreadSend {
            id: source_id.clone(),
            text: "see attached".to_owned(),
            attachments: vec![AttachmentInput {
                name: "note.txt".to_owned(),
                mime: "text/plain".to_owned(),
                data_base64: "aGk=".to_owned(),
            }],
            turn_id: None,
        }),
    )
    .await;
    let outcome = wait_outcome(
        rpc_ok(
            &client,
            Request::ThreadWait(methods::ThreadWait {
                id: source_id.clone(),
                timeout_ms: Some(10_000),
            }),
        )
        .await,
    );
    assert!(
        matches!(outcome, WaitOutcome::Completed { .. }),
        "{outcome:?}"
    );
    let Response::Entries(viz_protocol::EntryPage { entries, .. }) = rpc_ok(
        &client,
        Request::ThreadEntries(methods::ThreadEntries {
            id: source_id.clone(),
            cursor: viz_protocol::EntryCursor::Latest,
            limit: Some(50),
        }),
    )
    .await
    else {
        panic!("expected source entries response");
    };
    let digest = entries
        .iter()
        .find_map(|entry| match &entry.data {
            viz_protocol::EntryData::Prompt { attachments, .. } => attachments
                .first()
                .map(|attachment| attachment.digest.clone()),
            _ => None,
        })
        .expect("source prompt attachment digest");
    let forked = thread(
        rpc_ok(
            &client,
            Request::ThreadFork(methods::ThreadFork {
                id: source_id.clone(),
                up_to_seq: None,
                title: Some("Fork".to_owned()),
                worktree_branch: None,
            }),
        )
        .await,
    );
    rpc_ok(
        &client,
        Request::ThreadDelete(methods::ThreadDelete { id: source_id }),
    )
    .await;
    let Response::Entries(viz_protocol::EntryPage { entries, .. }) = rpc_ok(
        &client,
        Request::ThreadEntries(methods::ThreadEntries {
            id: forked.summary.id.clone(),
            cursor: viz_protocol::EntryCursor::Latest,
            limit: Some(50),
        }),
    )
    .await
    else {
        panic!("expected fork entries response");
    };
    assert!(
        entries.iter().any(|entry| matches!(
            &entry.data,
            viz_protocol::EntryData::Prompt { attachments, .. }
                if attachments.iter().any(|attachment| attachment.digest == digest)
        )),
        "fork prompt must keep its attachment reference: {entries:?}"
    );
    let Response::Attachment(data) = rpc_ok(
        &client,
        Request::AttachmentGet(methods::AttachmentGet {
            thread_id: forked.summary.id.clone(),
            digest,
        }),
    )
    .await
    else {
        panic!("expected attachment response");
    };
    assert_eq!(data.name, "note.txt");
    assert_eq!(data.mime, "text/plain");
    assert_eq!(data.data_base64, "aGk=");
    server.shutdown().await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one inherited worktree ownership workflow reads in order"
)]
async fn fork_and_child_inherit_managed_worktree_without_owning_cleanup() {
    let sandbox = Sandbox::new();
    let repo = sandbox.root().join("repo");
    init_repo(&repo);
    let (server, client) = sandbox.start().await;
    let owner = thread(rpc_ok(&client, launch_worktree(&repo, "shared", "Owner")).await);
    let worktree = PathBuf::from(owner.summary.cwd.clone());
    assert_eq!(
        owner.summary.worktree.as_deref(),
        Some(worktree.to_string_lossy().as_ref())
    );
    let forked = thread(
        rpc_ok(
            &client,
            Request::ThreadFork(methods::ThreadFork {
                id: owner.summary.id.clone(),
                up_to_seq: None,
                title: Some("Fork".to_owned()),
                worktree_branch: None,
            }),
        )
        .await,
    );
    assert_eq!(forked.summary.cwd, owner.summary.cwd);
    assert_eq!(forked.summary.worktree, None, "fork must not own checkout");
    let Response::Child(child) = rpc_ok(
        &client,
        Request::AgentSpawn(methods::AgentSpawn {
            parent_id: owner.summary.id.clone(),
            prompt: "inherit worktree".to_owned(),
            title: Some("Child".to_owned()),
            env: None,
            worktree: WorktreeMode::Inherit,
            harness: Some("echo".to_owned()),
            settings: ThreadSettings::default(),
            dedup_key: None,
        }),
    )
    .await
    else {
        panic!("expected child response");
    };
    let child_id = child.child.thread_id.clone();
    let child_detail = thread(
        rpc_ok(
            &client,
            Request::ThreadGet(methods::ThreadGet {
                id: child_id.clone(),
            }),
        )
        .await,
    );
    assert_eq!(child_detail.summary.cwd, owner.summary.cwd);
    assert_eq!(child_detail.summary.worktree, None);
    let outcome = wait_outcome(
        rpc_ok(
            &client,
            Request::ThreadWait(methods::ThreadWait {
                id: child_id.clone(),
                timeout_ms: Some(10_000),
            }),
        )
        .await,
    );
    assert!(
        matches!(outcome, WaitOutcome::Completed { .. }),
        "{outcome:?}"
    );

    let Response::ThreadDeleted(deleted) = rpc_ok(
        &client,
        Request::ThreadDelete(methods::ThreadDelete {
            id: owner.summary.id.clone(),
        }),
    )
    .await
    else {
        panic!("expected delete response");
    };
    assert!(
        matches!(&deleted, ThreadDeleted::Kept { path, .. } if path == &worktree.to_string_lossy()),
        "owner delete must keep referenced checkout: {deleted:?}"
    );
    assert!(worktree.join("README.md").is_file());
    let Response::ThreadDeleted(deleted) = rpc_ok(
        &client,
        Request::ThreadDelete(methods::ThreadDelete {
            id: forked.summary.id.clone(),
        }),
    )
    .await
    else {
        panic!("expected delete response");
    };
    assert!(
        matches!(deleted, ThreadDeleted::NoWorktree),
        "inherited fork does not own the checkout: {deleted:?}"
    );
    assert!(worktree.join("README.md").is_file());
    let Response::ThreadDeleted(deleted) = rpc_ok(
        &client,
        Request::ThreadDelete(methods::ThreadDelete { id: child_id }),
    )
    .await
    else {
        panic!("expected delete response");
    };
    assert!(
        matches!(deleted, ThreadDeleted::NoWorktree),
        "inherited reference must not clean the owner's checkout: {deleted:?}"
    );
    assert!(worktree.join("README.md").is_file());
    assert_eq!(
        git(&repo, &["branch", "--list", "shared"])
            .trim()
            .lines()
            .count(),
        1
    );
    server.shutdown().await;
}

#[tokio::test]
async fn launch_and_move_through_symlinks_persist_canonical_paths() {
    let sandbox = Sandbox::new();
    let repo = sandbox.root().join("repo");
    init_repo(&repo);
    let canonical_repo = fs::canonicalize(&repo).expect("canonical repo");
    let link = sandbox.root().join("repo-link");
    std::os::unix::fs::symlink(&repo, &link).expect("symlink repo");
    let target = sandbox.root().join("target");
    fs::create_dir(&target).expect("target dir");
    let canonical_target = fs::canonicalize(&target).expect("canonical target");
    let target_link = sandbox.root().join("target-link");
    std::os::unix::fs::symlink(&target, &target_link).expect("symlink target");
    let (server, client) = sandbox.start().await;
    let launched = thread(rpc_ok(&client, launch(&link, "Linked")).await);
    assert_eq!(
        launched.summary.cwd,
        canonical_repo.to_string_lossy().into_owned()
    );
    assert_eq!(
        launched.summary.repo,
        canonical_repo.to_string_lossy().into_owned()
    );
    let moved = thread(
        rpc_ok(
            &client,
            Request::ThreadMove(methods::ThreadMove {
                id: launched.summary.id,
                cwd: target_link.to_string_lossy().into_owned(),
            }),
        )
        .await,
    );
    assert_eq!(
        moved.summary.cwd,
        canonical_target.to_string_lossy().into_owned()
    );
    assert_eq!(
        moved.summary.repo,
        canonical_target.to_string_lossy().into_owned()
    );
    server.shutdown().await;
}

#[tokio::test]
async fn plain_launch_inherits_existing_managed_worktree_and_move_stays_rejected() {
    let sandbox = Sandbox::new();
    let repo = sandbox.root().join("repo");
    init_repo(&repo);
    let (server, client) = sandbox.start().await;
    let owner = thread(rpc_ok(&client, launch_worktree(&repo, "owner", "Owner")).await);
    let worktree = PathBuf::from(owner.summary.cwd.clone());
    let plain = thread(rpc_ok(&client, launch(&worktree, "Plain")).await);
    assert_eq!(plain.summary.cwd, worktree.to_string_lossy());
    assert_eq!(plain.summary.repo, owner.summary.repo);
    assert_eq!(
        plain.summary.worktree, None,
        "launching into a referenced worktree inherits it without claiming ownership"
    );
    let normal = thread(rpc_ok(&client, launch(&repo, "Normal")).await);
    let error = rpc_err(
        &client,
        Request::ThreadMove(methods::ThreadMove {
            id: normal.summary.id,
            cwd: worktree.to_string_lossy().into_owned(),
        }),
    )
    .await;
    assert_eq!(error.code, ErrorCode::Conflict);
    server.shutdown().await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one reopen, keep-dirty, clean, and remove workflow reads in order"
)]
async fn reopening_a_kept_dirty_worktree_adopts_ownership_until_cleaned() {
    let sandbox = Sandbox::new();
    let repo = sandbox.root().join("repo");
    init_repo(&repo);
    let (server, client) = sandbox.start().await;
    let owner = thread(rpc_ok(&client, launch_worktree(&repo, "kept", "Owner")).await);
    let worktree = PathBuf::from(owner.summary.cwd.clone());
    fs::write(worktree.join("scratch.txt"), "dirty\n").expect("dirty worktree");
    let outcome = deleted(
        rpc_ok(
            &client,
            Request::ThreadDelete(methods::ThreadDelete {
                id: owner.summary.id.clone(),
            }),
        )
        .await,
    );
    assert!(matches!(outcome, ThreadDeleted::Kept { .. }), "{outcome:?}");

    let reopened = thread(rpc_ok(&client, launch(&worktree, "Reopened")).await);
    assert_eq!(reopened.summary.cwd, worktree.to_string_lossy());
    assert_eq!(reopened.summary.repo, owner.summary.repo);
    assert_eq!(
        reopened.summary.worktree.as_deref(),
        Some(worktree.to_string_lossy().as_ref()),
        "an unowned managed worktree is adopted by a fresh launch"
    );
    let outcome = deleted(
        rpc_ok(
            &client,
            Request::ThreadDelete(methods::ThreadDelete {
                id: reopened.summary.id,
            }),
        )
        .await,
    );
    assert!(
        matches!(&outcome, ThreadDeleted::Kept { path, reason }
            if path == &worktree.to_string_lossy() && reason.contains("local changes")),
        "adopted dirty worktree is kept: {outcome:?}"
    );

    fs::remove_file(worktree.join("scratch.txt")).expect("clean worktree");
    let clean = thread(rpc_ok(&client, launch(&worktree, "Clean")).await);
    assert_eq!(
        clean.summary.worktree.as_deref(),
        Some(worktree.to_string_lossy().as_ref())
    );
    let outcome = deleted(
        rpc_ok(
            &client,
            Request::ThreadDelete(methods::ThreadDelete {
                id: clean.summary.id,
            }),
        )
        .await,
    );
    assert_eq!(
        outcome,
        ThreadDeleted::Removed {
            path: worktree.to_string_lossy().into_owned(),
        }
    );
    assert!(!worktree.exists());
    server.shutdown().await;
}

#[tokio::test]
async fn worktree_paths_disambiguate_same_basename_repos_and_long_branches() {
    let sandbox = Sandbox::new();
    let repo_a = sandbox.root().join("a/repo");
    let repo_b = sandbox.root().join("b/repo");
    init_repo(&repo_a);
    init_repo(&repo_b);
    let (server, client) = sandbox.start().await;

    let first = thread(rpc_ok(&client, launch_worktree(&repo_a, "same-branch", "Repo A")).await);
    let second = thread(rpc_ok(&client, launch_worktree(&repo_b, "same-branch", "Repo B")).await);
    assert_ne!(
        first.summary.cwd, second.summary.cwd,
        "repositories sharing a basename get distinct worktree roots"
    );
    assert!(PathBuf::from(&first.summary.cwd).is_dir());
    assert!(PathBuf::from(&second.summary.cwd).is_dir());

    let prefix = "x".repeat(60);
    let branch_a = format!("long-{prefix}-a");
    let branch_b = format!("long-{prefix}-b");
    let long_a = thread(rpc_ok(&client, launch_worktree(&repo_a, &branch_a, "Long A")).await);
    let long_b = thread(rpc_ok(&client, launch_worktree(&repo_a, &branch_b, "Long B")).await);
    assert_ne!(
        long_a.summary.cwd, long_b.summary.cwd,
        "long branch names sharing a slug prefix get distinct worktree paths"
    );
    assert_eq!(
        git(
            Path::new(&long_a.summary.cwd),
            &["branch", "--show-current"]
        )
        .trim(),
        branch_a
    );
    assert_eq!(
        git(
            Path::new(&long_b.summary.cwd),
            &["branch", "--show-current"]
        )
        .trim(),
        branch_b
    );
    server.shutdown().await;
}

#[tokio::test]
async fn concurrent_deletes_sharing_a_worktree_keep_owner_only_removal() {
    let sandbox = Sandbox::new();
    let repo = sandbox.root().join("repo");
    init_repo(&repo);
    let (server, client) = sandbox.start().await;
    let owner = thread(rpc_ok(&client, launch_worktree(&repo, "shared", "Owner")).await);
    let worktree = PathBuf::from(owner.summary.cwd.clone());
    let fork = thread(
        rpc_ok(
            &client,
            Request::ThreadFork(methods::ThreadFork {
                id: owner.summary.id.clone(),
                up_to_seq: None,
                title: Some("Fork".to_owned()),
                worktree_branch: None,
            }),
        )
        .await,
    );
    let owner_client = client.clone();
    let fork_client = client.clone();
    let (owner_result, fork_result) = tokio::join!(
        owner_client.call_raw(Request::ThreadDelete(methods::ThreadDelete {
            id: owner.summary.id,
        })),
        fork_client.call_raw(Request::ThreadDelete(methods::ThreadDelete {
            id: fork.summary.id,
        })),
    );
    let owner_outcome = deleted(owner_result.expect("owner delete response"));
    let fork_outcome = deleted(fork_result.expect("fork delete response"));
    assert_eq!(
        fork_outcome,
        ThreadDeleted::NoWorktree,
        "inherited fork never removes the owner's checkout"
    );
    if let ThreadDeleted::Kept { reason, .. } = &owner_outcome {
        assert!(
            reason.contains("another thread uses"),
            "owner only reports a shared reference, never a false git removal failure: {owner_outcome:?}"
        );
        assert!(worktree.exists(), "kept owner checkout remains intact");
    } else {
        assert!(
            matches!(owner_outcome, ThreadDeleted::Removed { .. }),
            "owner must either remove or keep its checkout: {owner_outcome:?}"
        );
        assert!(
            !worktree.exists(),
            "owner removed the unreferenced checkout"
        );
    }
    server.shutdown().await;
}
