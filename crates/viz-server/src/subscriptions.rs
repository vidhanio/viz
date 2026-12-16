//! In-memory subscription usage service.
//!
//! One task owns the latest usage snapshot per configured provider. It probes
//! every five minutes, on an explicit [`Subscriptions::refresh`], and accepts
//! sparse pushes from live harness events. Failures keep the last good windows
//! stamped as [`UsageStatus::Stale`]. No state is persisted.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    process::Stdio,
    str::FromStr as _,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use futures_util::{FutureExt as _, StreamExt as _, future::BoxFuture};
use serde_json::{Map, Value, json};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, Lines},
    process::{Child, ChildStdin, ChildStdout},
    sync::{broadcast, mpsc, oneshot},
    time::{MissedTickBehavior, interval_at, timeout},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use viz_protocol::{
    Event, SubscriptionProvider, SubscriptionUsage, UsageStatus, UsageWindow, UsageWindowKind,
};

const REFRESH_INTERVAL: Duration = Duration::from_mins(5);
const CLAUDE_TIMEOUT: Duration = Duration::from_secs(10);
const CODEX_TIMEOUT: Duration = Duration::from_secs(15);
const OPENCODE_TIMEOUT: Duration = Duration::from_secs(5);
const AGY_TIMEOUT: Duration = Duration::from_secs(30);
const CLAUDE_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const OPENCODE_USAGE_URL: &str = "https://opencode.ai/inference/go/v1/usage";
const CLAUDE_USER_AGENT: &str =
    concat!("claude-cli/", env!("CARGO_PKG_VERSION"), " (external, cli)");
const CHECKING_MESSAGE: &str = "usage has not been checked yet";

/// Outcome of one provider probe or pushed harness update.
#[derive(Debug, Clone, PartialEq)]
pub enum ProbedUsage {
    /// Usage windows were obtained.
    Available {
        /// Plan name reported by the provider, when known.
        plan: Option<String>,
        /// Normalized windows.
        windows: Vec<UsageWindow>,
    },
    /// The provider has no usable subscription (signed out, key-only, etc.).
    Unsupported {
        /// Optional explanation shown to the user.
        message: Option<String>,
    },
}

fn unsupported(message: impl Into<String>) -> ProbedUsage {
    ProbedUsage::Unsupported {
        message: Some(message.into()),
    }
}

/// Parser for the documented JSON payloads of each subscription provider.
#[derive(Debug, Clone, Copy)]
pub struct UsageParser(SubscriptionProvider);

impl UsageParser {
    /// Creates a parser for `provider`.
    #[must_use]
    pub const fn new(provider: SubscriptionProvider) -> Self {
        Self(provider)
    }

    /// Parses a provider response into normalized usage windows.
    ///
    /// # Errors
    /// Returns an error when the payload is not JSON or contains no
    /// recognizable provider data. Unknown fields are ignored so vendor shape
    /// drift keeps the last good values instead of failing hard.
    pub fn parse(self, body: &str) -> Result<ProbedUsage, String> {
        match self.0 {
            SubscriptionProvider::Claude => Self::claude(body),
            SubscriptionProvider::OpenAi => Self::codex(body),
            SubscriptionProvider::OpenCode => Self::opencode(body),
            SubscriptionProvider::Antigravity => Self::antigravity(body),
        }
    }

    fn claude(body: &str) -> Result<ProbedUsage, String> {
        let value = parse_json(body)?;
        let root = Fields::new(&value, "Claude usage response")?;
        let limits = root.object("rate_limits");
        let limit = |key: &str| {
            limits
                .and_then(|limits| limits.get(key))
                .or_else(|| root.get(key))
        };
        let mut windows = Vec::new();
        for (key, kind, label, mins) in [
            ("five_hour", UsageWindowKind::Session, "5h", Some(300)),
            ("seven_day", UsageWindowKind::Weekly, "weekly", Some(10_080)),
            (
                "seven_day_opus",
                UsageWindowKind::Weekly,
                "Opus weekly",
                Some(10_080),
            ),
            (
                "seven_day_sonnet",
                UsageWindowKind::Weekly,
                "Sonnet weekly",
                Some(10_080),
            ),
        ] {
            if let Some(value) = limit(key) {
                windows.extend(claude_window(value, kind, label, mins));
            }
        }
        let scoped = limit("model_scoped").and_then(Value::as_array);
        if let Some(scoped) = scoped {
            windows.extend(scoped.iter().filter_map(claude_model_window));
        }
        windows.extend(
            root.get("extra_usage")
                .and_then(|value| claude_monthly(value, "monthly spend"))
                .or_else(|| {
                    root.get("spend")
                        .and_then(|value| claude_monthly(value, "monthly spend"))
                }),
        );
        if windows.is_empty() {
            return Err("Claude usage response contained no recognized windows".to_owned());
        }
        Ok(ProbedUsage::Available {
            plan: root.text_owned(&["plan", "plan_type", "planType"]),
            windows,
        })
    }

