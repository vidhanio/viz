//! Subscription usage parser, diagnostics, env, and service plumbing tests.

use std::{collections::BTreeMap, str::FromStr as _, time::Duration};

use serde_json::json;
use tokio::sync::broadcast;
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use viz_acp::HarnessConfig;
use viz_config::Secret;
use viz_protocol::{
    Event, Request, Response, SubscriptionProvider, SubscriptionUsage, UsageStatus, UsageWindow,
    UsageWindowKind,
};
use viz_server::subscriptions::{
    ProbeDiagnostic, ProbedUsage, Subscriptions, UnsupportedReason, UsageParser, apply_probe,
};

const fn claude() -> UsageParser {
    UsageParser::new(SubscriptionProvider::Claude)
}
const fn codex() -> UsageParser {
    UsageParser::new(SubscriptionProvider::OpenAi)
}
const fn opencode() -> UsageParser {
    UsageParser::new(SubscriptionProvider::OpenCode)
}
const fn antigravity() -> UsageParser {
    UsageParser::new(SubscriptionProvider::Antigravity)
}

fn claude_usage() -> SubscriptionUsage {
    SubscriptionUsage {
        provider: SubscriptionProvider::Claude,
        plan: Some("max".into()),
        status: UsageStatus::Available,
        windows: vec![UsageWindow {
            kind: UsageWindowKind::Session,
            label: "5h".into(),
            used_percent: 10.0,
            window_mins: Some(300),
            resets_at: Some(1_800_000_000_000),
        }],
        checked_at: Some(1_700_000_000_000),
    }
}

#[test]
fn claude_parses_top_level_windows() {
    let body = r#"{
        "five_hour": {"utilization": 37.5, "resets_at": "2026-12-16T12:00:00Z"},
        "seven_day": {"utilization": 62, "resets_at": 1800000000},
        "seven_day_sonnet": {"utilization": 5, "resets_at": null},
        "model_scoped": [{"display_name": "Fable", "utilization": 88.0}],
        "extra_usage": {"is_enabled": true, "used_credits": 250, "monthly_limit": 1000},
        "future_unknown_field": {"ignored": true}
    }"#;
    let ProbedUsage::Available { plan, windows } = claude().parse(body).expect("parse Claude")
    else {
        panic!("expected available Claude usage");
    };
    assert_eq!(plan, None);
    assert_eq!(windows.len(), 5);
    assert_eq!(windows[2].label, "Sonnet weekly");
    assert_eq!(windows[3].label, "Fable");
    assert_eq!(windows[4].label, "monthly spend");
    assert!((windows[4].used_percent - 25.0).abs() < f32::EPSILON);
    assert_eq!(windows[0].kind, UsageWindowKind::Session);
    assert_eq!(windows[0].label, "5h");
    assert_eq!(windows[0].window_mins, Some(300));
    assert!((windows[0].used_percent - 37.5).abs() < f32::EPSILON);
    assert_eq!(
        windows[0].resets_at,
        Some(
            jiff::Timestamp::from_str("2026-12-16T12:00:00Z")
                .expect("timestamp")
                .as_millisecond()
        )
    );
    assert_eq!(windows[1].kind, UsageWindowKind::Weekly);
    assert_eq!(windows[1].window_mins, Some(10_080));
    assert_eq!(windows[1].resets_at, Some(1_800_000_000_000));
}

#[test]
fn claude_parses_nested_limits_and_tolerates_malformed_optional_window() {
    let body = r#"{
        "rate_limits": {
            "five_hour": {"used_percentage": 42.5, "resets_at": 1800000000},
            "seven_day": "not an object"
        }
    }"#;
    let ProbedUsage::Available { windows, .. } = claude().parse(body).expect("parse windows")
    else {
        panic!("expected available Claude usage");
    };
    assert_eq!(windows.len(), 1);
    assert!((windows[0].used_percent - 42.5).abs() < f32::EPSILON);
    assert_eq!(windows[0].label, "5h");

    let drifted = r#"{"something_else": {"renamed_field": 10}}"#;
    assert_eq!(
        claude().parse(drifted).expect_err("drifted shape fails"),
        ProbeDiagnostic::UNKNOWN_SHAPE
    );
    assert_eq!(
        claude().parse("not json").expect_err("invalid JSON fails"),
        ProbeDiagnostic::INVALID_RESPONSE
    );
}

