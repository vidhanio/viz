//! In-memory subscription usage service.
//!
//! One task owns the latest snapshot behind a `watch` channel and refreshes it
//! every five minutes or on manual request. Refreshes during a probe join that
//! batch; failures keep last-good windows as `Stale`.

use std::{
    collections::BTreeMap,
    ffi::OsString,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use futures_util::{StreamExt as _, stream::FuturesUnordered};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout},
    sync::{broadcast, mpsc, oneshot, watch},
    time::{Instant, MissedTickBehavior, interval_at, timeout},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use viz_acp::HarnessConfig;
use viz_config::ExposeSecret as _;
use viz_protocol::{Event, SubscriptionProvider, SubscriptionUsage, UsageStatus, UsageWindow};

mod parse;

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
        message: &'static str,
    },
}

/// Fixed probe failure category plus an optional numeric HTTP or RPC code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Diagnostic {
    Fixed(&'static str),
    Http(u16),
    RateLimited(Option<Duration>),
    Rpc(Option<i64>),
}

impl Diagnostic {
    fn message(self, provider: SubscriptionProvider) -> String {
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

#[derive(Deserialize)]
pub struct RpcMessage {
    id: Option<u64>,
    result: Option<Value>,
    error: Option<RpcFailure>,
}

#[derive(Deserialize)]
struct RpcFailure {
    code: Option<i64>,
}

type ProbeEnv = BTreeMap<String, OsString>;

fn harness_env(harness: &HarnessConfig) -> Result<ProbeEnv, Diagnostic> {
    let mut vars = viz_acp::INHERITED_ENV
        .iter()
        .filter_map(|name| std::env::var_os(name).map(|value| ((*name).to_owned(), value)))
        .collect::<ProbeEnv>();
    for (name, secret) in &harness.env {
        let value = secret
            .resolve()
            .map_err(|_error| Diagnostic::Fixed("probe environment unavailable"))?;
        vars.insert(name.clone(), OsString::from(value.expose_secret()));
    }
    Ok(vars)
}

fn env_path(env: &ProbeEnv, name: &str) -> Option<PathBuf> {
    env.get(name).map(PathBuf::from)
}

fn env_str<'a>(env: &'a ProbeEnv, name: &str) -> Option<&'a str> {
    env.get(name).and_then(|value| value.to_str())
}