    fn codex(body: &str) -> Result<ProbedUsage, String> {
        Self::codex_value(&parse_json(body)?)
    }

    fn codex_value(value: &Value) -> Result<ProbedUsage, String> {
        let value = value.get("result").unwrap_or(value);
        let root = Fields::new(value, "Codex rate-limit response")?;
        let bucket = root
            .object("rateLimitsByLimitId")
            .and_then(|limits| limits.object("codex"))
            .or_else(|| root.object("rateLimits"))
            .or_else(|| root.object("rate_limits"));
        let bucket = match bucket {
            Some(bucket) => bucket,
            None if root.get("primary").is_some() || root.get("secondary").is_some() => root,
            None => return Ok(unsupported("Codex reported no ChatGPT rate limits")),
        };
        let plan = bucket.text_owned(&["planType", "plan_type"]);
        let free_or_go = matches!(plan.as_deref(), Some("free" | "go"));
        let mut windows = Vec::new();
        for (key, slot) in [("primary", Slot::Primary), ("secondary", Slot::Secondary)] {
            if let Some(value) = bucket.get(key) {
                windows.extend(codex_window(value, slot, free_or_go));
            }
        }
        if let Some(value) = bucket
            .get("individualLimit")
            .or_else(|| bucket.get("individual_limit"))
        {
            windows.extend(codex_individual(value));
        }
        Ok(finish(windows, plan))
    }

    fn opencode(body: &str) -> Result<ProbedUsage, String> {
        let value = parse_json(body)?;
        let root = Fields::new(&value, "OpenCode usage response")?;
        let usage = root.object("usage").unwrap_or(root);
        let mut windows = Vec::new();
        for (key, kind, label, mins) in [
            ("rolling", UsageWindowKind::Session, "5h", Some(300)),
            ("weekly", UsageWindowKind::Weekly, "weekly", Some(10_080)),
            ("monthly", UsageWindowKind::Monthly, "monthly", None),
        ] {
            let Some(fields) = usage.object(key) else {
                continue;
            };
            let limited = fields.text(&["status"]) == Some("rate-limited")
                || fields.get("limited").and_then(Value::as_bool) == Some(true);
            let used = if limited {
                Some(100.0)
            } else {
                fields.number(&["percent", "used_percent", "usedPercent"])
            };
            let Some(used) = used else {
                continue;
            };
            windows.push(UsageWindow {
                kind,
                label: label.to_owned(),
                used_percent: percent(used),
                window_mins: mins,
                resets_at: fields.reset(&["resetsAt", "resets_at"]),
            });
        }
        Ok(finish(
            windows,
            root.text_owned(&["plan", "planType", "plan_type"]),
        ))
    }

    fn antigravity(body: &str) -> Result<ProbedUsage, String> {
        let value = parse_json_object(body)?;
        let root = Fields::new(&value, "agy usage response")?;
        if let Some(status) = root.text(&["status"])
            && !status.eq_ignore_ascii_case("SUCCESS")
        {
            let lower = status.to_ascii_lowercase();
            if lower.contains("auth") || lower.contains("sign") || lower.contains("login") {
                return Ok(unsupported("sign in with `agy login`"));
            }
            return Err(format!("agy usage failed with status {status}"));
        }
        let data = root
            .object("command")
            .and_then(|command| command.object("data"))
            .unwrap_or(root);
        let groups = data
            .get("groups")
            .and_then(Value::as_array)
            .ok_or_else(|| "agy usage response has no groups".to_owned())?;
        let mut windows = Vec::new();
        for group in groups {
            let Ok(group) = Fields::new(group, "agy usage group") else {
                continue;
            };
            let group_name = group.text(&["name"]);
            for bucket in group.array("buckets") {
                windows.extend(antigravity_bucket(bucket, group_name));
            }
        }
        Ok(finish(windows, None))
    }
}

