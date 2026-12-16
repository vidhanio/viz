//! In-memory subscription usage service.
//!
//! One task owns the latest snapshot behind a `watch` channel and refreshes it
//! every five minutes or on manual request. Refreshes during a probe join that
//! batch; failures keep last-good windows as `Stale`.

use std::{
    collections::BTreeMap,
    ffi::OsString,
    path::PathBuf,
    process::Stdio,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use futures_util::{StreamExt as _, stream::FuturesUnordered};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout},
    sync::{broadcast, mpsc, watch},
    time::{Instant, MissedTickBehavior, interval_at, timeout},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use viz_acp::HarnessConfig;
use viz_config::ExposeSecret as _;
use viz_protocol::{Event, SubscriptionProvider, SubscriptionUsage, UsageStatus, UsageWindow};

mod parse;
pub use self::parse::UsageParser;
use self::parse::{
    ClaudeCredentials, CodexAccountReply, CodexResult, OpenCodeAuthEntry, parse_json, parse_value,
};

const REFRESH_INTERVAL: Duration = Duration::from_mins(5);
const REFRESH_CHANNEL: usize = 4;
const CLAUDE_TIMEOUT: Duration = Duration::from_secs(10);
const CODEX_TIMEOUT: Duration = Duration::from_secs(15);
const OPENCODE_TIMEOUT: Duration = Duration::from_secs(5);
const AGY_TIMEOUT: Duration = Duration::from_secs(30);
const CLAUDE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const OPENCODE_URL: &str = "https://opencode.ai/inference/go/v1/usage";
const CLAUDE_UA: &str = concat!("claude-cli/", env!("CARGO_PKG_VERSION"), " (external, cli)");
const CHECKING: &str = "usage has not been checked yet";

/// Outcome of one provider probe.
#[derive(Debug, Clone, PartialEq)]
pub enum ProbedUsage {
    Available {
        plan: Option<String>,
        windows: Vec<UsageWindow>,
    },
    Unsupported {
        reason: UnsupportedReason,
    },
}
/// Confirmed reason a provider has no subscription usage to show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnsupportedReason(&'static str);
impl UnsupportedReason {
    pub const API_KEY_LOGIN: Self = Self("API-key login has no ChatGPT rate limits");
    pub const CREDENTIALS_MISSING: Self = Self("credentials were not found");
    pub const MAC_KEYCHAIN: Self = Self("macOS Keychain credentials are not read");
    pub const NOT_SIGNED_IN: Self = Self("is not signed in");
    pub const SIGN_IN_REQUIRED: Self = Self("sign in with the CLI");
    pub const SUBSCRIPTION_MISSING: Self = Self("subscription is not active");

    /// Fixed user-facing explanation for this category.
    #[must_use]
    pub const fn message(self) -> &'static str {
        self.0
    }
}
/// Fixed probe failure category plus an optional numeric HTTP or RPC code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeDiagnostic {
    Fixed(&'static str),
    Http(u16),
    RateLimited(Option<Duration>),
    Rpc(Option<i64>),
}
impl ProbeDiagnostic {
    pub const CREDENTIALS_UNREADABLE: Self = Self::Fixed("credentials unreadable");
    pub const ENVIRONMENT_UNAVAILABLE: Self = Self::Fixed("probe environment unavailable");
    pub const INVALID_RESPONSE: Self = Self::Fixed("invalid response");
    pub const PROCESS_FAILED: Self = Self::Fixed("CLI failed");
    pub const REQUEST_FAILED: Self = Self::Fixed("request failed");
    pub const UNKNOWN_SHAPE: Self = Self::Fixed("unrecognized response");

