#![allow(
    dead_code,
    clippy::panic,
    clippy::wildcard_enum_match_arm,
    reason = "shared black-box test helpers extract expected wire variants"
)]

use std::{
    collections::BTreeMap,
    fs,
    future::Future,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use tempfile::TempDir;
use viz_protocol::{
    AttachmentInput, Entry, EntryCursor, EntryData, Request, Response, RpcError, ThreadDetail,
    ThreadId, TurnId, WaitOutcome,
};
use viz_rpc::Client;
use viz_server::Server;

pub const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../viz/tests/fixtures/echo_acp.py"
);

pub struct Daemon {
    pub dir: TempDir,
    pub root: PathBuf,
    pub config: PathBuf,
    pub socket: PathBuf,
    pub state: PathBuf,
}

impl Daemon {
    /// Coverage instrumentation environment inherited by spawned harnesses;
    /// empty outside coverage runs.
    pub fn coverage_env() -> Vec<(String, String)> {
        std::env::vars_os()
            .filter_map(|(name, value)| {
                let name = name.into_string().ok()?;
                let value = value.into_string().ok()?;
                (name == "LLVM_PROFILE_FILE" || name.starts_with("CARGO_LLVM_COV"))
                    .then_some((name, value))
            })
            .collect()
    }

    pub fn new(extra: &str) -> Self {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path().to_path_buf();
        let socket = root.join("run/rpc.sock");
        let state = root.join("state");
        let config = root.join("config.toml");
        let daemon = Self {
            dir,
            root,
            config,
            socket,
            state,
        };
        daemon.write_config(extra);
        daemon
    }

    pub fn write_config(&self, extra: &str) {
        let text = format!(
            "[server]\nenvironment = \"test\"\nsocket = {:?}\nstate_dir = {:?}\n{extra}\n",
            self.socket.to_str().expect("socket UTF-8"),
            self.state.to_str().expect("state UTF-8"),
        );
        fs::write(&self.config, text).expect("write config");
    }

    pub async fn start(&self) -> (Server, Client) {
        let server = self.start_server().await;
        let client = self.connect().await;
        (server, client)
    }

    pub async fn start_server(&self) -> Server {
        Server::start(Some(&self.config))
            .await
            .expect("start server")
    }

    pub async fn connect(&self) -> Client {
        Client::connect_unix(&self.socket)
            .await
            .expect("connect client")
    }
}

pub fn echo_harness(env: &str) -> String {
    let mut args = Daemon::coverage_env()
        .into_iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>();
    args.push("python3".to_owned());
    args.push(FIXTURE.to_owned());
    let args = args
        .iter()
        .map(|arg| serde_json::to_string(arg).expect("harness arg string"))
        .collect::<Vec<_>>()
        .join(", ");
    format!("[server.harnesses.echo]\ncommand = \"env\"\nargs = [{args}]\n{env}")
}

pub fn secret_file(path: &Path, value: &str) -> PathBuf {
    fs::write(path, value).expect("write secret fixture");
    path.to_path_buf()
}

pub fn secret_entry(name: &str, path: &Path) -> String {
    format!(
        "{name} = {{ file = {} }}",
        serde_json::to_string(path.to_str().expect("path UTF-8")).expect("json")
    )
}

pub fn harness_env(entries: &[(&str, &Path)]) -> String {
    let mut out = String::new();
    for (name, path) in entries {
        out.push_str(&secret_entry(name, path));
        out.push('\n');
    }
    out
}

pub async fn rpc_ok(client: &Client, request: Request) -> Response {
    let label = format!("{request:?}");
    client
        .call(request)
        .await
        .unwrap_or_else(|error| panic!("RPC failed for {label}: {error:?}"))
}

pub async fn rpc_err(client: &Client, request: Request) -> RpcError {
    let label = format!("{request:?}");
    match client.call(request).await {
        Ok(response) => panic!("RPC unexpectedly succeeded for {label}: {response:?}"),
        Err(viz_rpc::Error::Rpc(error)) => error,
        Err(error) => panic!("unexpected transport error for {label}: {error:?}"),
    }
}

pub fn launch_request(cwd: &Path, prompt: Option<&str>) -> Request {
    Request::ThreadLaunch {
        cwd: cwd.to_string_lossy().into_owned(),
        parent: None,
        thread_id: None,
        turn_id: None,
        title: Some("Test thread".to_owned()),
        worktree_branch: None,
        harness: Some("echo".to_owned()),
        model: None,
        options: BTreeMap::new(),
        permissions: None,
        prompt: prompt.map(str::to_owned),
        attachments: Vec::new(),
    }
}