/// In-memory subscription usage service handle.
///
/// The background task owns all state; this handle only sends commands.
#[derive(Debug, Clone)]
pub struct Subscriptions {
    commands: mpsc::UnboundedSender<Command>,
}

/// Failure from a subscription usage service call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SubscriptionsError {
    /// The service task is no longer running.
    #[error("subscription usage service stopped")]
    Closed,
}

impl Subscriptions {
    /// Starts the service task for `providers`.
    #[must_use]
    pub fn spawn(
        providers: Vec<SubscriptionProvider>,
        workspace: broadcast::Sender<Event>,
        cancel: CancellationToken,
        tasks: &TaskTracker,
    ) -> Self {
        let (commands, receiver) = mpsc::unbounded_channel();
        let service = Service::new(providers, workspace);
        tasks.spawn(service.run(receiver, cancel));
        Self { commands }
    }

    /// Providers enabled by configured harness identifiers, in display order.
    #[must_use]
    pub fn providers_for<'a>(
        harness_ids: impl IntoIterator<Item = &'a str>,
    ) -> Vec<SubscriptionProvider> {
        let ids: Vec<&str> = harness_ids.into_iter().collect();
        SubscriptionProvider::ALL
            .into_iter()
            .filter(|provider| ids.iter().any(|id| provider_for_harness(*provider, id)))
            .collect()
    }

    /// Latest in-memory usage snapshot.
    ///
    /// # Errors
    /// Returns [`SubscriptionsError::Closed`] when the service task stopped.
    pub async fn snapshot(&self) -> Result<Vec<SubscriptionUsage>, SubscriptionsError> {
        self.call(Command::Snapshot).await
    }

    /// Forces a fresh probe of enabled providers and returns the result.
    ///
    /// # Errors
    /// Returns [`SubscriptionsError::Closed`] when the service task stopped.
    pub async fn refresh(&self) -> Result<Vec<SubscriptionUsage>, SubscriptionsError> {
        self.call(Command::Refresh).await
    }

    /// Applies a sparse update pushed by a live harness.
    ///
    /// Windows with an existing label replace that window; other windows are
    /// kept so a partial harness event does not erase known usage.
    pub fn push(&self, provider: SubscriptionProvider, update: ProbedUsage) {
        if self
            .commands
            .send(Command::Push { provider, update })
            .is_err()
        {
            tracing::trace!("subscription usage push dropped: service stopped");
        }
    }

    async fn call(
        &self,
        make: impl FnOnce(oneshot::Sender<Vec<SubscriptionUsage>>) -> Command,
    ) -> Result<Vec<SubscriptionUsage>, SubscriptionsError> {
        let (reply, response) = oneshot::channel();
        self.commands
            .send(make(reply))
            .map_err(|_closed| SubscriptionsError::Closed)?;
        response.await.map_err(|_closed| SubscriptionsError::Closed)
    }
}

enum Command {
    Snapshot(oneshot::Sender<Vec<SubscriptionUsage>>),
    Refresh(oneshot::Sender<Vec<SubscriptionUsage>>),
    Push {
        provider: SubscriptionProvider,
        update: ProbedUsage,
    },
}

type ProbeFuture = BoxFuture<'static, (SubscriptionProvider, Result<ProbedUsage, String>)>;

struct Service {
    providers: Vec<SubscriptionProvider>,
    entries: BTreeMap<SubscriptionProvider, SubscriptionUsage>,
    workspace: broadcast::Sender<Event>,
    probes: futures_util::stream::FuturesUnordered<ProbeFuture>,
    in_flight: BTreeSet<SubscriptionProvider>,
    waiters: Vec<oneshot::Sender<Vec<SubscriptionUsage>>>,
}

impl Service {
    fn new(providers: Vec<SubscriptionProvider>, workspace: broadcast::Sender<Event>) -> Self {
        let entries = providers
            .iter()
            .copied()
            .map(|provider| {
                let entry = SubscriptionUsage {
                    provider,
                    plan: None,
                    status: UsageStatus::Unavailable {
                        message: CHECKING_MESSAGE.to_owned(),
                    },
                    windows: Vec::new(),
                    checked_at: None,
                };
                (provider, entry)
            })
            .collect();
        Self {
            providers,
            entries,
            workspace,
            probes: futures_util::stream::FuturesUnordered::new(),
            in_flight: BTreeSet::new(),
            waiters: Vec::new(),
        }
    }