    /// Fixed message; only numeric HTTP/RPC codes are included.
    #[must_use]
    pub fn message(self, provider: SubscriptionProvider) -> String {
        let name = provider.display_name();
        match self {
            Self::Fixed(kind) => format!("{name}: {kind}"),
            Self::Http(code) => format!("{name}: HTTP {code}"),
            Self::RateLimited(_) => format!("{name}: rate limited (HTTP 429)"),
            Self::Rpc(Some(code)) => format!("{name}: RPC {code}"),
            Self::Rpc(None) => format!("{name}: RPC error"),
        }
    }

    const fn retry_after(self) -> Option<Duration> {
        match self {
            Self::RateLimited(delay) => delay,
            Self::Fixed(_) | Self::Http(_) | Self::Rpc(_) => None,
        }
    }
}
const fn unsupported(reason: UnsupportedReason) -> ProbedUsage {
    ProbedUsage::Unsupported { reason }
}
#[derive(Deserialize)]
pub(super) struct RpcMessage {
    id: Option<u64>,
    result: Option<Value>,
    error: Option<RpcFailure>,
}
#[derive(Deserialize)]
struct RpcFailure {
    code: Option<i64>,
}
/// Applies one probe result to the previous entry, preserving last-good
/// windows as stale on failure.
#[must_use]
pub fn apply_probe(
    previous: Option<&SubscriptionUsage>,
    provider: SubscriptionProvider,
    result: Result<ProbedUsage, ProbeDiagnostic>,
) -> SubscriptionUsage {
    match result {
        Ok(ProbedUsage::Available { plan, windows }) => SubscriptionUsage {
            provider,
            plan,
            status: UsageStatus::Available,
            windows,
            checked_at: Some(now_ms()),
        },
        Ok(ProbedUsage::Unsupported { reason }) => SubscriptionUsage {
            provider,
            plan: None,
            status: UsageStatus::Unsupported {
                message: Some(format!("{}: {}", provider.display_name(), reason.message())),
            },
            windows: Vec::new(),
            checked_at: None,
        },
        Err(diagnostic) => {
            let message = diagnostic.message(provider);
            match previous.filter(|entry| !entry.windows.is_empty()) {
                Some(entry) => SubscriptionUsage {
                    status: UsageStatus::Stale { message },
                    ..entry.clone()
                },
                None => SubscriptionUsage {
                    provider,
                    plan: None,
                    status: UsageStatus::Unavailable { message },
                    windows: Vec::new(),
                    checked_at: None,
                },
            }
        }
    }
}

#[derive(Clone)]
struct ProbeEnv(BTreeMap<String, OsString>);
impl ProbeEnv {
    fn for_harness(harness: &HarnessConfig) -> Result<Self, ProbeDiagnostic> {
        let mut vars = viz_acp::INHERITED_ENV
            .iter()
            .filter_map(|name| std::env::var_os(name).map(|value| ((*name).to_owned(), value)))
            .collect::<BTreeMap<String, OsString>>();
        for (name, secret) in &harness.env {
            let value = secret
                .resolve()
                .map_err(|_error| ProbeDiagnostic::ENVIRONMENT_UNAVAILABLE)?;
            vars.insert(name.clone(), OsString::from(value.expose_secret()));
        }
        Ok(Self(vars))
    }

    fn path(&self, name: &str) -> Option<PathBuf> {
        self.0.get(name).map(PathBuf::from)
    }

    fn str(&self, name: &str) -> Option<&str> {
        self.0.get(name).and_then(|value| value.to_str())
    }

    fn apply(&self, cmd: &mut tokio::process::Command) {
        cmd.env_clear().envs(self.0.iter());
    }
}
#[derive(Clone)]
struct Probe {
    provider: SubscriptionProvider,
    env: Result<ProbeEnv, ProbeDiagnostic>,
}
impl Probe {
    async fn run(self) -> Result<ProbedUsage, ProbeDiagnostic> {
        let env = self.env?;
        match self.provider {
            SubscriptionProvider::Claude => Self::claude(&env).await,
            SubscriptionProvider::OpenAi => Self::codex(&env).await,
            SubscriptionProvider::OpenCode => Self::opencode(&env).await,
            SubscriptionProvider::Antigravity => Self::antigravity(&env).await,
        }
    }

