#![expect(
    clippy::panic,
    clippy::wildcard_enum_match_arm,
    clippy::too_many_lines,
    reason = "black-box test assertions extract expected wire variants and scenarios read in order"
)]

//! Black-box provider fixture coverage for subscription parsing and refresh
//! coalescing/backoff.

mod common;

use std::{
    fmt::Write as _,
    fs,
    net::SocketAddr,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    str::FromStr as _,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use common::{Daemon, echo_harness, harness_env, rpc_ok, secret_file};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::TcpListener,
    sync::{mpsc::UnboundedReceiver, watch},
    task::JoinHandle,
};
use viz_protocol::{
    Request, Response, SubscriptionProvider, SubscriptionUsage, UsageStatus, methods,
};
use viz_rpc::Client;

const SENTINEL: &str = "DO-NOT-LEAK-BEARER-SENTINEL";

type FixtureResponse = (u16, String, Option<String>);
type FixtureResponses = Vec<FixtureResponse>;

struct HttpFixture {
    addr: SocketAddr,
    requests: Arc<AtomicUsize>,
    mode: Arc<AtomicUsize>,
    slow: Arc<AtomicBool>,
    gate: watch::Sender<bool>,
    started: UnboundedReceiver<()>,
    task: JoinHandle<()>,
}

impl Drop for HttpFixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl HttpFixture {
    #[expect(
        clippy::excessive_nesting,
        reason = "the fixture server accepts connections and handles each request in a task"
    )]
    async fn start(responses: FixtureResponses) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fixture http");
        let addr = listener.local_addr().expect("fixture addr");
        let responses = Arc::new(responses);
        let requests = Arc::new(AtomicUsize::new(0));
        let mode = Arc::new(AtomicUsize::new(0));
        let slow = Arc::new(AtomicBool::new(false));
        let (gate, gate_rx) = watch::channel(false);
        let (started_tx, started) = tokio::sync::mpsc::unbounded_channel();
        let task = {
            let requests = Arc::clone(&requests);
            let mode = Arc::clone(&mode);
            let slow = Arc::clone(&slow);
            tokio::spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        break;
                    };
                    let responses = Arc::clone(&responses);
                    let requests = Arc::clone(&requests);
                    let mode = Arc::clone(&mode);
                    let slow = Arc::clone(&slow);
                    let started_tx = started_tx.clone();
                    let mut gate_rx = gate_rx.clone();
                    tokio::spawn(async move {
                        let mut read = Vec::new();
                        let mut buffer = [0_u8; 4096];
                        while !read.windows(4).any(|window| window == b"\r\n\r\n") {
                            let Ok(count) = stream.read(&mut buffer).await else {
                                return;
                            };
                            if count == 0 {
                                return;
                            }
                            read.extend_from_slice(&buffer[..count]);
                        }
                        requests.fetch_add(1, Ordering::AcqRel);
                        if slow.load(Ordering::Acquire) {
                            let _sent = started_tx.send(());
                            while !*gate_rx.borrow() {
                                if gate_rx.changed().await.is_err() {
                                    return;
                                }
                            }
                        }
                        let index = mode.load(Ordering::Acquire);
                        let Some((status, body, retry)) = responses.get(index) else {
                            return;
                        };
                        let reason = match status {
                            200 => "OK",
                            429 => "Too Many Requests",
                            _ => "Error",
                        };
                        let mut response = format!(
                            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
                            body.len()
                        );
                        if let Some(retry) = retry {
                            write!(response, "Retry-After: {retry}\r\n").expect("retry header");
                        }
                        response.push_str("\r\n");
                        response.push_str(body);
                        if stream.write_all(response.as_bytes()).await.is_err() {
                            return;
                        }
                        let _shutdown = stream.shutdown().await;
                    });
                }
            })
        };
        Self {
            addr,
            requests,
            mode,
            slow,
            gate,
            started,
            task,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    fn set_mode(&self, mode: usize) {
        self.mode.store(mode, Ordering::Release);
    }

    fn set_slow(&self, slow: bool) {
        self.slow.store(slow, Ordering::Release);
    }

    fn release(&self) {
        self.gate.send_replace(true);
    }

    fn requests(&self) -> usize {
        self.requests.load(Ordering::Acquire)
    }

    async fn wait_started(&mut self) {
        tokio::time::timeout(Duration::from_secs(5), self.started.recv())
            .await
            .expect("fixture request before timeout")
            .expect("fixture started");
    }
}