    async fn run(
        mut self,
        mut commands: mpsc::UnboundedReceiver<Command>,
        cancel: CancellationToken,
    ) {
        self.start_probes();
        let mut timer = interval_at(
            tokio::time::Instant::now() + REFRESH_INTERVAL,
            REFRESH_INTERVAL,
        );
        timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                () = cancel.cancelled() => break,
                command = commands.recv() => {
                    let Some(command) = command else { break };
                    self.handle_command(command);
                }
                Some((provider, result)) = self.probes.next(), if !self.probes.is_empty() => {
                    self.in_flight.remove(&provider);
                    self.apply_probe(provider, result);
                    self.finish_waiters();
                }
                _ = timer.tick() => self.start_probes(),
            }
        }
    }

    fn handle_command(&mut self, command: Command) {
        match command {
            Command::Snapshot(reply) => {
                let _sent = reply.send(self.snapshot());
            }
            Command::Refresh(reply) => {
                if self.providers.is_empty() {
                    let snapshot = self.snapshot();
                    self.publish(&snapshot);
                    let _sent = reply.send(snapshot);
                } else {
                    self.waiters.push(reply);
                    self.start_probes();
                    self.finish_waiters();
                }
            }
            Command::Push { provider, update } => self.apply_update(provider, update, true),
        }
    }

    fn start_probes(&mut self) {
        for provider in &self.providers {
            if !self.in_flight.insert(*provider) {
                continue;
            }
            let provider = *provider;
            let probe: ProbeFuture = async move { (provider, Probe(provider).run().await) }.boxed();
            self.probes.push(probe);
        }
    }

    fn apply_probe(&mut self, provider: SubscriptionProvider, result: Result<ProbedUsage, String>) {
        match result {
            Ok(update) => self.apply_update(provider, update, false),
            Err(message) => {
                let Some(entry) = self.entries.get_mut(&provider) else {
                    return;
                };
                if entry.windows.is_empty() {
                    *entry = SubscriptionUsage {
                        provider,
                        plan: None,
                        status: UsageStatus::Unavailable { message },
                        windows: Vec::new(),
                        checked_at: None,
                    };
                } else {
                    entry.status = UsageStatus::Stale { message };
                }
                self.publish_current();
            }
        }
    }

    fn apply_update(&mut self, provider: SubscriptionProvider, update: ProbedUsage, merge: bool) {
        let previous = self.entries.get(&provider);
        let entry = match update {
            ProbedUsage::Available { plan, windows } => {
                let merged = if merge {
                    merge_windows(
                        previous
                            .map(|entry| entry.windows.clone())
                            .unwrap_or_default(),
                        windows,
                    )
                } else {
                    windows
                };
                if merged.is_empty() {
                    return;
                }
                SubscriptionUsage {
                    provider,
                    plan: plan.or_else(|| previous.and_then(|entry| entry.plan.clone())),
                    status: UsageStatus::Available,
                    windows: merged,
                    checked_at: Some(now_ms()),
                }
            }
            ProbedUsage::Unsupported { message } => SubscriptionUsage {
                provider,
                plan: None,
                status: UsageStatus::Unsupported { message },
                windows: Vec::new(),
                checked_at: None,
            },
        };
        self.entries.insert(provider, entry);
        self.publish_current();
    }

    fn finish_waiters(&mut self) {
        if self.probes.is_empty() && !self.waiters.is_empty() {
            let snapshot = self.snapshot();
            self.publish(&snapshot);
            for waiter in self.waiters.drain(..) {
                let _sent = waiter.send(snapshot.clone());
            }
        }
    }

    fn snapshot(&self) -> Vec<SubscriptionUsage> {
        SubscriptionProvider::ALL
            .into_iter()
            .filter_map(|provider| self.entries.get(&provider).cloned())
            .collect()
    }

    fn publish_current(&self) {
        let subscriptions = self.snapshot();
        self.publish(&subscriptions);
    }

    fn publish(&self, subscriptions: &[SubscriptionUsage]) {
        let event = Event::SubscriptionsChanged {
            subscriptions: subscriptions.to_vec(),
        };
        if self.workspace.send(event).is_err() {
            tracing::trace!("subscription usage event dropped: no subscribers");
        }
    }
}

struct Probe(SubscriptionProvider);

impl Probe {
    async fn run(self) -> Result<ProbedUsage, String> {
        match self.0 {
            SubscriptionProvider::Claude => Self::claude().await,
            SubscriptionProvider::OpenAi => Self::codex().await,
            SubscriptionProvider::OpenCode => Self::opencode().await,
            SubscriptionProvider::Antigravity => Self::antigravity().await,
        }
    }