    async fn claude(env: &ProbeEnv) -> Result<ProbedUsage, ProbeDiagnostic> {
        let dir = env
            .path("CLAUDE_CONFIG_DIR")
            .or_else(|| env.path("HOME").map(|home| home.join(".claude")));
        let token = match dir {
            None => None,
            Some(dir) => match tokio::fs::read_to_string(dir.join(".credentials.json")).await {
                Ok(text) => parse_json::<ClaudeCredentials>(&text)
                    .map_err(|_error| ProbeDiagnostic::CREDENTIALS_UNREADABLE)?
                    .token(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(_) => return Err(ProbeDiagnostic::CREDENTIALS_UNREADABLE),
            },
        };
        let Some(token) = token else {
            let reason = if cfg!(target_os = "macos") {
                UnsupportedReason::MAC_KEYCHAIN
            } else {
                UnsupportedReason::CREDENTIALS_MISSING
            };
            return Ok(unsupported(reason));
        };
        let headers = [
            ("anthropic-beta", "oauth-2025-04-20"),
            ("user-agent", CLAUDE_UA),
        ];
        let response = http_get(CLAUDE_URL, &token, &headers, CLAUDE_TIMEOUT).await?;
        status_check(&response)?;
        UsageParser::new(SubscriptionProvider::Claude).parse(&body_text(response).await?)
    }

    async fn codex(env: &ProbeEnv) -> Result<ProbedUsage, ProbeDiagnostic> {
        timeout(CODEX_TIMEOUT, async {
            CodexAppServer::start(env)?.query().await
        })
        .await
        .map_err(|_error| ProbeDiagnostic::PROCESS_FAILED)?
    }

    async fn opencode(env: &ProbeEnv) -> Result<ProbedUsage, ProbeDiagnostic> {
        let key = env
            .str("OPENCODE_API_KEY")
            .map(str::trim)
            .filter(|key| !key.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                env.path("XDG_DATA_HOME")
                    .or_else(|| env.path("HOME").map(|home| home.join(".local/share")))
                    .and_then(|dir| std::fs::read_to_string(dir.join("opencode/auth.json")).ok())
                    .and_then(|text| parse_json::<BTreeMap<String, OpenCodeAuthEntry>>(&text).ok())
                    .and_then(|auth| auth.get("opencode-go").and_then(|entry| entry.key.clone()))
            });
        let Some(key) = key
            .map(|key| key.trim().to_owned())
            .filter(|key| !key.is_empty())
        else {
            return Ok(unsupported(UnsupportedReason::CREDENTIALS_MISSING));
        };
        let response = http_get(OPENCODE_URL, &key, &[], OPENCODE_TIMEOUT).await?;
        if response.status() == reqwest::StatusCode::FORBIDDEN {
            return Ok(unsupported(UnsupportedReason::SUBSCRIPTION_MISSING));
        }
        status_check(&response)?;
        UsageParser::new(SubscriptionProvider::OpenCode).parse(&body_text(response).await?)
    }

