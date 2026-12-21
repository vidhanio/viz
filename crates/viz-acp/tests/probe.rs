//! Bounded ACP probe coverage against the real `viz-mock-acp` fixture.

use std::{
    collections::BTreeMap,
    fs,
    path::Path,
    time::{Duration, Instant},
};

use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use viz_acp::{HarnessConfig, ProbeError, ProcessTracker, probe_harness, probe_model_thinking};
use viz_protocol::{HarnessCapabilities, Knowledge, OptionCategory, OptionKind, ThreadSettings};

const PATIENCE: Duration = Duration::from_secs(20);
const SETTLE: Duration = Duration::from_millis(20);

fn fixture(vars: &[(&str, &str)]) -> HarnessConfig {
    let args = vars
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .chain([viz_testkit::mock_acp_binary()
            .to_string_lossy()
            .into_owned()])
        .collect();
    HarnessConfig {
        name: None,
        command: "env".to_owned(),
        args,
        env: BTreeMap::new(),
        idle_timeout_secs: None,
        settings: ThreadSettings::default(),
    }
}

fn model_log(path: &Path) -> Vec<String> {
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

async fn wait_until(timeout: Duration, what: &str, mut check: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    loop {
        if check() {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn probe_harness_captures_capabilities_options_and_delete() {
    let cwd = TempDir::new().expect("probe cwd");
    let delete_log = cwd.path().join("delete.log");
    let delete_path = delete_log.to_string_lossy().into_owned();
    let config = fixture(&[
        ("VIZ_MOCK_ACP_DELETE_SESSION", "1"),
        ("VIZ_MOCK_ACP_DELETE_LOG", &delete_path),
    ]);
    let tracker = ProcessTracker::new();
    let cancel = CancellationToken::new();
    let snapshot = tokio::time::timeout(
        PATIENCE,
        probe_harness(&config, cwd.path(), &tracker, SETTLE, &cancel),
    )
    .await
    .expect("probe before timeout")
    .expect("probe succeeds");
    assert_eq!(
        snapshot.capabilities,
        HarnessCapabilities {
            load_session: true,
            delete_session: true,
            images: true,
            active_steer: false,
        }
    );
    assert_eq!(snapshot.default_model.as_deref(), Some("echo"));
    assert_eq!(
        snapshot.model_thinking.get("echo"),
        Some(&Knowledge::Unsupported)
    );
    let model = snapshot
        .options
        .iter()
        .find(|option| option.category == Some(OptionCategory::Model))
        .expect("model option");
    assert!(matches!(&model.kind, OptionKind::Select { value, choices }
            if value == "echo" && choices.iter().any(|choice| choice.value == "deep")));
    let deleted = fs::read_to_string(&delete_log).expect("delete log");
    assert!(
        deleted.trim().starts_with("echo-"),
        "probe deleted its session: {deleted:?}"
    );
    tracker.shutdown(Duration::from_secs(3)).await;
}

#[tokio::test]
async fn probe_harness_honors_the_configured_settle_window_for_late_updates() {
    let cwd = TempDir::new().expect("probe cwd");
    let config = fixture(&[("VIZ_MOCK_ACP_LATE_OPTIONS_MS", "200")]);
    let tracker = ProcessTracker::new();
    let cancel = CancellationToken::new();
    let snapshot = tokio::time::timeout(
        PATIENCE,
        probe_harness(
            &config,
            cwd.path(),
            &tracker,
            Duration::from_millis(600),
            &cancel,
        ),
    )
    .await
    .expect("probe before timeout")
    .expect("probe succeeds");
    let speed = snapshot
        .options
        .iter()
        .find(|option| option.id == "speed")
        .expect("speed option");
    assert!(
        matches!(&speed.kind, OptionKind::Select { value, .. } if value == "fast"),
        "a late update after 200ms is captured inside a 600ms window: {:?}",
        speed.kind
    );
    assert!(
        snapshot
            .commands
            .iter()
            .any(|command| command.name == "late-command"),
        "late commands are captured too: {:?}",
        snapshot.commands
    );
    tracker.shutdown(Duration::from_secs(3)).await;
}

#[tokio::test]
async fn probe_model_thinking_restores_the_original_model_on_success_and_error() {
    let cwd = TempDir::new().expect("probe cwd");
    let log = cwd.path().join("models.log");
    let log_path = log.to_string_lossy().into_owned();
    let config = fixture(&[("VIZ_MOCK_ACP_MODEL_LOG", &log_path)]);
    let tracker = ProcessTracker::new();
    let cancel = CancellationToken::new();

    let probe = tokio::time::timeout(
        PATIENCE,
        probe_model_thinking(&config, cwd.path(), &tracker, "deep", SETTLE, &cancel),
    )
    .await
    .expect("probe before timeout")
    .expect("deep probe succeeds");
    assert_eq!(probe.default_thinking.as_deref(), Some("high"));
    let Knowledge::Known(choices) = probe.knowledge else {
        panic!("expected known deep thinking choices, got {probe:?}");
    };
    let values: Vec<&str> = choices.iter().map(|choice| choice.value.as_str()).collect();
    assert_eq!(values, ["low", "high"]);
    assert_eq!(
        model_log(&log),
        ["deep", "echo"],
        "the probe restores the original model after reading deep's options"
    );

    fs::remove_file(&log).expect("reset model log");
    let error = tokio::time::timeout(
        PATIENCE,
        probe_model_thinking(&config, cwd.path(), &tracker, "nope", SETTLE, &cancel),
    )
    .await
    .expect("probe before timeout")
    .expect_err("unknown model switch fails");
    assert!(
        matches!(error, ProbeError::Unavailable(_)),
        "unknown model is an unavailable probe: {error:?}"
    );
    assert_eq!(
        model_log(&log),
        ["nope", "echo"],
        "the probe still attempts to restore the original model after a switch error"
    );
    tracker.shutdown(Duration::from_secs(3)).await;
}

#[tokio::test]
async fn probe_model_thinking_rejects_an_ignored_model_switch() {
    let cwd = TempDir::new().expect("probe cwd");
    let log = cwd.path().join("models.log");
    let log_path = log.to_string_lossy().into_owned();
    let ignore_once = cwd.path().join("ignore-model-switch");
    let ignore_path = ignore_once.to_string_lossy().into_owned();
    fs::write(&ignore_once, "").expect("arm ignore marker");
    let config = fixture(&[
        ("VIZ_MOCK_ACP_MODEL_LOG", &log_path),
        ("VIZ_MOCK_ACP_IGNORE_MODEL_SWITCH_ONCE", &ignore_path),
    ]);
    let tracker = ProcessTracker::new();
    let cancel = CancellationToken::new();
    let error = tokio::time::timeout(
        PATIENCE,
        probe_model_thinking(&config, cwd.path(), &tracker, "deep", SETTLE, &cancel),
    )
    .await
    .expect("probe before timeout")
    .expect_err("an ignored switch must not return thinking choices");
    assert!(
        matches!(error, ProbeError::Retryable(_)),
        "an ignored switch is a retryable discovery error: {error:?}"
    );
    assert!(!ignore_once.exists(), "the one-shot marker was consumed");
    assert_eq!(
        model_log(&log),
        ["deep", "echo"],
        "the probe still attempts restoration after an ignored switch"
    );
    tracker.shutdown(Duration::from_secs(3)).await;
}

#[tokio::test]
async fn cancelling_targeted_discovery_still_restores_the_model_and_cleans_up() {
    let cwd = TempDir::new().expect("probe cwd");
    let log = cwd.path().join("models.log");
    let log_path = log.to_string_lossy().into_owned();
    let delete_log = cwd.path().join("delete.log");
    let delete_path = delete_log.to_string_lossy().into_owned();
    let pid_file = cwd.path().join("probe.pid");
    let pid_path = pid_file.to_string_lossy().into_owned();
    let config = fixture(&[
        ("VIZ_MOCK_ACP_MODEL_LOG", &log_path),
        ("VIZ_MOCK_ACP_DELETE_SESSION", "1"),
        ("VIZ_MOCK_ACP_DELETE_LOG", &delete_path),
        ("VIZ_MOCK_ACP_PID_FILE", &pid_path),
    ]);
    let tracker = ProcessTracker::new();
    let cancel = CancellationToken::new();
    let mut probe = Some(Box::pin(probe_model_thinking(
        &config,
        cwd.path(),
        &tracker,
        "deep",
        Duration::from_secs(1),
        &cancel,
    )));
    tokio::select! {
        result = probe.as_mut().expect("probe future") => {
            panic!("probe finished before cancellation: {result:?}");
        }
        () = wait_until(PATIENCE, "the model switch request", || {
            model_log(&log).iter().any(|line| line == "deep")
        }) => {}
    }
    cancel.cancel();
    drop(probe.take());
    wait_until(PATIENCE, "forced model restoration", || {
        model_log(&log).iter().any(|line| line == "echo")
    })
    .await;
    wait_until(PATIENCE, "session/delete after cancellation", || {
        fs::read_to_string(&delete_log).is_ok_and(|text| text.trim().starts_with("echo-"))
    })
    .await;
    tracker.shutdown(Duration::from_secs(5)).await;
    assert_eq!(
        model_log(&log),
        ["deep", "echo"],
        "cancellation still forces restoration of the original model"
    );
    let pid: u32 = fs::read_to_string(&pid_file)
        .expect("probe pid file")
        .trim()
        .parse()
        .expect("probe pid");
    let raw = i32::try_from(pid).expect("pid fits i32");
    let pid = rustix::process::Pid::from_raw(raw).expect("nonzero pid");
    let result = rustix::process::test_kill_process(pid);
    assert!(
        matches!(result, Err(rustix::io::Errno::SRCH)),
        "cancelled probe process {raw} was not reaped: {result:?}"
    );
}

#[tokio::test]
async fn probe_model_thinking_verifies_the_restored_active_model() {
    let cwd = TempDir::new().expect("probe cwd");
    let log = cwd.path().join("models.log");
    let marker = cwd.path().join("ignore-model-switch-once");
    let log_path = log.to_string_lossy().into_owned();
    let marker_path = marker.to_string_lossy().into_owned();
    let config = fixture(&[
        ("VIZ_MOCK_ACP_MODEL_LOG", &log_path),
        ("VIZ_MOCK_ACP_IGNORE_MODEL_SWITCH_ONCE", &marker_path),
    ]);
    let tracker = ProcessTracker::new();
    let cancel = CancellationToken::new();
    let task = tokio::spawn({
        let config = config.clone();
        let cwd_path = cwd.path().to_path_buf();
        let tracker = tracker.clone();
        let cancel = cancel.clone();
        async move {
            probe_model_thinking(
                &config,
                &cwd_path,
                &tracker,
                "deep",
                Duration::from_millis(400),
                &cancel,
            )
            .await
        }
    });
    wait_until(PATIENCE, "the discovery model switch", || {
        model_log(&log).iter().any(|line| line == "deep")
    })
    .await;
    fs::write(&marker, "").expect("arm ignored restore");
    let error = tokio::time::timeout(PATIENCE, task)
        .await
        .expect("probe before timeout")
        .expect("join probe")
        .expect_err("an ignored restore must fail the probe");
    assert!(
        matches!(&error, ProbeError::Unavailable(message) if message.contains("did not confirm restoring")),
        "{error:?}"
    );
    assert_eq!(
        model_log(&log),
        ["deep", "echo"],
        "the probe attempted restoration and checked the active model"
    );
    assert!(!marker.exists(), "the restore marker was consumed");
    tracker.shutdown(Duration::from_secs(3)).await;
}

#[tokio::test]
async fn dropping_a_probe_future_cancels_and_reaps_the_probe_process() {
    let cwd = TempDir::new().expect("probe cwd");
    let gate = cwd.path().join("open-gate");
    let pid_file = cwd.path().join("probe.pid");
    let gate_path = gate.to_string_lossy().into_owned();
    let pid_path = pid_file.to_string_lossy().into_owned();
    let config = fixture(&[
        ("VIZ_MOCK_ACP_NEW_SESSION_GATE", &gate_path),
        ("VIZ_MOCK_ACP_PID_FILE", &pid_path),
    ]);
    let tracker = ProcessTracker::new();
    let cancel = CancellationToken::new();
    let mut probe = Some(Box::pin(probe_harness(
        &config,
        cwd.path(),
        &tracker,
        SETTLE,
        &cancel,
    )));
    tokio::select! {
        result = probe.as_mut().expect("probe future") => {
            panic!("probe finished while its new session gate was closed: {result:?}");
        }
        () = wait_until(PATIENCE, "the gated probe process", || pid_file.exists()) => {}
    }
    drop(probe.take());
    tracker.shutdown(Duration::from_secs(3)).await;
    let pid: u32 = fs::read_to_string(&pid_file)
        .expect("probe pid file")
        .trim()
        .parse()
        .expect("probe pid");
    let raw = i32::try_from(pid).expect("pid fits i32");
    let pid = rustix::process::Pid::from_raw(raw).expect("nonzero pid");
    let result = rustix::process::test_kill_process(pid);
    assert!(
        matches!(result, Err(rustix::io::Errno::SRCH)),
        "dropped probe process {raw} was not reaped: {result:?}"
    );
}