    async fn claude() -> Result<ProbedUsage, String> {
        let Some(token) = Self::claude_token().await? else {
            let message = if cfg!(target_os = "macos") {
                "Claude Code credentials are in the macOS Keychain, which viz does not read"
            } else {
                "Claude Code credentials were not found; sign in with Claude Code"
            };
            return Ok(unsupported(message));
        };
        let response = http_client(CLAUDE_TIMEOUT)?
            .get(CLAUDE_USAGE_URL)
            .bearer_auth(&token)
            .header("anthropic-beta", "oauth-2025-04-20")
            .header(reqwest::header::USER_AGENT, CLAUDE_USER_AGENT)
            .send()
            .await
            .map_err(|error| format!("Claude usage request failed: {error}"))?;
        let status = response.status();
        if matches!(
            status,
            reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
        ) {
            return Err("Claude sign-in expired or invalid; sign in with Claude Code".to_owned());
        }
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            let retry = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .map_or_else(String::new, |value| format!("; retry after {value}"));
            return Err(format!("Claude usage is rate limited (HTTP 429){retry}"));
        }
        if !status.is_success() {
            return Err(format!("Claude usage request failed with HTTP {status}"));
        }
        let body = response
            .text()
            .await
            .map_err(|error| format!("reading Claude usage response: {error}"))?;
        UsageParser::new(SubscriptionProvider::Claude).parse(&body)
    }

    async fn claude_token() -> Result<Option<String>, String> {
        let Some(directory) = env_path("CLAUDE_CONFIG_DIR")
            .or_else(|| env_path("HOME").map(|home| home.join(".claude")))
        else {
            return Ok(None);
        };
        match tokio::fs::read_to_string(directory.join(".credentials.json")).await {
            Ok(text) => {
                let value: Value = serde_json::from_str(&text)
                    .map_err(|_error| "Claude credentials file is not valid JSON".to_owned())?;
                Ok(value
                    .pointer("/claudeAiOauth/accessToken")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|token| !token.is_empty())
                    .map(str::to_owned))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(_error) => Err("could not read Claude credentials".to_owned()),
        }
    }

    async fn codex() -> Result<ProbedUsage, String> {
        timeout(CODEX_TIMEOUT, async {
            let server = CodexAppServer::start()?;
            server.query().await
        })
        .await
        .map_err(|_elapsed| "codex app-server timed out".to_owned())?
    }

    async fn opencode() -> Result<ProbedUsage, String> {
        let keys = Self::opencode_keys().await?;
        if keys.is_empty() {
            return Ok(unsupported("no OpenCode Go API key configured"));
        }
        let client = http_client(OPENCODE_TIMEOUT)?;
        let mut saw_forbidden = false;
        let mut last_status = 401;
        for key in keys {
            let response = client
                .get(OPENCODE_USAGE_URL)
                .bearer_auth(&key)
                .send()
                .await
                .map_err(|error| format!("OpenCode usage request failed: {error}"))?;
            let status = response.status();
            if status.is_success() {
                let body = response
                    .text()
                    .await
                    .map_err(|error| format!("reading OpenCode usage response: {error}"))?;
                return UsageParser::new(SubscriptionProvider::OpenCode).parse(&body);
            }
            if status == reqwest::StatusCode::FORBIDDEN {
                saw_forbidden = true;
                continue;
            }
            if status == reqwest::StatusCode::UNAUTHORIZED {
                last_status = status.as_u16();
                continue;
            }
            return Err(format!("OpenCode usage request failed with HTTP {status}"));
        }
        if saw_forbidden {
            Ok(unsupported("OpenCode Go subscription is not active"))
        } else {
            Err(format!(
                "OpenCode API key was rejected (HTTP {last_status})"
            ))
        }
    }

    async fn opencode_keys() -> Result<Vec<String>, String> {
        let mut keys = Vec::new();
        let mut push = |key: &str| {
            let key = key.trim();
            if !key.is_empty() && !keys.iter().any(|existing| existing == key) {
                keys.push(key.to_owned());
            }
        };
        if let Ok(key) = std::env::var("OPENCODE_API_KEY") {
            push(&key);
        }
        let Some(directory) = env_path("XDG_DATA_HOME")
            .or_else(|| env_path("HOME").map(|home| home.join(".local/share")))
        else {
            return Ok(keys);
        };
        match tokio::fs::read_to_string(directory.join("opencode").join("auth.json")).await {
            Ok(text) => match serde_json::from_str::<Value>(&text) {
                Ok(value) => {
                    if let Some(key) = value.pointer("/opencode-go/key").and_then(Value::as_str) {
                        push(key);
                    }
                }
                Err(_error) if keys.is_empty() => {
                    return Err("OpenCode credentials file is not valid JSON".to_owned());
                }
                Err(_error) => {}
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_error) if keys.is_empty() => {
                return Err("could not read OpenCode credentials".to_owned());
            }
            Err(_error) => {}
        }
        Ok(keys)
    }

    async fn antigravity() -> Result<ProbedUsage, String> {
        let mut command = tokio::process::Command::new("agy");
        command
            .args(["usage", "--json"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let child = match command.spawn() {
            Ok(child) => child,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(unsupported(
                    "`agy` CLI not found; install Antigravity CLI >= 1.5.22",
                ));
            }
            Err(error) => return Err(format!("could not start agy: {error}")),
        };
        let output = timeout(AGY_TIMEOUT, child.wait_with_output())
            .await
            .map_err(|_elapsed| "agy usage timed out".to_owned())?
            .map_err(|error| format!("waiting for agy: {error}"))?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let combined = format!("{stderr}\n{stdout}").to_ascii_lowercase();
        if [
            "sign in",
            "please login",
            "not authenticated",
            "authentication required",
        ]
        .iter()
        .any(|needle| combined.contains(needle))
        {
            return Ok(unsupported("sign in with `agy login`"));
        }
        if !output.status.success() {
            if [
                "unexpected argument",
                "unrecognized subcommand",
                "unknown subcommand",
            ]
            .iter()
            .any(|needle| combined.contains(needle))
            {
                return Ok(unsupported(
                    "update Antigravity CLI to >= 1.5.22 for `agy usage --json`",
                ));
            }
            let detail = stderr
                .trim()
                .lines()
                .next()
                .map_or(String::new(), |line| line.chars().take(200).collect());
            return Err(format!("agy usage failed ({}): {detail}", output.status));
        }
        UsageParser::new(SubscriptionProvider::Antigravity).parse(&stdout)
    }
}