#[test]
fn codex_uses_codex_bucket_and_falls_back_by_plan() {
    let body = r#"{
        "rateLimitsByLimitId": {
            "codex": {
                "planType": "plus",
                "primary": {"usedPercent": 34.0, "windowDurationMins": 300, "resetsAt": 1800000000},
                "secondary": {"usedPercent": 56.5, "windowDurationMins": 10080, "resetsAt": 1800604800},
                "individualLimit": {"remainingPercent": 80.0, "resetsAt": 1801209600}
            },
            "other-model": {"primary": {"usedPercent": 99.0, "windowDurationMins": 300}}
        }
    }"#;
    let ProbedUsage::Available { plan, windows } = codex().parse(body).expect("parse Codex") else {
        panic!("expected available Codex usage");
    };
    assert_eq!(plan.as_deref(), Some("plus"));
    assert_eq!(windows.len(), 3);
    assert_eq!(windows[0].label, "5h");
    assert_eq!(windows[0].kind, UsageWindowKind::Session);
    assert_eq!(windows[0].window_mins, Some(300));
    assert_eq!(windows[0].resets_at, Some(1_800_000_000_000));
    assert_eq!(windows[1].label, "weekly");
    assert_eq!(windows[1].kind, UsageWindowKind::Weekly);
    assert_eq!(windows[1].window_mins, Some(10_080));
    assert_eq!(windows[2].label, "monthly credit limit");
    assert!((windows[2].used_percent - 20.0).abs() < f32::EPSILON);

    let envelope = r#"{
        "jsonrpc": "2.0",
        "id": 2,
        "result": {
            "rateLimits": {
                "planType": "go",
                "primary": {"usedPercent": 10},
                "secondary": {"usedPercent": 20, "windowDurationMins": 43200, "resetsAt": 1800000000}
            },
            "rateLimitsByLimitId": {}
        }
    }"#;
    let ProbedUsage::Available { plan, windows } =
        codex().parse(envelope).expect("parse Codex envelope")
    else {
        panic!("expected available Codex usage");
    };
    assert_eq!(plan.as_deref(), Some("go"));
    assert_eq!(windows.len(), 2);
    assert_eq!(windows[0].kind, UsageWindowKind::Monthly);
    assert_eq!(windows[1].window_mins, Some(43_200));

    let drifted = r#"{"jsonrpc": "2.0", "id": 2, "result": {"rateLimits": null}}"#;
    assert_eq!(
        codex()
            .parse(drifted)
            .expect_err("no bucket is shape drift"),
        ProbeDiagnostic::UNKNOWN_SHAPE
    );
}

#[test]
fn codex_account_read_uses_object_parameters() {
    let params = UsageParser::codex_account_params();
    assert!(params.is_object(), "GetAccountParams must be an object");
    assert_eq!(params, json!({}));
}

#[test]
fn opencode_maps_windows_and_rate_limits() {
    let body = r#"{
        "usage": {
            "rolling": {"status": "ok", "percent": 12.5, "resetsAt": "2026-12-16T12:00:00Z"},
            "weekly": {"status": "rate-limited", "percent": 40, "resetsAt": "2026-12-20T00:00:00Z"},
            "monthly": {"status": "ok", "percent": 130, "resetsAt": null}
        }
    }"#;
    let ProbedUsage::Available { windows, .. } = opencode().parse(body).expect("parse OpenCode")
    else {
        panic!("expected available OpenCode usage");
    };
    assert_eq!(windows.len(), 3);
    assert_eq!(windows[0].label, "5h");
    assert_eq!(windows[0].window_mins, Some(300));
    assert!((windows[0].used_percent - 12.5).abs() < f32::EPSILON);
    assert_eq!(
        windows[0].resets_at,
        Some(
            jiff::Timestamp::from_str("2026-12-16T12:00:00Z")
                .expect("timestamp")
                .as_millisecond()
        )
    );
    assert_eq!(windows[1].label, "weekly");
    assert!((windows[1].used_percent - 100.0).abs() < f32::EPSILON);
    assert_eq!(windows[2].label, "monthly");
    assert_eq!(windows[2].kind, UsageWindowKind::Monthly);
    assert!((windows[2].used_percent - 100.0).abs() < f32::EPSILON);

    let limited = r#"{"usage": {"rolling": {"limited": true, "percent": 5}}}"#;
    let ProbedUsage::Available { windows, .. } = opencode().parse(limited).expect("limited") else {
        panic!("expected available OpenCode usage");
    };
    assert_eq!(windows.len(), 1);
    assert!((windows[0].used_percent - 100.0).abs() < f32::EPSILON);
}

