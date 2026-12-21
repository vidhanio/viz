//! Bounded ACP probe coverage against the real `viz-mock-acp` fixture.

use std::{collections::BTreeMap, fs, path::Path, time::Duration};

use tempfile::TempDir;
use viz_acp::{HarnessConfig, ProbeError, ProcessTracker, probe_harness, probe_model_thinking};
use viz_protocol::{HarnessCapabilities, Knowledge, OptionCategory, OptionKind, ThreadSettings};

const PATIENCE: Duration = Duration::from_secs(20);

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
    let snapshot = tokio::time::timeout(
        PATIENCE,
        probe_harness(&config, cwd.path(), &tracker, Duration::from_millis(50)),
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
async fn probe_model_thinking_restores_the_original_model_on_success_and_error() {
    let cwd = TempDir::new().expect("probe cwd");
    let log = cwd.path().join("models.log");
    let log_path = log.to_string_lossy().into_owned();
    let config = fixture(&[("VIZ_MOCK_ACP_MODEL_LOG", &log_path)]);
    let tracker = ProcessTracker::new();

    let knowledge = tokio::time::timeout(
        PATIENCE,
        probe_model_thinking(&config, cwd.path(), &tracker, "deep"),
    )
    .await
    .expect("probe before timeout")
    .expect("deep probe succeeds");
    let Knowledge::Known(choices) = knowledge else {
        panic!("expected known deep thinking choices, got {knowledge:?}");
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
        probe_model_thinking(&config, cwd.path(), &tracker, "nope"),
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