struct CodexAppServer {
    _child: Child,
    stdin: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
    next_id: u64,
}

impl CodexAppServer {
    fn start() -> Result<Self, String> {
        let mut child = tokio::process::Command::new("codex")
            .args(["app-server", "--listen", "stdio://"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| {
                if error.kind() == std::io::ErrorKind::NotFound {
                    "codex CLI not found".to_owned()
                } else {
                    format!("could not start codex app-server: {error}")
                }
            })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "codex app-server stdin unavailable".to_owned())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "codex app-server stdout unavailable".to_owned())?;
        Ok(Self {
            _child: child,
            stdin,
            lines: BufReader::new(stdout).lines(),
            next_id: 1,
        })
    }

    async fn query(mut self) -> Result<ProbedUsage, String> {
        let _ = self
            .request(
                "initialize",
                json!({"clientInfo": {"name": "viz", "version": env!("CARGO_PKG_VERSION")}}),
            )
            .await?;
        self.send(&json!({"jsonrpc": "2.0", "method": "initialized"}))
            .await?;
        let account = self.request("account/read", Value::Null).await?;
        if account.is_null() || account.get("account").is_some_and(Value::is_null) {
            return Ok(unsupported("Codex is not signed in"));
        }
        if account
            .pointer("/account/type")
            .and_then(Value::as_str)
            .is_some_and(|kind| matches!(kind, "apiKey" | "api_key"))
        {
            return Ok(unsupported(
                "Codex API-key logins have no ChatGPT rate limits",
            ));
        }
        let limits = self.request("account/rateLimits/read", Value::Null).await?;
        UsageParser::codex_value(&limits)
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await?;
        loop {
            let line = self
                .lines
                .next_line()
                .await
                .map_err(|error| format!("reading codex app-server: {error}"))?
                .ok_or_else(|| "codex app-server closed its stdout".to_owned())?;
            let Ok(message) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if message.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(error) = message.get("error") {
                let text = error
                    .get("message")
                    .and_then(Value::as_str)
                    .map_or_else(|| error.to_string(), str::to_owned);
                return Err(format!("codex {method} failed: {text}"));
            }
            return Ok(message.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    async fn send(&mut self, message: &Value) -> Result<(), String> {
        let mut line = serde_json::to_string(message)
            .map_err(|error| format!("encoding codex request: {error}"))?;
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|error| format!("writing to codex app-server: {error}"))?;
        self.stdin
            .flush()
            .await
            .map_err(|error| format!("flushing codex app-server: {error}"))
    }
}

#[derive(Clone, Copy)]
enum Slot {
    Primary,
    Secondary,
}

/// Read-only view over one JSON object with documented field lookup helpers.
#[derive(Clone, Copy)]
struct Fields<'a>(&'a Map<String, Value>);