#[test]
fn antigravity_maps_groups_remaining_fraction_and_omits_epoch_resets() {
    let body = r#"{
        "status": "SUCCESS",
        "command": {
            "name": "usage",
            "data": {
                "groups": [
                    {
                        "name": "Gemini",
                        "buckets": [
                            {"id": "gemini-5h", "window": "5h", "remaining_fraction": 0.75, "reset_time": "2026-12-16T12:00:00Z"},
                            {"id": "gemini-weekly", "window": "weekly", "remaining_fraction": 0.25, "reset_time": "1970-01-01T00:00:00Z"}
                        ]
                    },
                    {
                        "name": "Claude and GPT",
                        "buckets": [
                            {"id": "other", "window": "daily", "remaining_fraction": 1.5, "reset_time": null}
                        ]
                    }
                ]
            }
        }
    }"#;
    let ProbedUsage::Available { windows, .. } =
        antigravity().parse(body).expect("parse agy usage")
    else {
        panic!("expected available Antigravity usage");
    };
    assert_eq!(windows.len(), 3);
    assert_eq!(windows[0].label, "Gemini 5h");
    assert_eq!(windows[0].kind, UsageWindowKind::Session);
    assert!((windows[0].used_percent - 25.0).abs() < f32::EPSILON);
    assert_eq!(
        windows[0].resets_at,
        Some(
            jiff::Timestamp::from_str("2026-12-16T12:00:00Z")
                .expect("timestamp")
                .as_millisecond()
        )
    );
    assert_eq!(windows[1].label, "Gemini weekly");
    assert_eq!(windows[1].kind, UsageWindowKind::Weekly);
    assert_eq!(windows[1].resets_at, None);
    assert_eq!(windows[2].label, "Claude and GPT daily");
    assert_eq!(windows[2].kind, UsageWindowKind::Other);

    let signed_out = r#"{"status": "UNAUTHENTICATED"}"#;
    let ProbedUsage::Unsupported { reason } = antigravity().parse(signed_out).expect("signed out")
    else {
        panic!("expected unsupported");
    };
    assert_eq!(reason, UnsupportedReason::SIGN_IN_REQUIRED);
}

