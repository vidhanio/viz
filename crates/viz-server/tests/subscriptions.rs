//! Subscription usage parser and service plumbing tests.

use std::{str::FromStr as _, time::Duration};

use tokio::sync::broadcast;
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use viz_protocol::{
    Event, Request, Response, SubscriptionProvider, SubscriptionUsage, UsageStatus, UsageWindow,
    UsageWindowKind,
};
use viz_server::subscriptions::{ProbedUsage, Subscriptions, UsageParser};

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

#[test]
fn claude_parses_top_level_windows_and_models() {
    let body = r#"{
        "five_hour": {"utilization": 37.5, "resets_at": "2026-12-16T12:00:00Z"},
        "seven_day": {"utilization": 62, "resets_at": 1800000000},
        "seven_day_sonnet": {"utilization": 5, "resets_at": null},
        "model_scoped": [
            {"display_name": "Fable", "utilization": 88.0, "resets_at": "2026-12-17T00:00:00Z"}
        ],
        "extra_usage": {
            "is_enabled": true,
            "used_credits": 250,
            "monthly_limit": 1000,
            "resets_at": "2027-01-01T00:00:00Z"
        },
        "future_unknown_field": {"ignored": true}
    }"#;
    let parsed = claude().parse(body).expect("parse Claude body");
    let ProbedUsage::Available { plan, windows } = parsed else {
        panic!("expected available Claude usage");
    };
    assert_eq!(plan, None);
    assert_eq!(windows.len(), 5);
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
    assert_eq!(windows[2].label, "Sonnet weekly");
    assert_eq!(windows[2].resets_at, None);
    assert_eq!(windows[3].label, "Fable");
    assert_eq!(windows[3].kind, UsageWindowKind::Weekly);
    assert!((windows[3].used_percent - 88.0).abs() < f32::EPSILON);
    assert_eq!(windows[4].kind, UsageWindowKind::Monthly);
    assert_eq!(windows[4].label, "monthly spend");
    assert!((windows[4].used_percent - 25.0).abs() < f32::EPSILON);
}

#[test]
fn claude_parses_statusline_rate_limits_and_rejects_shape_drift() {
    let body = r#"{
        "rate_limits": {
            "five_hour": {"used_percentage": 42.5, "resets_at": 1800000000},
            "seven_day": {"used_percentage": 75, "resets_at": null}
        }
    }"#;
    let ProbedUsage::Available { windows, .. } = claude().parse(body).expect("parse statusline")
    else {
        panic!("expected available Claude usage");
    };
    assert_eq!(windows.len(), 2);
    assert!((windows[0].used_percent - 42.5).abs() < f32::EPSILON);
    assert_eq!(windows[0].label, "5h");
    assert_eq!(windows[1].label, "weekly");
    assert_eq!(windows[1].resets_at, None);

    let drifted = r#"{"something_else": {"renamed_field": 10}}"#;
    assert!(
        claude()
            .parse(drifted)
            .expect_err("drifted shape must fail")
            .contains("no recognized windows")
    );
    claude()
        .parse("not json")
        .expect_err("invalid JSON must fail");
}

#[test]
fn codex_uses_codex_bucket_and_individual_limit() {
    let body = r#"{
        "rateLimitsByLimitId": {
            "codex": {
                "limitId": "codex",
                "planType": "plus",
                "primary": {"usedPercent": 34.0, "windowDurationMins": 300, "resetsAt": 1800000000},
                "secondary": {"usedPercent": 56.5, "windowDurationMins": 10080, "resetsAt": 1800604800},
                "individualLimit": {"remainingPercent": 80.0, "resetsAt": 1801209600}
            },
            "other-model": {
                "primary": {"usedPercent": 99.0, "windowDurationMins": 300}
            }
        }
    }"#;
    let ProbedUsage::Available { plan, windows } = codex().parse(body).expect("parse Codex body")
    else {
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
    assert_eq!(windows[2].kind, UsageWindowKind::Monthly);
    assert!((windows[2].used_percent - 20.0).abs() < f32::EPSILON);
}