async fn refresh(client: &Client) -> Vec<SubscriptionUsage> {
    match rpc_ok(
        client,
        Request::SubscriptionsRefresh(methods::SubscriptionsRefresh),
    )
    .await
    {
        Response::Subscriptions { subscriptions } => subscriptions,
        other => panic!("expected subscriptions: {other:?}"),
    }
}

async fn queue_refresh(
    client: &Client,
    barrier: &viz_protocol::ThreadId,
) -> JoinHandle<Result<Response, viz_rpc::Error>> {
    let refresh_client = client.clone();
    let task = tokio::spawn(async move {
        refresh_client
            .call_raw(Request::SubscriptionsRefresh(methods::SubscriptionsRefresh))
            .await
    });
    tokio::task::yield_now().await;
    let subscribed = rpc_ok(
        client,
        Request::ThreadSubscribe(methods::ThreadSubscribe {
            id: barrier.clone(),
        }),
    )
    .await;
    assert!(matches!(subscribed, Response::ThreadSubscribed { .. }));
    task
}

fn usage(snapshot: &[SubscriptionUsage], provider: SubscriptionProvider) -> &SubscriptionUsage {
    snapshot
        .iter()
        .find(|entry| entry.provider == provider)
        .expect("provider snapshot")
}

fn secret_path(dir: &tempfile::TempDir, name: &str, value: &str) -> PathBuf {
    secret_file(&dir.path().join(format!("{name}.secret")), value)
}

fn write_script(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().expect("script parent")).expect("script dir");
    fs::write(path, body).expect("write script");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod script");
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[tokio::test]
async fn claude_fixture_parses_windows_and_tolerates_malformed_optional_fields() {
    let full = r#"{
        "five_hour": {"utilization": 37.5, "resets_at": "2026-12-16T12:00:00Z"},
        "seven_day": {"utilization": 62, "resets_at": 1800000000},
        "seven_day_sonnet": {"utilization": 5, "resets_at": null},
        "model_scoped": [{"display_name": "Fable", "utilization": 88.0}],
        "extra_usage": {"is_enabled": true, "used_credits": 250, "monthly_limit": 1000},
        "future_unknown_field": {"ignored": true}
    }"#;
    let malformed = r#"{
        "rate_limits": {
            "five_hour": {"used_percentage": 42.5, "resets_at": 1800000000},
            "seven_day": "not an object"
        }
    }"#;
    let drifted = r#"{"something_else": {"renamed_field": 10}}"#;
    let fixture = HttpFixture::start(vec![
        (200, full.to_owned(), None),
        (200, malformed.to_owned(), None),
        (200, drifted.to_owned(), None),
        (200, "not json".to_owned(), None),
    ])
    .await;
    let dir = tempfile::tempdir().expect("temp");
    let home = dir.path().join("home");
    fs::create_dir_all(home.join(".claude")).expect("claude dir");
    fs::write(
        home.join(".claude/.credentials.json"),
        r#"{"claudeAiOauth":{"accessToken":"fixture-token"}}"#,
    )
    .expect("claude creds");
    let home_file = secret_path(&dir, "home", home.to_str().expect("home"));
    let url_file = secret_path(&dir, "url", &fixture.url("/v1/messages/usage"));
    let env = harness_env(&[("HOME", &home_file), ("VIZ_CLAUDE_USAGE_URL", &url_file)]);
    let extra = format!(
        "[server.harnesses.claude]\ncommand = \"claude\"\nargs = []\n[server.harnesses.claude.env]\n{env}\n"
    );
    let daemon = Daemon::new(&extra);
    let (server, client) = daemon.start().await;

    let snapshot = refresh(&client).await;
    let entry = usage(&snapshot, SubscriptionProvider::Claude);
    assert_eq!(entry.status, UsageStatus::Available);
    assert_eq!(entry.plan, None);
    assert_eq!(entry.windows.len(), 5);
    assert_eq!(entry.windows[0].label, "5h");
    assert_eq!(entry.windows[0].window_mins, Some(300));
    assert!((entry.windows[0].used_percent - 37.5).abs() < f32::EPSILON);
    let expected_reset = jiff::Timestamp::from_str("2026-12-16T12:00:00Z")
        .expect("timestamp")
        .as_millisecond();
    assert_eq!(entry.windows[0].resets_at, Some(expected_reset));
    assert_eq!(entry.windows[1].label, "weekly");
    assert_eq!(entry.windows[1].resets_at, Some(1_800_000_000_000));
    assert_eq!(entry.windows[2].label, "Sonnet weekly");
    assert_eq!(entry.windows[3].label, "Fable");
    assert_eq!(entry.windows[4].label, "monthly spend");
    assert!((entry.windows[4].used_percent - 25.0).abs() < f32::EPSILON);

    fixture.set_mode(1);
    let tolerated = refresh(&client).await;
    let entry = usage(&tolerated, SubscriptionProvider::Claude);
    assert_eq!(entry.status, UsageStatus::Available);
    assert_eq!(entry.windows.len(), 1);
    assert_eq!(entry.windows[0].label, "5h");
    assert!((entry.windows[0].used_percent - 42.5).abs() < f32::EPSILON);

    fixture.set_mode(2);
    let drifted_snapshot = refresh(&client).await;
    let entry = usage(&drifted_snapshot, SubscriptionProvider::Claude);
    assert!(
        matches!(&entry.status, UsageStatus::Stale { message } if message == "Claude: unrecognized response"),
        "{:?}",
        entry.status
    );
    assert_eq!(entry.windows.len(), 1, "last-good windows must be retained");
    fixture.set_mode(3);
    let invalid = refresh(&client).await;
    let entry = usage(&invalid, SubscriptionProvider::Claude);
    assert!(
        matches!(&entry.status, UsageStatus::Stale { message } if message == "Claude: invalid response"),
        "{:?}",
        entry.status
    );
    assert_eq!(entry.windows.len(), 1);
    server.shutdown().await;
}