#[test]
fn unknown_shape_and_sensitive_diagnostics_keep_stale_windows_safe() {
    let previous = claude_usage();
    let shape = claude()
        .parse(r#"{"component": {"renamed": true}}"#)
        .expect_err("shape drift is an error");
    assert_eq!(shape, ProbeDiagnostic::UNKNOWN_SHAPE);
    let stale = apply_probe(Some(&previous), SubscriptionProvider::Claude, Err(shape));
    let UsageStatus::Stale { message } = &stale.status else {
        panic!("last-good windows must become stale");
    };
    assert_eq!(stale.windows, previous.windows);
    assert_eq!(stale.plan, previous.plan);
    assert_eq!(stale.checked_at, previous.checked_at);
    assert!(message.contains("unrecognized response"));

    let sensitive = "Bearer sk-ant-DO-NOT-LEAK";
    let rpc =
        format!(r#"{{"jsonrpc":"2.0","id":2,"error":{{"code":-32603,"message":"{sensitive}"}}}}"#);
    let error = codex().parse(&rpc).expect_err("RPC error");
    assert_eq!(error, ProbeDiagnostic::Rpc(Some(-32603)));
    let stale = apply_probe(Some(&previous), SubscriptionProvider::OpenAi, Err(error));
    let UsageStatus::Stale { message } = stale.status else {
        panic!("expected stale status");
    };
    assert!(!message.contains(sensitive));
    assert!(!message.contains("DO-NOT-LEAK"));

    let signed_out = format!(r#"{{"status":"UNAUTHENTICATED {sensitive}"}}"#);
    let ProbedUsage::Unsupported { reason } = antigravity().parse(&signed_out).expect("signed out")
    else {
        panic!("expected unsupported");
    };
    assert!(!reason.message().contains(sensitive));
    let failed = format!(r#"{{"status":"FAILED {sensitive}"}}"#);
    let error = antigravity().parse(&failed).expect_err("failed status");
    assert!(
        !error
            .message(SubscriptionProvider::Antigravity)
            .contains(sensitive)
    );
}

async fn next_subscriptions(receiver: &mut broadcast::Receiver<Event>) -> Vec<SubscriptionUsage> {
    loop {
        let event = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
            .await
            .expect("event before timeout")
            .expect("event channel open");
        if let Event::SubscriptionsChanged { subscriptions } = event {
            return subscriptions;
        }
    }
}

#[tokio::test]
async fn service_refresh_without_providers_uses_watch_snapshot() {
    let (workspace, mut events) = broadcast::channel(16);
    let cancel = CancellationToken::new();
    let tasks = TaskTracker::new();
    let service = Subscriptions::spawn(&BTreeMap::new(), workspace, cancel.clone(), &tasks);
    assert_eq!(service.snapshot(), Vec::new());
    let refreshed = service.refresh().await.expect("refresh without providers");
    assert_eq!(refreshed, Vec::new());
    assert_eq!(next_subscriptions(&mut events).await, Vec::new());
    cancel.cancel();
    tasks.close();
    tasks.wait().await;
}

#[tokio::test]
async fn probe_uses_harness_env_overrides_without_real_credentials() {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = dir.path().join("home");
    let claude_config = dir.path().join("claude");
    std::fs::create_dir(&home).expect("create home");
    std::fs::create_dir(&claude_config).expect("create claude config");
    let home_file = dir.path().join("home.path");
    let claude_file = dir.path().join("claude.path");
    std::fs::write(&home_file, home.to_str().expect("home UTF-8")).expect("write home path");
    std::fs::write(
        &claude_file,
        claude_config.to_str().expect("claude path UTF-8"),
    )
    .expect("write claude path");
    let harness = HarnessConfig {
        name: None,
        command: "claude".into(),
        args: Vec::new(),
        env: BTreeMap::from([
            ("HOME".into(), Secret::File { file: home_file }),
            (
                "CLAUDE_CONFIG_DIR".into(),
                Secret::File { file: claude_file },
            ),
        ]),
        model: None,
        effort: None,
        permissions: viz_protocol::PermissionPolicy::default(),
    };
    let harnesses = BTreeMap::from([("claude".to_owned(), harness)]);
    let (workspace, _events) = broadcast::channel(4);
    let cancel = CancellationToken::new();
    let tasks = TaskTracker::new();
    let service = Subscriptions::spawn(&harnesses, workspace, cancel.clone(), &tasks);
    let snapshot = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let snapshot = service.snapshot();
            if snapshot.first().is_some_and(|entry| {
                !matches!(
                    entry.status,
                    UsageStatus::Unavailable { .. } | UsageStatus::Available
                )
            }) {
                return snapshot;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("probe finishes");
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[0].provider, SubscriptionProvider::Claude);
    assert!(matches!(
        snapshot[0].status,
        UsageStatus::Unsupported { .. }
    ));
    cancel.cancel();
    tasks.close();
    tasks.wait().await;
}

struct Sandbox {
    _dir: tempfile::TempDir,
    config: std::path::PathBuf,
    socket: std::path::PathBuf,
}
impl Sandbox {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("temporary directory");
        let root = dir.path();
        let socket = root.join("run/rpc.sock");
        let state = root.join("state");
        let config = root.join("config.toml");
        let text = format!(
            "[server]\nenvironment = \"test\"\nsocket = {:?}\nstate_dir = {:?}\n",
            socket.to_str().expect("socket UTF-8"),
            state.to_str().expect("state UTF-8"),
        );
        std::fs::write(&config, text).expect("write config");
        Self {
            _dir: dir,
            config,
            socket,
        }
    }
}

#[tokio::test]
async fn server_snapshot_and_refresh_event_without_providers() {
    let sandbox = Sandbox::new();
    let server = viz_server::Server::start(Some(&sandbox.config))
        .await
        .expect("start server");
    let client = viz_rpc::Client::connect_unix(&sandbox.socket)
        .await
        .expect("connect client");
    let mut events = client.subscribe_events().expect("event stream");
    let Response::WorkspaceSnapshot(snapshot) = client
        .call(Request::WorkspaceSnapshot)
        .await
        .expect("workspace snapshot")
    else {
        panic!("expected workspace snapshot");
    };
    assert_eq!(snapshot.subscriptions, Vec::new());
    let response = client
        .call(Request::SubscriptionsRefresh)
        .await
        .expect("refresh subscriptions");
    let Response::Subscriptions { subscriptions } = response else {
        panic!("expected subscriptions response, got {response:?}");
    };
    assert_eq!(subscriptions, Vec::new());
    assert_eq!(next_subscriptions(&mut events).await, Vec::new());
    server.shutdown().await;
}