impl<'a> Fields<'a> {
    fn new(value: &'a Value, what: &str) -> Result<Self, String> {
        value
            .as_object()
            .map(Self)
            .ok_or_else(|| format!("{what} is not a JSON object"))
    }

    fn get(self, key: &str) -> Option<&'a Value> {
        self.0.get(key)
    }

    fn object(self, key: &str) -> Option<Self> {
        self.get(key).and_then(Value::as_object).map(Self)
    }

    fn array(self, key: &str) -> &'a [Value] {
        self.get(key)
            .and_then(Value::as_array)
            .map_or(&[], Vec::as_slice)
    }

    fn text(self, keys: &[&str]) -> Option<&'a str> {
        keys.iter()
            .find_map(|key| self.get(key).and_then(Value::as_str))
            .map(str::trim)
            .filter(|text| !text.is_empty())
    }

    fn text_owned(self, keys: &[&str]) -> Option<String> {
        self.text(keys).map(str::to_owned)
    }

    fn number(self, keys: &[&str]) -> Option<f64> {
        keys.iter()
            .find_map(|key| self.get(key).and_then(Value::as_f64))
    }

    fn u32(self, keys: &[&str]) -> Option<u32> {
        keys.iter().find_map(|key| {
            self.get(key)
                .and_then(Value::as_u64)
                .and_then(|value| u32::try_from(value).ok())
        })
    }

    fn reset(self, keys: &[&str]) -> Option<i64> {
        keys.iter().find_map(|key| parse_reset(self.get(key)))
    }
}

fn claude_window(
    value: &Value,
    kind: UsageWindowKind,
    label: &str,
    window_mins: Option<u32>,
) -> Option<UsageWindow> {
    let fields = Fields::new(value, "Claude window").ok()?;
    Some(UsageWindow {
        kind,
        label: label.to_owned(),
        used_percent: percent(fields.number(&[
            "utilization",
            "used_percentage",
            "usedPercent",
            "used_percent",
        ])?),
        window_mins,
        resets_at: fields.reset(&["resets_at", "resetsAt", "reset_at"]),
    })
}

fn claude_model_window(value: &Value) -> Option<UsageWindow> {
    let fields = Fields::new(value, "Claude model window").ok()?;
    let label = fields
        .text(&["display_name", "displayName", "name"])
        .unwrap_or("model");
    claude_window(value, UsageWindowKind::Weekly, label, Some(10_080))
}

fn claude_monthly(value: &Value, label: &str) -> Option<UsageWindow> {
    let fields = Fields::new(value, "Claude monthly usage").ok()?;
    if fields.get("is_enabled").and_then(Value::as_bool) == Some(false) {
        return None;
    }
    let used_percent = fields
        .number(&["utilization", "used_percentage", "usedPercent"])
        .or_else(|| {
            let used = fields.number(&[
                "used_credits",
                "used",
                "spent_credits",
                "spent",
                "used_minor",
            ])?;
            let limit =
                fields.number(&["monthly_limit", "limit", "limit_credits", "limit_minor"])?;
            (limit > 0.0).then_some(used / limit * 100.0)
        })?;
    Some(UsageWindow {
        kind: UsageWindowKind::Monthly,
        label: label.to_owned(),
        used_percent: percent(used_percent),
        window_mins: None,
        resets_at: fields.reset(&["resets_at", "resetsAt", "reset_at"]),
    })
}