fn is_executable(path: &Path) -> bool {
    std::fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

fn resolve_program(env: &ProbeEnv, program: &str) -> PathBuf {
    if program.contains('/') {
        return PathBuf::from(program);
    }
    env.get("PATH")
        .cloned()
        .or_else(|| std::env::var_os("PATH"))
        .and_then(|path| {
            std::env::split_paths(&path)
                .map(|dir| dir.join(program))
                .find(|candidate| is_executable(candidate))
        })
        .unwrap_or_else(|| PathBuf::from(program))
}

#[derive(Clone)]
struct Probe {
    provider: SubscriptionProvider,
    env: Result<ProbeEnv, Diagnostic>,
}

impl Probe {
    async fn run(self) -> Result<ProbedUsage, Diagnostic> {
        let env = self.env?;
        match self.provider {
            SubscriptionProvider::Claude => Self::claude(&env).await,
            SubscriptionProvider::OpenAi => Self::codex(&env).await,
            SubscriptionProvider::OpenCode => Self::opencode(&env).await,
            SubscriptionProvider::Antigravity => Self::antigravity(&env).await,
        }
    }

    async fn claude(env: &ProbeEnv) -> Result<ProbedUsage, Diagnostic> {
        let path = env_path(env, "CLAUDE_CONFIG_DIR")
            .or_else(|| env_path(env, "HOME").map(|home| home.join(".claude")))
            .map(|dir| dir.join(".credentials.json"));
        let token = match path {
            None => None,
            Some(path) => match read_optional(&path).await? {
                Some(text) => parse::claude_token(&text)?,
                None => None,
            },
        };
        let Some(token) = token else {
            return Ok(ProbedUsage::Unsupported {
                message: if cfg!(target_os = "macos") {
                    "macOS Keychain credentials are not read"
                } else {
                    "credentials were not found"
                },
            });
        };
        let response = http_get(
            env_str(env, "VIZ_CLAUDE_USAGE_URL").unwrap_or(CLAUDE_URL),
            &token,
            &[
                ("anthropic-beta", "oauth-2025-04-20"),
                ("user-agent", CLAUDE_UA),
            ],
            CLAUDE_TIMEOUT,
        )
        .await?;
        let body = response_text(response).await?;
        parse::claude(&body)
    }

    async fn codex(env: &ProbeEnv) -> Result<ProbedUsage, Diagnostic> {
        timeout(CODEX_TIMEOUT, async {
            CodexAppServer::start(env)?.query().await
        })
        .await
        .map_err(|_error| Diagnostic::Fixed("CLI failed"))?
    }

    async fn opencode(env: &ProbeEnv) -> Result<ProbedUsage, Diagnostic> {
        let key = if let Some(key) = env_str(env, "OPENCODE_API_KEY")
            .map(str::trim)
            .filter(|key| !key.is_empty())
        {
            Some(key.to_owned())
        } else {
            let path = env_path(env, "XDG_DATA_HOME")
                .or_else(|| env_path(env, "HOME").map(|home| home.join(".local/share")))
                .map(|dir| dir.join("opencode/auth.json"));
            match path {
                None => None,
                Some(path) => match read_optional(&path).await? {
                    Some(text) => parse::opencode_key(&text)?,
                    None => None,
                },
            }
        };
        let Some(key) = key else {
            return Ok(ProbedUsage::Unsupported {
                message: "credentials were not found",
            });
        };
        let response = http_get(
            env_str(env, "VIZ_OPENCODE_USAGE_URL").unwrap_or(OPENCODE_URL),
            &key,
            &[],
            OPENCODE_TIMEOUT,
        )
        .await?;
        if response.status() == reqwest::StatusCode::FORBIDDEN {
            return Ok(ProbedUsage::Unsupported {
                message: "subscription is not active",
            });
        }
        let body = response_text(response).await?;
        parse::opencode(&body)
    }

    async fn antigravity(env: &ProbeEnv) -> Result<ProbedUsage, Diagnostic> {
        let (child, mut group) = spawn_probe(
            "agy",
            &["usage", "--json"],
            env,
            Stdio::null(),
            Stdio::piped(),
        )?;
        let output = timeout(AGY_TIMEOUT, child.wait_with_output())
            .await
            .map_err(|_error| Diagnostic::Fixed("CLI failed"))?
            .map_err(|_error| Diagnostic::Fixed("CLI failed"))?;
        group.disarm();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let parsed = parse::antigravity(&stdout);
        if matches!(parsed, Ok(ProbedUsage::Unsupported { .. })) {
            return parsed;
        }
        if !output.status.success() {
            return Err(Diagnostic::Fixed("CLI failed"));
        }
        parsed
    }
}

async fn read_optional(path: &Path) -> Result<Option<String>, Diagnostic> {
    match tokio::fs::read_to_string(path).await {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(Diagnostic::Fixed("credentials unreadable")),
    }
}

async fn response_text(response: reqwest::Response) -> Result<String, Diagnostic> {
    status_check(&response)?;
    response
        .text()
        .await
        .map_err(|_error| Diagnostic::Fixed("invalid response"))
}

struct CodexAppServer {
    _child: Child,
    group: ProcessGroup,
    stdin: ChildStdin,
    stdout: Lines<BufReader<ChildStdout>>,
    next_id: u64,
}

impl CodexAppServer {
    fn start(env: &ProbeEnv) -> Result<Self, Diagnostic> {
        let (mut child, group) = spawn_probe(
            "codex",
            &["app-server", "--listen", "stdio://"],
            env,
            Stdio::piped(),
            Stdio::null(),
        )?;
        let stdin = child.stdin.take().ok_or(Diagnostic::Fixed("CLI failed"))?;
        let stdout = child.stdout.take().ok_or(Diagnostic::Fixed("CLI failed"))?;
        Ok(Self {
            _child: child,
            group,
            stdin,
            stdout: BufReader::new(stdout).lines(),
            next_id: 1,
        })
    }

    async fn query(mut self) -> Result<ProbedUsage, Diagnostic> {
        let _: Value = self
            .request(
                "initialize",
                json!({"clientInfo": {"name": "viz", "version": env!("CARGO_PKG_VERSION")}}),
            )
            .await?;
        self.send(&json!({"jsonrpc": "2.0", "method": "initialized"}))
            .await?;
        let reply: parse::CodexAccountReply = self.request("account/read", json!({})).await?;
        match reply.account {
            parse::CodexAccountField::Missing => Err(Diagnostic::Fixed("unrecognized response")),
            parse::CodexAccountField::Null => Ok(ProbedUsage::Unsupported {
                message: "is not signed in",
            }),
            parse::CodexAccountField::Account(account) => match account.kind.as_deref() {
                None => Err(Diagnostic::Fixed("unrecognized response")),
                Some("apiKey" | "api_key") => Ok(ProbedUsage::Unsupported {
                    message: "API-key login has no ChatGPT rate limits",
                }),
                Some(_) => {
                    let limits: parse::CodexResult =
                        self.request("account/rateLimits/read", Value::Null).await?;
                    limits.into_probed()
                }
            },
        }
    }

    async fn request<T: serde::de::DeserializeOwned>(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<T, Diagnostic> {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await?;
        loop {
            let line = self
                .stdout
                .next_line()
                .await
                .map_err(|_error| Diagnostic::Fixed("invalid response"))?
                .ok_or(Diagnostic::Fixed("invalid response"))?;
            let Ok(message) = serde_json::from_str::<RpcMessage>(&line) else {
                continue;
            };
            if message.id != Some(id) {
                continue;
            }
            if let Some(error) = message.error {
                return Err(Diagnostic::Rpc(error.code));
            }
            let result = message
                .result
                .ok_or(Diagnostic::Fixed("unrecognized response"))?;
            return serde_json::from_value(result)
                .map_err(|_error| Diagnostic::Fixed("unrecognized response"));
        }
    }

    async fn send(&mut self, message: &Value) -> Result<(), Diagnostic> {
        let mut line = serde_json::to_string(message)
            .map_err(|_error| Diagnostic::Fixed("invalid response"))?;
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|_error| Diagnostic::Fixed("invalid response"))?;
        self.stdin
            .flush()
            .await
            .map_err(|_error| Diagnostic::Fixed("invalid response"))
    }
}

impl Drop for CodexAppServer {
    fn drop(&mut self) {
        self.group.kill();
    }
}

fn spawn_probe(
    program: &str,
    args: &[&str],
    env: &ProbeEnv,
    stdin: Stdio,
    stderr: Stdio,
) -> Result<(Child, ProcessGroup), Diagnostic> {
    let mut cmd = tokio::process::Command::new(resolve_program(env, program));
    cmd.args(args)
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(stderr)
        .kill_on_drop(true)
        .env_clear()
        .envs(env.iter())
        .process_group(0);
    let child = cmd
        .spawn()
        .map_err(|_error| Diagnostic::Fixed("CLI failed"))?;
    let group = ProcessGroup(
        child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .and_then(rustix::process::Pid::from_raw),
    );
    Ok((child, group))
}

struct ProcessGroup(Option<rustix::process::Pid>);

impl ProcessGroup {
    /// Disarm after the child is reaped so its recycled PID/group cannot be
    /// signalled.
    const fn disarm(&mut self) {
        self.0 = None;
    }

    fn kill(&mut self) {
        if let Some(group) = self.0.take()
            && let Err(error) =
                rustix::process::kill_process_group(group, rustix::process::Signal::KILL)
        {
            tracing::trace!(%error, "usage probe process group was already gone");
        }
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        self.kill();
    }
}

/// In-memory subscription usage service handle.
#[derive(Debug, Clone)]
pub struct Subscriptions {
    snapshots: watch::Receiver<Vec<SubscriptionUsage>>,
    refresh: mpsc::Sender<oneshot::Sender<Vec<SubscriptionUsage>>>,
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
        let (reply, response) = oneshot::channel();
        self.refresh
            .send(reply)
            .await
            .map_err(|_error| SubscriptionsError::Closed)?;
        response.await.map_err(|_error| SubscriptionsError::Closed)
    }
}