#[test]
fn codex_parses_rpc_envelope_and_falls_back_by_plan() {
    let body = r#"{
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
        codex().parse(body).expect("parse Codex envelope")
    else {
        panic!("expected available Codex usage");
    };
    assert_eq!(plan.as_deref(), Some("go"));
    assert_eq!(windows.len(), 2);
    assert_eq!(windows[0].kind, UsageWindowKind::Monthly);
    assert_eq!(windows[0].label, "monthly");
    assert_eq!(windows[0].window_mins, None);
    assert_eq!(windows[1].kind, UsageWindowKind::Monthly);
    assert_eq!(windows[1].window_mins, Some(43_200));

    let unsupported = r#"{"jsonrpc": "2.0", "id": 2, "result": {"rateLimits": null}}"#;
    assert!(matches!(
        codex()
            .parse(unsupported)
            .expect("parse empty Codex result"),
        ProbedUsage::Unsupported { .. }
    ));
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
    let ProbedUsage::Available { windows, .. } =
        opencode().parse(body).expect("parse OpenCode body")
    else {
        panic!("expected available OpenCode usage");
    };
    assert_eq!(windows.len(), 3);
    assert_eq!(windows[0].label, "5h");
    assert_eq!(windows[0].kind, UsageWindowKind::Session);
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
    let ProbedUsage::Available { windows, .. } = opencode()
        .parse(limited)
        .expect("parse limited OpenCode body")
    else {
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
                            {"id": "gemini-5h", "name": "5-hour limit", "window": "5h", "remaining_fraction": 0.75, "reset_time": "2026-12-16T12:00:00Z"},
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
    assert!((windows[2].used_percent - 0.0).abs() < f32::EPSILON);

    let signed_out = r#"{"status": "UNAUTHENTICATED"}"#;
    assert!(matches!(
        antigravity().parse(signed_out).expect("parse signed out"),
        ProbedUsage::Unsupported { .. }
    ));
}

fn pushed_usage(label: &str, used_percent: f32) -> ProbedUsage {
    ProbedUsage::Available {
        plan: Some("max".to_owned()),
        windows: vec![UsageWindow {
            kind: UsageWindowKind::Session,
            label: label.to_owned(),
            used_percent,
            window_mins: Some(300),
            resets_at: Some(1_800_000_000_000),
        }],
    }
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
async fn service_push_merges_windows_and_broadcasts() {
    let (workspace, mut events) = broadcast::channel(16);
    let cancel = CancellationToken::new();
    let tasks = TaskTracker::new();
    let service = Subscriptions::spawn(Vec::new(), workspace, cancel.clone(), &tasks);
    assert_eq!(
        service.snapshot().await.expect("empty snapshot"),
        Vec::<SubscriptionUsage>::new()
    );

    service.push(SubscriptionProvider::Claude, pushed_usage("5h", 10.0));
    let first = next_subscriptions(&mut events).await;
    assert_eq!(first.len(), 1);
    let entry = &first[0];
    assert_eq!(entry.provider, SubscriptionProvider::Claude);
    assert_eq!(entry.plan.as_deref(), Some("max"));
    assert_eq!(entry.status, UsageStatus::Available);
    assert_eq!(entry.windows.len(), 1);
    assert_eq!(entry.windows[0].label, "5h");
    assert!(entry.checked_at.is_some());

    service.push(SubscriptionProvider::Claude, pushed_usage("weekly", 20.0));
    let merged = next_subscriptions(&mut events).await;
    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0].windows.len(), 2);
    assert_eq!(merged[0].windows[0].label, "5h");
    assert_eq!(merged[0].windows[1].label, "weekly");
    assert_eq!(service.snapshot().await.expect("snapshot"), merged);

    let refreshed = service.refresh().await.expect("refresh without providers");
    assert_eq!(refreshed, merged);
    let event = next_subscriptions(&mut events).await;
    assert_eq!(event, merged);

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
    assert_eq!(snapshot.subscriptions, Vec::<SubscriptionUsage>::new());

    let response = client
        .call(Request::SubscriptionsRefresh)
        .await
        .expect("refresh subscriptions");
    let Response::Subscriptions { subscriptions } = response else {
        panic!("expected subscriptions response, got {response:?}");
    };
    assert_eq!(subscriptions, Vec::<SubscriptionUsage>::new());
    let changed = next_subscriptions(&mut events).await;
    assert_eq!(changed, Vec::<SubscriptionUsage>::new());

    server.shutdown().await;
}