#[tokio::test]
async fn opencode_fixture_uses_auth_file_and_tolerates_malformed_optional_window() {
    let body = r#"{
        "usage": {
            "rolling": {"status": "ok", "percent": 12.5, "resetsAt": 1800000000},
            "weekly": {"status": "rate-limited", "percent": 40, "resetsAt": 1800604800},
            "monthly": {"status": "ok", "percent": 130, "resetsAt": null}
        }
    }"#;
    let tolerant = r#"{
        "rolling": {"status": "ok", "percent": 10},
        "weekly": "not an object",
        "monthly": {"limited": true, "percent": 20}
    }"#;
    let fixture = HttpFixture::start(vec![
        (200, body.to_owned(), None),
        (200, tolerant.to_owned(), None),
    ])
    .await;
    let dir = tempfile::tempdir().expect("temp");
    let home = dir.path().join("home");
    fs::create_dir_all(home.join(".local/share/opencode")).expect("opencode dir");
    fs::write(
        home.join(".local/share/opencode/auth.json"),
        r#"{"opencode-go":{"key":"fixture-opencode-key"}}"#,
    )
    .expect("opencode auth");
    let home_file = secret_path(&dir, "home", home.to_str().expect("home"));
    let xdg_file = secret_path(
        &dir,
        "xdg",
        home.join(".local/share").to_str().expect("xdg"),
    );
    let url_file = secret_path(&dir, "url", &fixture.url("/usage"));
    let env = harness_env(&[
        ("HOME", &home_file),
        ("XDG_DATA_HOME", &xdg_file),
        ("VIZ_OPENCODE_USAGE_URL", &url_file),
    ]);
    let extra = format!(
        "[server.harnesses.opencode]\ncommand = \"opencode\"\nargs = []\n[server.harnesses.opencode.env]\n{env}\n"
    );
    let daemon = Daemon::new(&extra);
    let (server, client) = daemon.start().await;
    let snapshot = refresh(&client).await;
    let entry = usage(&snapshot, SubscriptionProvider::OpenCode);
    assert_eq!(entry.status, UsageStatus::Available);
    assert_eq!(entry.windows.len(), 3);
    assert!((entry.windows[0].used_percent - 12.5).abs() < f32::EPSILON);
    assert!((entry.windows[1].used_percent - 100.0).abs() < f32::EPSILON);
    assert!((entry.windows[2].used_percent - 100.0).abs() < f32::EPSILON);
    assert_eq!(entry.windows[0].resets_at, Some(1_800_000_000_000));
    assert_eq!(entry.windows[2].resets_at, None);
    fixture.set_mode(1);
    let snapshot = refresh(&client).await;
    let entry = usage(&snapshot, SubscriptionProvider::OpenCode);
    assert_eq!(entry.status, UsageStatus::Available);
    assert_eq!(entry.windows.len(), 2);
    assert!((entry.windows[0].used_percent - 10.0).abs() < f32::EPSILON);
    assert!((entry.windows[1].used_percent - 100.0).abs() < f32::EPSILON);
    server.shutdown().await;
}