    async fn antigravity(env: &ProbeEnv) -> Result<ProbedUsage, ProbeDiagnostic> {
        let (child, _group) = spawn_probe(
            "agy",
            &["usage", "--json"],
            env,
            Stdio::null(),
            Stdio::piped(),
        )?;
        let output = timeout(AGY_TIMEOUT, child.wait_with_output())
            .await
            .map_err(|_error| ProbeDiagnostic::PROCESS_FAILED)?
            .map_err(|_error| ProbeDiagnostic::PROCESS_FAILED)?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let combined = format!("{stderr}\n{stdout}").to_ascii_lowercase();
        if ["sign in", "login", "authenticated"]
            .iter()
            .any(|n| combined.contains(n))
        {
            return Ok(unsupported(UnsupportedReason::SIGN_IN_REQUIRED));
        }
        if !output.status.success() {
            return Err(ProbeDiagnostic::PROCESS_FAILED);
        }
        UsageParser::new(SubscriptionProvider::Antigravity).parse(&stdout)
    }
}
struct CodexAppServer {
    _group: ProcessGroup,
    _child: Child,
    stdin: ChildStdin,
    stdout: Lines<BufReader<ChildStdout>>,
    next_id: u64,
}
impl CodexAppServer {
    fn start(env: &ProbeEnv) -> Result<Self, ProbeDiagnostic> {
        let (mut child, group) = spawn_probe(
            "codex",
            &["app-server", "--listen", "stdio://"],
            env,
            Stdio::piped(),
            Stdio::null(),
        )?;
        let stdin = child.stdin.take().ok_or(ProbeDiagnostic::PROCESS_FAILED)?;
        let stdout = child.stdout.take().ok_or(ProbeDiagnostic::PROCESS_FAILED)?;
        Ok(Self {
            _group: group,
            _child: child,
            stdin,
            stdout: BufReader::new(stdout).lines(),
            next_id: 1,
        })
    }

    async fn query(mut self) -> Result<ProbedUsage, ProbeDiagnostic> {
        self.request(
            "initialize",
            json!({"clientInfo": {"name": "viz", "version": env!("CARGO_PKG_VERSION")}}),
        )
        .await?;
        self.send(&json!({"jsonrpc": "2.0", "method": "initialized"}))
            .await?;
        let account = parse_value::<CodexAccountReply>(
            self.request("account/read", UsageParser::codex_account_params())
                .await?,
        )?;
        let Some(account) = account.account else {
            return Ok(unsupported(UnsupportedReason::NOT_SIGNED_IN));
        };
        if matches!(account.kind.as_deref(), Some("apiKey" | "api_key")) {
            return Ok(unsupported(UnsupportedReason::API_KEY_LOGIN));
        }
        let limits = self.request("account/rateLimits/read", Value::Null).await?;
        parse_value::<CodexResult>(limits)?.into_probed()
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value, ProbeDiagnostic> {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await?;
        loop {
            let line = self
                .stdout
                .next_line()
                .await
                .map_err(|_error| ProbeDiagnostic::INVALID_RESPONSE)?
                .ok_or(ProbeDiagnostic::INVALID_RESPONSE)?;
            let Ok(message) = serde_json::from_str::<RpcMessage>(&line) else {
                continue;
            };
            if message.id != Some(id) {
                continue;
            }
            if let Some(error) = message.error {
                return Err(ProbeDiagnostic::Rpc(error.code));
            }
            return message.result.ok_or(ProbeDiagnostic::UNKNOWN_SHAPE);
        }
    }

    async fn send(&mut self, message: &Value) -> Result<(), ProbeDiagnostic> {
        let mut bytes =
            serde_json::to_vec(message).map_err(|_error| ProbeDiagnostic::INVALID_RESPONSE)?;
        bytes.push(b'\n');
        self.stdin
            .write_all(&bytes)
            .await
            .map_err(|_error| ProbeDiagnostic::INVALID_RESPONSE)?;
        self.stdin
            .flush()
            .await
            .map_err(|_error| ProbeDiagnostic::INVALID_RESPONSE)
    }
}
fn spawn_probe(
    program: &str,
    args: &[&str],
    env: &ProbeEnv,
    stdin: Stdio,
    stderr: Stdio,
) -> Result<(Child, ProcessGroup), ProbeDiagnostic> {
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(stderr)
        .kill_on_drop(true);
    env.apply(&mut cmd);
    cmd.process_group(0);
    let child = cmd
        .spawn()
        .map_err(|_error| ProbeDiagnostic::PROCESS_FAILED)?;
    let group = ProcessGroup::new(&child);
    Ok((child, group))
}
struct ProcessGroup(Option<rustix::process::Pid>);
impl ProcessGroup {
    fn new(child: &Child) -> Self {
        Self(
            child
                .id()
                .and_then(|id| i32::try_from(id).ok())
                .and_then(rustix::process::Pid::from_raw),
        )
    }
}
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        if let Some(group) = self.0.take()
            && let Err(error) =
                rustix::process::kill_process_group(group, rustix::process::Signal::KILL)
        {
            tracing::trace!(%error, "usage probe process group was already gone");
        }
    }
}