pub async fn thread_detail(client: &Client, id: &ThreadId) -> ThreadDetail {
    match rpc_ok(client, Request::ThreadGet { id: id.clone() }).await {
        Response::Thread(detail) => *detail,
        other => panic!("expected thread detail: {other:?}"),
    }
}

pub async fn launch(client: &Client, cwd: &Path) -> ThreadId {
    let response = rpc_ok(client, launch_request(cwd, None)).await;
    let Response::Thread(detail) = response else {
        panic!("expected thread detail, got {response:?}");
    };
    detail.summary.id
}

pub async fn send_turn(
    client: &Client,
    id: &ThreadId,
    text: &str,
    attachments: Vec<AttachmentInput>,
) -> viz_protocol::TurnSummary {
    let response = rpc_ok(
        client,
        Request::ThreadSend {
            id: id.clone(),
            text: text.to_owned(),
            attachments,
        },
    )
    .await;
    let Response::Turn(turn) = response else {
        panic!("expected turn, got {response:?}");
    };
    turn
}

pub async fn send(client: &Client, id: &ThreadId, text: &str) -> TurnId {
    send_turn(client, id, text, Vec::new()).await.id
}

pub async fn send_with(
    client: &Client,
    id: &ThreadId,
    text: &str,
    attachments: Vec<AttachmentInput>,
) -> TurnId {
    send_turn(client, id, text, attachments).await.id
}

pub async fn wait_turn(
    client: &Client,
    id: &ThreadId,
    turn_id: &TurnId,
    timeout_ms: u64,
) -> WaitOutcome {
    let response = rpc_ok(
        client,
        Request::ThreadWaitTurn {
            id: id.clone(),
            turn_id: turn_id.clone(),
            timeout_ms: Some(timeout_ms),
        },
    )
    .await;
    let Response::Wait { outcome } = response else {
        panic!("expected wait, got {response:?}");
    };
    outcome
}

pub async fn wait_thread(client: &Client, id: &ThreadId, timeout_ms: u64) -> WaitOutcome {
    let response = rpc_ok(
        client,
        Request::ThreadWait {
            id: id.clone(),
            timeout_ms: Some(timeout_ms),
        },
    )
    .await;
    let Response::Wait { outcome } = response else {
        panic!("expected wait, got {response:?}");
    };
    outcome
}

pub fn completed_answer_from(outcome: WaitOutcome) -> String {
    match outcome {
        WaitOutcome::Completed {
            status: viz_protocol::TurnOutcome::Completed,
            answer,
            error: None,
        } => answer.expect("answer"),
        other => panic!("expected completed turn, got {other:?}"),
    }
}

pub async fn completed_answer(client: &Client, id: &ThreadId, text: &str) -> String {
    let turn = send(client, id, text).await;
    completed_answer_from(wait_turn(client, id, &turn, 20_000).await)
}

pub async fn entries(client: &Client, id: &ThreadId) -> Vec<Entry> {
    let response = rpc_ok(
        client,
        Request::ThreadEntries {
            id: id.clone(),
            cursor: EntryCursor::Latest,
            limit: Some(200),
        },
    )
    .await;
    let Response::Entries { entries, .. } = response else {
        panic!("expected entries, got {response:?}");
    };
    entries
}

pub async fn prompt_present(client: &Client, id: &ThreadId, text: &str) -> bool {
    entries(client, id).await.iter().any(
        |entry| matches!(&entry.data, EntryData::Prompt { text: prompt, .. } if prompt == text),
    )
}

pub async fn wait_for_file(path: &Path, timeout: Duration) {
    let deadline = tokio::time::Instant::now() + timeout;
    while !path.exists() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "file did not appear: {}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

pub async fn wait_until<F, Fut>(timeout: Duration, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if check().await {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "condition did not become true"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

pub fn git(home: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(home)
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
        .args(args)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

pub fn init_home_repo(home: &Path) {
    let status = Command::new("git")
        .arg("init")
        .args(["--quiet", "--initial-branch=main"])
        .arg(home)
        .status()
        .expect("git init");
    assert!(status.success());
    git(home, &["config", "user.name", "Test"]);
    git(home, &["config", "user.email", "test@example.com"]);
}