fn codex_script(mode_file: &Path, log_file: &Path) -> String {
    let body = r#"#!/bin/sh
MODE=__MODE__
LOG=__LOG__
mode=$(tr -d '[:space:]' < "$MODE" 2>/dev/null || true)
if [ ! -f "$HOME/.codex/fixture-credentials" ]; then
    printf 'fixture credentials missing\n' >&2
    exit 2
fi
while IFS= read -r raw || [ -n "$raw" ]; do
    [ -n "$raw" ] || continue
    printf '%s\n' "$raw" >> "$LOG"
    id=$(printf '%s\n' "$raw" | sed -n 's/.*"id"[[:space:]]*:[[:space:]]*\([^,}[:space:]]*\).*/\1/p' | head -n 1)
    method=$(printf '%s\n' "$raw" | sed -n 's/.*"method"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)
    [ -n "$id" ] || continue
    [ -n "$method" ] || continue
    case "$method" in
        initialize)
            cat <<EOF
{"jsonrpc":"2.0","id":$id,"result":{}}
EOF
            ;;
        account/read)
            if [ "$mode" = missing ]; then
                result='{}'
            elif [ "$mode" = null ]; then
                result='{"account":null}'
            elif [ "$mode" = api_key ]; then
                result='{"account":{"type":"apiKey"}}'
            else
                result='{"account":{"type":"chatgpt"}}'
            fi
            cat <<EOF
{"jsonrpc":"2.0","id":$id,"result":$result}
EOF
            ;;
        account/rateLimits/read)
            if [ "$mode" = malformed_primary ]; then
                cat <<EOF
{"jsonrpc":"2.0","id":$id,"result":{"rateLimitsByLimitId":{"codex":{"planType":"plus","primary":"bad","secondary":{"usedPercent":40.0,"windowDurationMins":10080,"resetsAt":1800604800}}}}}
EOF
            elif [ "$mode" = go ]; then
                cat <<EOF
{"jsonrpc":"2.0","id":$id,"result":{"rateLimits":{"planType":"go","primary":{"usedPercent":10.0},"secondary":{"usedPercent":20.0,"windowDurationMins":43200}}}}
EOF
            else
                cat <<EOF
{"jsonrpc":"2.0","id":$id,"result":{"rateLimitsByLimitId":{"codex":{"planType":"plus","primary":{"usedPercent":34.0,"windowDurationMins":300,"resetsAt":1800000000},"secondary":{"usedPercent":56.5,"windowDurationMins":10080,"resetsAt":1800604800},"individualLimit":{"remainingPercent":80.0,"resetsAt":1801209600}},"other-model":{"primary":{"usedPercent":99.0,"windowDurationMins":300}}}}}
EOF
            fi
            ;;
    esac
done
"#;
    body.replace(
        "__MODE__",
        &shell_quote(mode_file.to_str().expect("mode path")),
    )
    .replace(
        "__LOG__",
        &shell_quote(log_file.to_str().expect("log path")),
    )
}

