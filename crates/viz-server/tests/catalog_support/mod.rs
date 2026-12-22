#![allow(
    dead_code,
    clippy::panic,
    clippy::wildcard_enum_match_arm,
    reason = "shared black-box catalog fixtures and helpers"
)]

//! Shared fixtures and helpers for the split catalog integration tests.

use std::{
    fs,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    time::Duration,
};

use viz_protocol::{Event, HarnessInfo, Request, Response, ThreadDetail, ThreadSettings, methods};
use viz_rpc::Client;
use viz_server::Server;
use viz_testkit::{HarnessConfig, NamedHarness, SandboxDir, mock_acp_binary};

use crate::common::{harness_env, rpc_ok};

#[derive(Debug, Clone, Copy)]
pub struct Timing {
    pub harness_wait_ms: u64,
    pub probe_settle_ms: u64,
}

pub const FAST: Timing = Timing {
    harness_wait_ms: 1_000,
    probe_settle_ms: 20,
};

#[expect(
    clippy::partial_pub_fields,
    reason = "split integration tests read the sandbox paths while the guard stays private"
)]
pub struct Fixture {
    _dir: SandboxDir,
    pub root: PathBuf,
    pub config: PathBuf,
    pub socket: PathBuf,
    pub state: PathBuf,
}

impl Fixture {
    pub fn new() -> Self {
        let dir = SandboxDir::ephemeral().expect("create sandbox");
        let root = dir.path().to_path_buf();
        let config = root.join("config.toml");
        let socket = root.join("run/rpc.sock");
        let state = root.join("state");
        Self {
            _dir: dir,
            root,
            config,
            socket,
            state,
        }
    }

    pub fn secret(&self, name: &str, value: &str) -> PathBuf {
        let path = self.root.join(name);
        fs::write(&path, value).expect("write secret fixture");
        path
    }

    pub fn env_block(harness: &str, vars: &[(&str, &Path)]) -> String {
        format!("[server.harnesses.{harness}.env]\n{}", harness_env(vars))
    }

    pub fn configure(&self, harnesses: &[NamedHarness], env_blocks: &str, timing: Timing) {
        let mut text = format!(
            "[server]\nenvironment = \"test\"\nsocket = {:?}\nstate_dir = {:?}\n\
             harness_wait_ms = {}\nprobe_settle_ms = {}\n",
            self.socket.to_string_lossy(),
            self.state.to_string_lossy(),
            timing.harness_wait_ms,
            timing.probe_settle_ms,
        );
        for harness in harnesses {
            text.push_str(&harness.to_toml().expect("serialize harness"));
        }
        text.push_str(env_blocks);
        fs::write(&self.config, text).expect("write config");
    }

    /// Writes a shell wrapper around the mock ACP binary that records each
    /// spawn and can hold re-probes on a gate file.
    #[expect(
        clippy::too_many_arguments,
        reason = "the fixture script wires its spawn log, gate, release, and failure files"
    )]
    pub fn gated_script_harness(
        &self,
        id: &str,
        name: &str,
        spawn_log: &Path,
        gate: &Path,
        release: &Path,
        down: &Path,
    ) -> NamedHarness {
        let script = self.root.join(format!("{id}.sh"));
        let quote = |path: &Path| format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"));
        let body = format!(
            "#!/bin/sh\nprintf 'x\\n' >> {spawn}\n\
             if [ -e {gate} ]; then\n  while [ ! -e {release} ]; do sleep 0.01; done\nfi\n\
             if [ -e {down} ]; then\n  printf 'simulated failure\\n' >&2\n  exit 7\nfi\n\
             exec {mock} \"$@\"\n",
            spawn = quote(spawn_log),
            gate = quote(gate),
            release = quote(release),
            down = quote(down),
            mock = quote(&mock_acp_binary()),
        );
        fs::write(&script, body).expect("write harness script");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod script");
        NamedHarness::new(
            id,
            HarnessConfig::new(script.to_string_lossy().into_owned()).with_name(name),
        )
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

    pub async fn start(&self) -> (Server, Client) {
        let server = self.start_server().await;
        let client = self.connect().await;
        (server, client)
    }
}