/// In-memory subscription usage service handle.
#[derive(Debug, Clone)]
pub struct Subscriptions {
    snapshots: watch::Receiver<Vec<SubscriptionUsage>>,
    refresh: mpsc::Sender<()>,
}
/// Failure from a subscription usage service call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SubscriptionsError {
    /// The service task is no longer running.
    #[error("subscription usage service stopped")]
    Closed,
}
impl Subscriptions {
    /// Starts the service task for providers configured by `harnesses`.
    #[must_use]
    pub fn spawn(
        harnesses: &BTreeMap<String, HarnessConfig>,
        workspace: broadcast::Sender<Event>,
        cancel: CancellationToken,
        tasks: &TaskTracker,
    ) -> Self {
        let (service, snapshots) = Service::new(harnesses, workspace);
        let (refresh, refreshes) = mpsc::channel(REFRESH_CHANNEL);
        tasks.spawn(service.run(refreshes, cancel));
        Self { snapshots, refresh }
    }

    /// Latest in-memory usage snapshot.
    #[must_use]
    pub fn snapshot(&self) -> Vec<SubscriptionUsage> {
        self.snapshots.borrow().clone()
    }

    /// Forces a fresh probe of enabled providers and returns the result.
    ///
    /// # Errors
    /// Returns [`SubscriptionsError::Closed`] when the service task stopped.
    pub async fn refresh(&self) -> Result<Vec<SubscriptionUsage>, SubscriptionsError> {
        let mut snapshots = self.snapshots.clone();
        self.refresh
            .send(())
            .await
            .map_err(|_error| SubscriptionsError::Closed)?;
        snapshots
            .changed()
            .await
            .map_err(|_error| SubscriptionsError::Closed)?;
        Ok(snapshots.borrow().clone())
    }
}
struct Service {
    providers: Vec<Probe>,
    snapshot: Vec<SubscriptionUsage>,
    watch: watch::Sender<Vec<SubscriptionUsage>>,
    workspace: broadcast::Sender<Event>,
    retry_at: BTreeMap<SubscriptionProvider, Instant>,
}
impl Service {
    fn new(
        harnesses: &BTreeMap<String, HarnessConfig>,
        workspace: broadcast::Sender<Event>,
    ) -> (Self, watch::Receiver<Vec<SubscriptionUsage>>) {
        let providers: Vec<Probe> = SubscriptionProvider::ALL
            .into_iter()
            .filter_map(|provider| {
                let harness = harnesses
                    .iter()
                    .find(|(id, _)| provider_for_harness(provider, id))
                    .map(|(_, config)| config)?;
                Some(Probe {
                    provider,
                    env: ProbeEnv::for_harness(harness),
                })
            })
            .collect();
        let snapshot = providers
            .iter()
            .map(|probe| SubscriptionUsage {
                provider: probe.provider,
                plan: None,
                status: UsageStatus::Unavailable {
                    message: CHECKING.to_owned(),
                },
                windows: Vec::new(),
                checked_at: None,
            })
            .collect::<Vec<_>>();
        let (watch, snapshots) = watch::channel(snapshot.clone());
        (
            Self {
                providers,
                snapshot,
                watch,
                workspace,
                retry_at: BTreeMap::new(),
            },
            snapshots,
        )
    }