#[tokio::test]
async fn codex_fixture_parses_limits_records_account_read_params_and_skips_nonexecutables() {
    let dir = tempfile::tempdir().expect("temp");
    let prefix = dir.path().join("prefix");
    let bin = dir.path().join("bin");
    let home = dir.path().join("home");
    fs::create_dir_all(home.join(".codex")).expect("codex home");
    fs::write(home.join(".codex/fixture-credentials"), "fixture").expect("creds");
    let mode_file = dir.path().join("mode");
    fs::write(&mode_file, "success").expect("mode");
    let log_file = dir.path().join("requests.log");
    fs::create_dir_all(&prefix).expect("prefix");
    let nonexec = prefix.join("codex");
    fs::write(&nonexec, "#!/bin/sh\nexit 1\n").expect("nonexec");
    fs::set_permissions(&nonexec, fs::Permissions::from_mode(0o644)).expect("chmod nonexec");
    write_script(&bin.join("codex"), &codex_script(&mode_file, &log_file));
    let path_value = format!(
        "{}:{}:{}",
        prefix.display(),
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let home_file = secret_path(&dir, "home", home.to_str().expect("home"));
    let path_file = secret_path(&dir, "path", &path_value);
    let env = harness_env(&[("HOME", &home_file), ("PATH", &path_file)]);
    let extra = format!(
        "[server.harnesses.codex]\ncommand = \"codex\"\nargs = []\n[server.harnesses.codex.env]\n{env}\n"
    );
    let daemon = Daemon::new(&extra);
    let (server, client) = daemon.start().await;
    let snapshot = refresh(&client).await;
    let entry = usage(&snapshot, SubscriptionProvider::OpenAi);
    assert_eq!(entry.status, UsageStatus::Available);
    assert_eq!(entry.plan.as_deref(), Some("plus"));
    assert_eq!(entry.windows.len(), 3);
    assert_eq!(entry.windows[0].label, "5h");
    assert_eq!(entry.windows[1].label, "weekly");
    assert_eq!(entry.windows[2].label, "monthly credit limit");
    assert!((entry.windows[2].used_percent - 20.0).abs() < f32::EPSILON);
    assert_eq!(entry.windows[0].resets_at, Some(1_800_000_000_000));
    let log = fs::read_to_string(&log_file).expect("request log");
    let requests: Vec<serde_json::Value> = log
        .lines()
        .map(|line| serde_json::from_str(line).expect("request json"))
        .collect();
    let account_reads: Vec<_> = requests
        .iter()
        .filter(|request| request["method"] == "account/read")
        .collect();
    assert_ne!(account_reads.len(), 0);
    assert!(
        account_reads
            .iter()
            .all(|request| request["params"] == serde_json::json!({}))
    );

    fs::write(&mode_file, "go").expect("mode");
    let snapshot = refresh(&client).await;
    let entry = usage(&snapshot, SubscriptionProvider::OpenAi);
    assert_eq!(entry.status, UsageStatus::Available);
    assert_eq!(entry.plan.as_deref(), Some("go"));
    assert_eq!(entry.windows.len(), 2);
    assert_eq!(
        entry.windows[0].kind,
        viz_protocol::UsageWindowKind::Monthly
    );
    assert_eq!(entry.windows[1].window_mins, Some(43_200));

    fs::write(&mode_file, "malformed_primary").expect("mode");
    let snapshot = refresh(&client).await;
    let entry = usage(&snapshot, SubscriptionProvider::OpenAi);
    assert_eq!(entry.status, UsageStatus::Available);
    assert_eq!(entry.windows.len(), 1);
    assert_eq!(entry.windows[0].label, "weekly");
    assert!((entry.windows[0].used_percent - 40.0).abs() < f32::EPSILON);

    fs::write(&mode_file, "missing").expect("mode");
    let snapshot = refresh(&client).await;
    let entry = usage(&snapshot, SubscriptionProvider::OpenAi);
    assert!(
        matches!(&entry.status, UsageStatus::Stale { message } if message == "OpenAI: unrecognized response"),
        "{:?}",
        entry.status
    );
    assert_eq!(entry.windows.len(), 1);
    fs::write(&mode_file, "null").expect("mode");
    let snapshot = refresh(&client).await;
    let entry = usage(&snapshot, SubscriptionProvider::OpenAi);
    assert!(
        matches!(&entry.status, UsageStatus::Unsupported { message: Some(message) } if message.contains("is not signed in")),
        "{:?}",
        entry.status
    );
    fs::write(&mode_file, "api_key").expect("mode");
    let snapshot = refresh(&client).await;
    let entry = usage(&snapshot, SubscriptionProvider::OpenAi);
    assert!(
        matches!(&entry.status, UsageStatus::Unsupported { message: Some(message) } if message.contains("API-key login has no ChatGPT rate limits")),
        "{:?}",
        entry.status
    );
    server.shutdown().await;
}

fn agy_script(mode_file: &Path) -> String {
    let body = r#"#!/bin/sh
MODE=__MODE__
mode=$(tr -d '[:space:]' < "$MODE" 2>/dev/null || true)
if [ ! -f "$HOME/.agy/fixture-credentials" ]; then
    printf 'fixture credentials missing\n' >&2
    exit 2
fi
case "$mode" in
    success)
        cat <<'EOF'
{"status":"SUCCESS","command":{"data":{"groups":[{"name":"Gemini","buckets":[{"window":"5h","remaining_fraction":0.75,"reset_time":"2026-12-16T12:00:00Z"},{"window":"weekly","remaining_fraction":0.4,"reset_time":1800000000},{"window":"custom","remaining_fraction":1.5,"reset_time":null}]}]}}}
EOF
        ;;
    signed_out)
        cat <<EOF
{"status":"UNAUTHENTICATED Bearer __SENTINEL__"}
EOF
        exit 1
        ;;
    failed_authenticated)
        cat <<EOF
{"status":"FAILED authenticated Bearer __SENTINEL__"}
EOF
        exit 1
        ;;
    text_signed_out)
        printf 'not signed in __SENTINEL__\n' >&2
        exit 1
        ;;