pub async fn workspace_snapshot(client: &Client) -> viz_protocol::WorkspaceSnapshot {
    match rpc_ok(
        client,
        Request::WorkspaceSnapshot(methods::WorkspaceSnapshot),
    )
    .await
    {
        Response::WorkspaceSnapshot(snapshot) => snapshot,
        other => panic!("expected snapshot, got {other:?}"),
    }
}

pub fn find_harness<'a>(harnesses: &'a [HarnessInfo], id: &str) -> &'a HarnessInfo {
    harnesses
        .iter()
        .find(|harness| harness.id == id)
        .unwrap_or_else(|| panic!("harness {id} missing: {harnesses:?}"))
}

pub async fn wait_for_harness(
    client: &Client,
    id: &str,
    mut done: impl FnMut(&HarnessInfo) -> bool,
) -> HarnessInfo {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let snapshot = workspace_snapshot(client).await;
        let harness = find_harness(&snapshot.harnesses, id);
        if done(harness) {
            return harness.clone();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "harness {id} did not reach the expected state: {harness:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

pub fn launch_request(
    cwd: &Path,
    harness: Option<&str>,
    settings: ThreadSettings,
    prompt: Option<&str>,
    worktree_branch: Option<&str>,
) -> methods::ThreadLaunch {
    methods::ThreadLaunch {
        cwd: cwd.to_string_lossy().into_owned(),
        parent: None,
        thread_id: None,
        turn_id: None,
        title: Some("Catalog test".to_owned()),
        worktree_branch: worktree_branch.map(str::to_owned),
        harness: harness.map(str::to_owned),
        settings,
        prompt: prompt.map(str::to_owned),
        attachments: Vec::new(),
    }
}

pub async fn launch_ok(client: &Client, params: methods::ThreadLaunch) -> ThreadDetail {
    match rpc_ok(client, Request::ThreadLaunch(params)).await {
        Response::Thread(detail) => *detail,
        other => panic!("expected thread detail, got {other:?}"),
    }
}

pub fn assert_worktrees_empty(fixture: &Fixture) {
    let dir = fixture.state.join("worktrees");
    let entries = fs::read_dir(&dir).map_or(0, Iterator::count);
    assert_eq!(entries, 0, "no managed worktree should be created");
}

pub fn assert_no_prompt_logged(path: &Path) {
    let logged = fs::read_to_string(path).is_ok_and(|text| !text.trim().is_empty());
    assert!(
        !logged,
        "a live prompt reached the harness at {}",
        path.display()
    );
}

pub fn assert_reaped(pid: u32) {
    let raw = i32::try_from(pid).expect("pid fits i32");
    let pid = rustix::process::Pid::from_raw(raw).expect("nonzero pid");
    let result = rustix::process::test_kill_process(pid);
    assert!(
        matches!(result, Err(rustix::io::Errno::SRCH)),
        "process {raw} was not reaped: {result:?}"
    );
}

pub fn model_log_lines(path: &Path) -> Vec<String> {
    fs::read_to_string(path).map_or_else(
        |_| Vec::new(),
        |text| {
            text.lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_owned)
                .collect()
        },
    )
}

pub async fn wait_for_log_line(path: &Path, expected_len: usize) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while model_log_lines(path).len() < expected_len {
        assert!(
            tokio::time::Instant::now() < deadline,
            "log {} did not reach {expected_len} lines",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

pub async fn next_harnesses_changed(
    events: &mut tokio::sync::broadcast::Receiver<Event>,
    timeout: Duration,
) -> Vec<HarnessInfo> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let event = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("harnesses event before timeout")
            .expect("event stream open");
        if let Event::HarnessesChanged { harnesses } = event {
            return harnesses;
        }
    }
}