    async fn run(mut self, mut refresh_rx: mpsc::Receiver<()>, cancel: CancellationToken) {
        let mut timer = interval_at(Instant::now(), REFRESH_INTERVAL);
        timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            let mut refreshed = false;
            tokio::select! {
                () = cancel.cancelled() => break,
                _ = timer.tick() => {}
                request = refresh_rx.recv() => {
                    if request.is_none() { break; }
                    refreshed = true;
                }
            }
            while refresh_rx.try_recv().is_ok() {
                refreshed = true;
            }
            let now = Instant::now();
            let mut probes = FuturesUnordered::new();
            for probe in self
                .providers
                .iter()
                .filter(|probe| {
                    self.retry_at
                        .get(&probe.provider)
                        .is_none_or(|until| now >= *until)
                })
                .cloned()
            {
                let provider = probe.provider;
                probes.push(async move { (provider, probe.run().await) });
            }
            let ran = !probes.is_empty();
            tokio::select! {
                () = cancel.cancelled() => return,
                () = async {
                    while let Some((provider, result)) = probes.next().await {
                        self.apply_result(provider, result);
                    }
                } => {}
            }
            while refresh_rx.try_recv().is_ok() {}
            if !ran && !refreshed {
                continue;
            }
            let snapshot = self.snapshot.clone();
            self.watch.send_replace(snapshot.clone());
            let event = Event::SubscriptionsChanged {
                subscriptions: snapshot,
            };
            if self.workspace.send(event).is_err() {
                tracing::trace!("subscription usage event dropped: no subscribers");
            }
        }
    }

    fn apply_result(
        &mut self,
        provider: SubscriptionProvider,
        result: Result<ProbedUsage, ProbeDiagnostic>,
    ) {
        let retry = result.as_ref().err().and_then(|diag| diag.retry_after());
        let previous = self
            .snapshot
            .iter()
            .find(|entry| entry.provider == provider);
        let updated = apply_probe(previous, provider, result);
        if let Some(delay) = retry
            && let Some(deadline) = Instant::now().checked_add(delay)
        {
            self.retry_at.insert(provider, deadline);
        }
        if let Some(entry) = self
            .snapshot
            .iter_mut()
            .find(|entry| entry.provider == provider)
        {
            *entry = updated;
        }
    }
}
fn provider_for_harness(provider: SubscriptionProvider, harness: &str) -> bool {
    match provider {
        SubscriptionProvider::Claude => matches!(harness, "claude" | "anthropic"),
        SubscriptionProvider::OpenAi => matches!(harness, "codex" | "openai"),
        SubscriptionProvider::OpenCode => {
            matches!(harness, "opencode" | "dsh" | "omp" | "oh-my-pi" | "pi")
        }
        SubscriptionProvider::Antigravity => matches!(harness, "agy" | "antigravity"),
    }
}
async fn http_get(
    url: &str,
    token: &str,
    headers: &[(&str, &str)],
    timeout: Duration,
) -> Result<reqwest::Response, ProbeDiagnostic> {
    let client = reqwest::Client::builder()
        .timeout(timeout)
        .build()
        .map_err(|_error| ProbeDiagnostic::REQUEST_FAILED)?;
    let mut request = client.get(url).bearer_auth(token);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    request
        .send()
        .await
        .map_err(|_error| ProbeDiagnostic::REQUEST_FAILED)
}
fn status_check(response: &reqwest::Response) -> Result<(), ProbeDiagnostic> {
    let status = response.status();
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return Err(ProbeDiagnostic::RateLimited(retry_after(response)));
    }
    if !status.is_success() {
        return Err(ProbeDiagnostic::Http(status.as_u16()));
    }
    Ok(())
}
async fn body_text(response: reqwest::Response) -> Result<String, ProbeDiagnostic> {
    response
        .text()
        .await
        .map_err(|_error| ProbeDiagnostic::INVALID_RESPONSE)
}
fn retry_after(response: &reqwest::Response) -> Option<Duration> {
    response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(Duration::from_secs)
}
fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_millis()).ok())
        .unwrap_or(0)
}