esac
"#;
    body.replace(
        "__MODE__",
        &shell_quote(mode_file.to_str().expect("mode path")),
    )
    .replace("__SENTINEL__", SENTINEL)
}

#[tokio::test]
async fn antigravity_fixture_parses_windows_and_requires_structured_signed_out() {
    let dir = tempfile::tempdir().expect("temp");
    let bin = dir.path().join("bin");
    let home = dir.path().join("home");
    fs::create_dir_all(home.join(".agy")).expect("agy home");
    fs::write(home.join(".agy/fixture-credentials"), "fixture").expect("creds");
    let mode_file = dir.path().join("mode");
    fs::write(&mode_file, "success").expect("mode");
    write_script(&bin.join("agy"), &agy_script(&mode_file));
    let path_value = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let home_file = secret_path(&dir, "home", home.to_str().expect("home"));
    let path_file = secret_path(&dir, "path", &path_value);
    let env = harness_env(&[("HOME", &home_file), ("PATH", &path_file)]);
    let extra = format!(
        "[server.harnesses.agy]\ncommand = \"agy\"\nargs = []\n[server.harnesses.agy.env]\n{env}\n"
    );
    let daemon = Daemon::new(&extra);
    let (server, client) = daemon.start().await;
    let snapshot = refresh(&client).await;
    let entry = usage(&snapshot, SubscriptionProvider::Antigravity);
    assert_eq!(entry.status, UsageStatus::Available);
    assert_eq!(entry.windows.len(), 3);
    assert_eq!(entry.windows[0].label, "Gemini 5h");
    assert_eq!(entry.windows[0].window_mins, Some(300));
    assert!((entry.windows[0].used_percent - 25.0).abs() < f32::EPSILON);
    assert_eq!(entry.windows[1].label, "Gemini weekly");
    assert_eq!(entry.windows[1].kind, viz_protocol::UsageWindowKind::Weekly);
    assert!((entry.windows[1].used_percent - 60.0).abs() < f32::EPSILON);
    assert_eq!(entry.windows[2].label, "Gemini custom");
    assert_eq!(entry.windows[2].kind, viz_protocol::UsageWindowKind::Other);
    assert_eq!(entry.windows[2].used_percent, 0.0);
    let expected_reset = jiff::Timestamp::from_str("2026-12-16T12:00:00Z")
        .expect("timestamp")
        .as_millisecond();
    assert_eq!(entry.windows[0].resets_at, Some(expected_reset));
    assert_eq!(entry.windows[1].resets_at, Some(1_800_000_000_000));

    for mode in ["failed_authenticated", "text_signed_out"] {
        fs::write(&mode_file, mode).expect("mode");
        let snapshot = refresh(&client).await;
        let entry = usage(&snapshot, SubscriptionProvider::Antigravity);
        assert!(
            matches!(&entry.status, UsageStatus::Stale { message } if message == "Antigravity: CLI failed"),
            "{mode}: {:?}",
            entry.status
        );
        assert_eq!(entry.windows.len(), 3, "{mode} must keep last-good");
        let serialized = serde_json::to_string(&snapshot).expect("json");
        assert!(!serialized.contains(SENTINEL), "{mode} leaked sentinel");
    }
    fs::write(&mode_file, "signed_out").expect("mode");
    let snapshot = refresh(&client).await;
    let entry = usage(&snapshot, SubscriptionProvider::Antigravity);
    assert!(
        matches!(&entry.status, UsageStatus::Unsupported { message: Some(message) } if message == "Antigravity: sign in with the CLI"),
        "{:?}",
        entry.status
    );
    assert_eq!(entry.windows.len(), 0);
    let serialized = serde_json::to_string(&snapshot).expect("json");
    assert!(!serialized.contains(SENTINEL));
    server.shutdown().await;
}