fn codex_window(value: &Value, slot: Slot, free_or_go: bool) -> Option<UsageWindow> {
    let fields = Fields::new(value, "Codex window").ok()?;
    let used_percent = fields.number(&["usedPercent", "used_percent", "used_percentage"])?;
    let mins = fields.u32(&["windowDurationMins", "window_duration_mins"]);
    let (kind, label, window_mins) = match mins {
        Some(mins) if mins >= 43_200 => (UsageWindowKind::Monthly, "monthly", Some(mins)),
        Some(mins) if mins >= 10_080 => (UsageWindowKind::Weekly, "weekly", Some(mins)),
        Some(mins) if mins > 0 => (UsageWindowKind::Session, "5h", Some(mins)),
        _ if free_or_go => (UsageWindowKind::Monthly, "monthly", None),
        _ if matches!(slot, Slot::Secondary) => (UsageWindowKind::Weekly, "weekly", Some(10_080)),
        _ => (UsageWindowKind::Session, "5h", Some(300)),
    };
    Some(UsageWindow {
        kind,
        label: label.to_owned(),
        used_percent: percent(used_percent),
        window_mins,
        resets_at: fields.reset(&["resetsAt", "resets_at"]),
    })
}

fn codex_individual(value: &Value) -> Option<UsageWindow> {
    let fields = Fields::new(value, "Codex individual limit").ok()?;
    let remaining = fields.number(&["remainingPercent", "remaining_percent"])?;
    Some(UsageWindow {
        kind: UsageWindowKind::Monthly,
        label: "monthly credit limit".to_owned(),
        used_percent: percent(100.0 - remaining),
        window_mins: None,
        resets_at: fields.reset(&["resetsAt", "resets_at"]),
    })
}

fn antigravity_bucket(value: &Value, group_name: Option<&str>) -> Option<UsageWindow> {
    let fields = Fields::new(value, "agy bucket").ok()?;
    let remaining = fields.get("remaining_fraction").and_then(Value::as_f64)?;
    let window = fields.text(&["window"]).unwrap_or("limit");
    let (kind, window_mins) = match window {
        "5h" => (UsageWindowKind::Session, Some(300)),
        "weekly" => (UsageWindowKind::Weekly, Some(10_080)),
        _ => (UsageWindowKind::Other, None),
    };
    let label = group_name.map_or_else(|| window.to_owned(), |group| format!("{group} {window}"));
    Some(UsageWindow {
        kind,
        label,
        used_percent: percent((1.0 - remaining) * 100.0),
        window_mins,
        resets_at: fields.reset(&["reset_time", "resetTime"]),
    })
}

fn finish(windows: Vec<UsageWindow>, plan: Option<String>) -> ProbedUsage {
    if windows.is_empty() {
        unsupported("provider returned no recognizable usage windows")
    } else {
        ProbedUsage::Available { plan, windows }
    }
}

fn merge_windows(mut existing: Vec<UsageWindow>, incoming: Vec<UsageWindow>) -> Vec<UsageWindow> {
    for window in incoming {
        if let Some(index) = existing
            .iter()
            .position(|existing| existing.label == window.label)
        {
            existing[index] = window;
        } else {
            existing.push(window);
        }
    }
    existing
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

fn parse_json(body: &str) -> Result<Value, String> {
    serde_json::from_str(body).map_err(|error| format!("invalid provider JSON: {error}"))
}

fn parse_json_object(body: &str) -> Result<Value, String> {
    let trimmed = body.trim();
    if let Ok(value) = serde_json::from_str(trimmed) {
        return Ok(value);
    }
    let (Some(start), Some(end)) = (trimmed.find('{'), trimmed.rfind('}')) else {
        return Err("provider output contained no JSON object".to_owned());
    };
    if start >= end {
        return Err("provider output contained no JSON object".to_owned());
    }
    serde_json::from_str(&trimmed[start..=end])
        .map_err(|error| format!("invalid provider JSON: {error}"))
}

fn parse_reset(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(number) => number.as_i64().and_then(numeric_timestamp),
        Value::String(text) => {
            let text = text.trim();
            if let Ok(numeric) = text.parse::<i64>() {
                return numeric_timestamp(numeric);
            }
            let timestamp = jiff::Timestamp::from_str(text).ok()?;
            let millis = timestamp.as_millisecond();
            (millis > 0).then_some(millis)
        }
        Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_) => None,
    }
}

const fn numeric_timestamp(value: i64) -> Option<i64> {
    if value <= 0 {
        return None;
    }
    if value >= 1_000_000_000_000 {
        Some(value)
    } else {
        value.checked_mul(1000)
    }
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "usage percent is clamped to 0..=100 and fits the wire f32"
)]
const fn percent(value: f64) -> f32 {
    value.clamp(0.0, 100.0) as f32
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).map(PathBuf::from)
}

fn http_client(timeout: Duration) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(timeout)
        .build()
        .map_err(|error| format!("building HTTP client: {error}"))
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}