struct Provider {
    probe: Probe,
    usage: SubscriptionUsage,
    retry_at: Option<Instant>,
}

struct Service {
    providers: Vec<Provider>,
    watch: watch::Sender<Vec<SubscriptionUsage>>,
    workspace: broadcast::Sender<Event>,
}

impl Service {
    fn new(
        harnesses: &BTreeMap<String, HarnessConfig>,
        workspace: broadcast::Sender<Event>,
    ) -> (Self, watch::Receiver<Vec<SubscriptionUsage>>) {
        let providers = SubscriptionProvider::ALL
            .into_iter()
            .filter_map(|provider| {
                let harness = harnesses
                    .iter()
                    .find(|(id, _)| provider_for_harness(provider, id))
                    .map(|(_, config)| config)?;
                Some(Provider {
                    probe: Probe {
                        provider,
                        env: harness_env(harness),
                    },
                    usage: SubscriptionUsage {
                        provider,
                        plan: None,
                        status: UsageStatus::Unavailable {
                            message: CHECKING.to_owned(),
                        },
                        windows: Vec::new(),
                        checked_at: None,
                    },
                    retry_at: None,
                })
            })
            .collect::<Vec<_>>();
        let snapshot = providers.iter().map(|entry| entry.usage.clone()).collect();
        let (watch, snapshots) = watch::channel(snapshot);
        (
            Self {
                providers,
                watch,
                workspace,
            },
            snapshots,
        )
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one service loop owns timer ticks, refresh coalescing, probes, and acknowledgements"
    )]
    async fn run(
        mut self,
        mut refreshes: mpsc::Receiver<oneshot::Sender<Vec<SubscriptionUsage>>>,
        cancel: CancellationToken,
    ) {
        let mut timer = interval_at(Instant::now(), REFRESH_INTERVAL);
        timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let _initial = timer.tick().await;
        let mut initial = true;
        loop {
            let mut replies = Vec::new();
            let mut requested = if initial {
                initial = false;
                false
            } else {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => break,
                    _ = timer.tick() => false,
                    reply = refreshes.recv() => match reply {
                        Some(reply) => {
                            replies.push(reply);
                            true
                        }
                        None => break,
                    },
                }
            };
            while let Ok(reply) = refreshes.try_recv() {
                replies.push(reply);
            }
            requested |= !replies.is_empty();
            let now = Instant::now();
            let due = self
                .providers
                .iter()
                .filter(|entry| entry.retry_at.is_none_or(|until| now >= until))
                .map(|entry| entry.probe.clone())
                .collect::<Vec<_>>();
            if due.is_empty() {
                if requested {
                    self.publish();
                }
                self.acknowledge(replies);
                continue;
            }
            let mut pending = FuturesUnordered::new();
            for probe in due {
                let provider = probe.provider;
                pending.push(async move { (provider, probe.run().await) });
            }
            tokio::select! {
                () = cancel.cancelled() => return,
                () = async {
                    while let Some((provider, result)) = pending.next().await {
                        self.apply_result(provider, result);
                    }
                } => {}
            }
            while let Ok(reply) = refreshes.try_recv() {
                replies.push(reply);
            }
            self.publish();
            self.acknowledge(replies);
        }
    }

    fn snapshot(&self) -> Vec<SubscriptionUsage> {
        self.providers
            .iter()
            .map(|entry| entry.usage.clone())
            .collect()
    }

    fn publish(&self) {
        let snapshot = self.snapshot();
        self.watch.send_replace(snapshot.clone());
        if self
            .workspace
            .send(Event::SubscriptionsChanged {
                subscriptions: snapshot,
            })
            .is_err()
        {
            tracing::trace!("subscription usage event dropped: no subscribers");
        }
    }

    fn acknowledge(&self, replies: Vec<oneshot::Sender<Vec<SubscriptionUsage>>>) {
        let snapshot = self.snapshot();
        for reply in replies {
            let _sent = reply.send(snapshot.clone());
        }
    }

    fn apply_result(
        &mut self,
        provider: SubscriptionProvider,
        result: Result<ProbedUsage, Diagnostic>,
    ) {
        let Some(entry) = self
            .providers
            .iter_mut()
            .find(|entry| entry.probe.provider == provider)
        else {
            return;
        };
        entry.retry_at = result
            .as_ref()
            .err()
            .and_then(|diagnostic| diagnostic.retry_after())
            .and_then(|delay| Instant::now().checked_add(delay));
        entry.usage = match result {
            Ok(ProbedUsage::Available { plan, windows }) => SubscriptionUsage {
                provider,
                plan,
                status: UsageStatus::Available,
                windows,
                checked_at: Some(now_ms()),
            },
            Ok(ProbedUsage::Unsupported { message }) => SubscriptionUsage {
                provider,
                plan: None,
                status: UsageStatus::Unsupported {
                    message: Some(format!("{}: {message}", provider.display_name())),
                },
                windows: Vec::new(),
                checked_at: None,
            },
            Err(diagnostic) => {
                let message = diagnostic.message(provider);
                if entry.usage.windows.is_empty() {
                    SubscriptionUsage {
                        provider,
                        plan: None,
                        status: UsageStatus::Unavailable { message },
                        windows: Vec::new(),
                        checked_at: None,
                    }
                } else {
                    SubscriptionUsage {
                        status: UsageStatus::Stale { message },
                        ..entry.usage.clone()
                    }
                }
            }
        };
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
) -> Result<reqwest::Response, Diagnostic> {
    let mut request = reqwest::Client::builder()
        .timeout(timeout)
        .build()
        .map_err(|_error| Diagnostic::Fixed("request failed"))?
        .get(url)
        .bearer_auth(token);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    request
        .send()
        .await
        .map_err(|_error| Diagnostic::Fixed("request failed"))
}

fn status_check(response: &reqwest::Response) -> Result<(), Diagnostic> {
    let status = response.status();
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        let retry = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<u64>().ok())
            .map(Duration::from_secs);
        return Err(Diagnostic::RateLimited(retry));
    }
    if status.is_success() {
        Ok(())
    } else if status.is_client_error() {
        Err(Diagnostic::Http(status.as_u16()))
    } else {
        Err(Diagnostic::Fixed("request failed"))
    }
}

fn now_ms() -> i64 {
    i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(i64::MAX)
}