#[tokio::test]
async fn refresh_coalesces_slow_probe_and_acknowledges_during_backoff() {
    let success = r#"{"five_hour":{"utilization":10.0,"resets_at":1800000000}}"#;
    let mut fixture = HttpFixture::start(vec![
        (200, success.to_owned(), None),
        (
            429,
            r#"{"error":"slow down"}"#.to_owned(),
            Some("60".to_owned()),
        ),
    ])
    .await;
    fixture.set_slow(true);
    let dir = tempfile::tempdir().expect("temp");
    let home = dir.path().join("home");
    fs::create_dir_all(home.join(".claude")).expect("claude dir");
    fs::write(
        home.join(".claude/.credentials.json"),
        r#"{"claudeAiOauth":{"accessToken":"fixture-token"}}"#,
    )
    .expect("claude creds");
    let home_file = secret_path(&dir, "home", home.to_str().expect("home"));
    let url_file = secret_path(&dir, "url", &fixture.url("/slow-usage"));
    let env = harness_env(&[("HOME", &home_file), ("VIZ_CLAUDE_USAGE_URL", &url_file)]);
    let extra = format!(
        "{}[server.harnesses.claude]\ncommand = \"claude\"\nargs = []\n[server.harnesses.claude.env]\n{env}\n",
        echo_harness("")
    );
    let daemon = Daemon::new(&extra);
    let server = daemon.start_server().await;
    fixture.wait_started().await;
    let client = daemon.connect().await;
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work");
    let barrier = match rpc_ok(
        &client,
        Request::ThreadLaunch(methods::ThreadLaunch {
            cwd: work.to_string_lossy().into_owned(),
            parent: None,
            thread_id: None,
            turn_id: None,
            title: Some("Refresh barrier".to_owned()),
            worktree_branch: None,
            harness: Some("echo".to_owned()),
            settings: viz_protocol::ThreadSettings::default(),
            prompt: None,
            attachments: Vec::new(),
        }),
    )
    .await
    {
        Response::Thread(detail) => detail.summary.id,
        other => panic!("expected barrier thread: {other:?}"),
    };
    let first = queue_refresh(&client, &barrier).await;
    let second = queue_refresh(&client, &barrier).await;
    fixture.release();
    let left = first.await.expect("first task").expect("first refresh");
    let right = second.await.expect("second task").expect("second refresh");
    let Response::Subscriptions {
        subscriptions: left,
    } = left
    else {
        panic!("expected subscriptions: {left:?}");
    };
    let Response::Subscriptions {
        subscriptions: right,
    } = right
    else {
        panic!("expected subscriptions: {right:?}");
    };
    assert_eq!(left, right, "coalesced refreshes must return one snapshot");
    let entry = usage(&left, SubscriptionProvider::Claude);
    assert_eq!(entry.status, UsageStatus::Available);
    assert_eq!(entry.windows.len(), 1);
    assert_eq!(
        fixture.requests(),
        1,
        "refreshes during the slow probe must coalesce into that probe"
    );

    fixture.set_slow(false);
    fixture.set_mode(1);
    let failed = refresh(&client).await;
    let entry = usage(&failed, SubscriptionProvider::Claude);
    assert!(
        matches!(&entry.status, UsageStatus::Stale { message } if message == "Claude: rate limited (HTTP 429)"),
        "{:?}",
        entry.status
    );
    assert_eq!(entry.windows.len(), 1);
    let requests_after_429 = fixture.requests();
    assert_eq!(requests_after_429, 2);
    let backed_off = refresh(&client).await;
    assert_eq!(
        backed_off, failed,
        "refresh during backoff must acknowledge the retained snapshot"
    );
    assert_eq!(
        fixture.requests(),
        requests_after_429,
        "refresh during backoff must not run a probe"
    );
    server.shutdown().await;
}
