#![allow(
    dead_code,
    clippy::panic,
    clippy::wildcard_enum_match_arm,
    reason = "shared black-box test helpers extract expected wire variants"
)]

use std::{
    fs,
    future::Future,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use viz_protocol::{
    AttachmentInput, Entry, EntryCursor, EntryData, Method, Request, Response, RpcError,
    SendOutcome, ThreadDetail, ThreadId, TurnId, WaitOutcome, methods,
};
use viz_rpc::Client;
use viz_server::Server;
use viz_testkit::{SandboxConfig, SandboxDir};

pub struct Daemon {
    pub dir: SandboxDir,
    pub root: PathBuf,
    pub config: PathBuf,
    pub socket: PathBuf,
    pub state: PathBuf,
    pub idle_timeout_secs: Option<u64>,
    pub max_idle_harnesses: Option<usize>,
}

impl Daemon {
    pub fn new(extra: &str) -> Self {
        Self::new_with_limits(extra, None, None)
    }

    pub fn new_with_limits(
        extra: &str,
        idle_timeout_secs: Option<u64>,
        max_idle_harnesses: Option<usize>,
    ) -> Self {
        let dir = SandboxDir::ephemeral().expect("temp dir");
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
            idle_timeout_secs,
            max_idle_harnesses,
        };
        daemon.write_config(extra);
        daemon
    }

    pub fn write_config(&self, extra: &str) {
        let mut builder = SandboxConfig::builder("test", &self.dir)
            .socket(&self.socket)
            .state_dir(&self.state)
            .cwd(self.root.join("work"))
            .boot_grace_ms(1_000)
            .harness_wait_ms(2_000)
            .probe_settle_ms(20);
        if let Some(secs) = self.idle_timeout_secs {
            builder = builder.idle_timeout_secs(secs);
        }
        if let Some(max) = self.max_idle_harnesses {
            builder = builder.max_idle_harnesses(max);
        }
        builder
            .extra_toml(extra)
            .build()
            .write(&self.config)
            .expect("write config");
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
        let socket = viz_rpc::SocketPath::new(self.socket.clone()).expect("socket path");
        Client::connect(&viz_rpc::Endpoint::Unix(socket))
            .await
            .expect("connect client")
    }
}

pub fn echo_harness(env: &str) -> String {
    let mut text = viz_testkit::mock_acp_harness("echo", "Echo fixture", &[])
        .to_toml()
        .expect("serialize echo harness");
    text.push_str(env);
    text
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

/// Sends one typed RPC and panics on any failure.
pub async fn call<M: Method + std::fmt::Debug>(client: &Client, params: M) -> M::Output {
    let label = format!("{params:?}");
    client
        .call(params)
        .await
        .unwrap_or_else(|error| panic!("RPC failed for {label}: {error:?}"))
}

pub async fn rpc_ok(client: &Client, request: Request) -> Response {
    let label = format!("{request:?}");
    client
        .call_raw(request)
        .await
        .unwrap_or_else(|error| panic!("RPC failed for {label}: {error:?}"))
}

pub async fn rpc_err(client: &Client, request: Request) -> RpcError {
    let label = format!("{request:?}");
    match client.call_raw(request).await {
        Ok(response) => panic!("RPC unexpectedly succeeded for {label}: {response:?}"),
        Err(viz_rpc::Error::Rpc(error)) => error,
        Err(error) => panic!("unexpected transport error for {label}: {error:?}"),
    }
}

pub fn launch_params(cwd: &Path, prompt: Option<&str>) -> methods::ThreadLaunch {
    methods::ThreadLaunch {
        cwd: cwd.to_string_lossy().into_owned(),
        parent: None,
        thread_id: None,
        turn_id: None,
        title: Some("Test thread".to_owned()),
        worktree_branch: None,
        harness: Some("echo".to_owned()),
        settings: viz_protocol::ThreadSettings::default(),
        prompt: prompt.map(str::to_owned),
        attachments: Vec::new(),
    }
}

pub fn launch_request(cwd: &Path, prompt: Option<&str>) -> Request {
    launch_params(cwd, prompt).into()
}

pub async fn thread_detail(client: &Client, id: &ThreadId) -> ThreadDetail {
    call(client, methods::ThreadGet { id: id.clone() }).await
}

pub async fn launch(client: &Client, cwd: &Path) -> ThreadId {
    call(client, launch_params(cwd, None)).await.summary.id
}

pub async fn send_turn(
    client: &Client,
    id: &ThreadId,
    text: &str,
    attachments: Vec<AttachmentInput>,
) -> viz_protocol::TurnSummary {
    let outcome = call(
        client,
        methods::ThreadSend {
            id: id.clone(),
            text: text.to_owned(),
            attachments,
            turn_id: None,
        },
    )
    .await;
    match outcome {
        SendOutcome::Started(turn) => turn,
        SendOutcome::Steering { turn_id } => {
            panic!("expected started turn for {text:?}, got steering {turn_id}")
        }
    }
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
    call(
        client,
        methods::ThreadWaitTurn {
            id: id.clone(),
            turn_id: turn_id.clone(),
            timeout_ms: Some(timeout_ms),
        },
    )
    .await
}

pub async fn wait_thread(client: &Client, id: &ThreadId, timeout_ms: u64) -> WaitOutcome {
    call(
        client,
        methods::ThreadWait {
            id: id.clone(),
            timeout_ms: Some(timeout_ms),
        },
    )
    .await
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
    call(
        client,
        methods::ThreadEntries {
            id: id.clone(),
            cursor: EntryCursor::Latest,
            limit: Some(200),
        },
    )
    .await
    .entries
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
