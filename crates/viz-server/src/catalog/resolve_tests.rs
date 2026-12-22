//! Unit tests for catalog admission resolution.

use std::collections::BTreeSet;

use tokio_util::{sync::CancellationToken, task::TaskTracker};
use viz_acp::{HarnessConfig, ProcessTracker};
use viz_protocol::{
    ErrorCode, HarnessCapabilities, HarnessInfo, HarnessProbeState, OptionCategory, OptionChoice,
    OptionKind, RpcError, ThreadSettings,
};

use super::{super::HarnessCatalog, *};

fn choice(value: &str) -> OptionChoice {
    OptionChoice {
        value: value.to_owned(),
        name: value.to_owned(),
        description: None,
        group: None,
    }
}

fn select(
    id: &str,
    category: Option<OptionCategory>,
    current: &str,
    values: &[&str],
) -> HarnessOption {
    HarnessOption {
        id: id.to_owned(),
        name: id.to_owned(),
        description: None,
        category,
        kind: OptionKind::Select {
            value: current.to_owned(),
            choices: values.iter().map(|value| choice(value)).collect(),
        },
    }
}

fn boolean(id: &str, current: bool) -> HarnessOption {
    HarnessOption {
        id: id.to_owned(),
        name: id.to_owned(),
        description: None,
        category: None,
        kind: OptionKind::Boolean { value: current },
    }
}

fn entry() -> HarnessEntry {
    HarnessEntry {
        info: HarnessInfo {
            id: "echo".to_owned(),
            name: "Echo".to_owned(),
            default: true,
            options: vec![
                select(
                    "mode",
                    Some(OptionCategory::Mode),
                    "full-access",
                    &["ask", "full-access"],
                ),
                select(
                    "model",
                    Some(OptionCategory::Model),
                    "echo",
                    &["echo", "deep"],
                ),
                select(
                    "speed",
                    Some(OptionCategory::Other("speed".to_owned())),
                    "standard",
                    &["standard", "fast"],
                ),
                boolean("verbose", false),
            ],
            commands: Vec::new(),
            probe_state: HarnessProbeState::Ready,
            capabilities: HarnessCapabilities::default(),
            model_thinking: BTreeMap::from([
                ("echo".to_owned(), Knowledge::Unsupported),
                (
                    "deep".to_owned(),
                    Knowledge::Known(vec![choice("low"), choice("high")]),
                ),
            ]),
        },
        default_model: Some("echo".to_owned()),
        model_default_thinking: BTreeMap::new(),
        model_default_probed: BTreeSet::new(),
        has_ready: true,
        epoch: 0,
    }
}

fn settings(
    model: Option<&str>,
    thinking: Option<&str>,
    options: BTreeMap<String, OptionValue>,
) -> ThreadSettings {
    ThreadSettings {
        model: model.map(str::to_owned),
        thinking: thinking.map(str::to_owned),
        options,
    }
}

fn catalog() -> HarnessCatalog {
    let config = HarnessConfig {
        name: Some("Echo".to_owned()),
        command: "true".to_owned(),
        args: Vec::new(),
        env: BTreeMap::new(),
        idle_timeout_secs: None,
        settings: ThreadSettings::default(),
    };
    HarnessCatalog::new(
        BTreeMap::from([("echo".to_owned(), config)]),
        Some("echo".to_owned()),
        std::path::PathBuf::from("/tmp/probe"),
        tokio::sync::broadcast::channel(1).0,
        ProcessTracker::new(),
        CancellationToken::new(),
        TaskTracker::new(),
        super::super::CatalogTiming::default(),
    )
}

#[test]
fn admits_effective_settings_over_harness_defaults() {
    let defaults = settings(
        Some("deep"),
        Some("low"),
        BTreeMap::from([("verbose".to_owned(), OptionValue::Boolean(true))]),
    );
    let desired = settings(
        None,
        Some("high"),
        BTreeMap::from([("speed".to_owned(), OptionValue::Select("fast".to_owned()))]),
    );
    let Resolution::Admitted(resolved) =
        resolve_entry("echo", &defaults, &entry(), &desired).expect("valid settings")
    else {
        panic!("expected admitted settings");
    };
    assert_eq!(resolved.harness_id(), "echo");
    assert_eq!(resolved.settings().model.as_deref(), Some("deep"));
    assert_eq!(resolved.settings().thinking.as_deref(), Some("high"));
    assert_eq!(
        resolved.settings().options.get("speed"),
        Some(&OptionValue::Select("fast".to_owned()))
    );
    assert_eq!(
        resolved.settings().options.get("verbose"),
        Some(&OptionValue::Boolean(true))
    );
    assert!(!resolved.settings().options.contains_key("model"));
    assert!(!resolved.settings().options.contains_key("mode"));
    assert_eq!(resolved.into_parts().0, "echo");
}

#[test]
fn empty_settings_admit_the_harness_default_model() {
    let Resolution::Admitted(resolved) = resolve_entry(
        "echo",
        &ThreadSettings::default(),
        &entry(),
        &ThreadSettings::default(),
    )
    .expect("default model is admitted") else {
        panic!("expected admitted settings");
    };
    assert_eq!(resolved.settings().model.as_deref(), Some("echo"));
    assert_eq!(resolved.settings().thinking, None);
    assert_eq!(
        resolved.settings().options.get("speed"),
        Some(&OptionValue::Select("standard".to_owned()))
    );
    assert_eq!(
        resolved.settings().options.get("verbose"),
        Some(&OptionValue::Boolean(false))
    );
    assert!(!resolved.settings().options.contains_key("model"));
    assert!(!resolved.settings().options.contains_key("mode"));
}

#[test]
fn advertised_default_thinking_is_materialized_when_applicable() {
    let mut entry = entry();
    entry.info.options.push(HarnessOption {
        id: "effort".to_owned(),
        name: "Effort".to_owned(),
        description: None,
        category: Some(OptionCategory::ThoughtLevel),
        kind: OptionKind::Select {
            value: "high".to_owned(),
            choices: vec![choice("low"), choice("high")],
        },
    });
    entry.default_model = Some("deep".to_owned());
    entry.info.model_thinking = BTreeMap::from([(
        "deep".to_owned(),
        Knowledge::Known(vec![choice("low"), choice("high")]),
    )]);
    entry
        .model_default_thinking
        .insert("deep".to_owned(), "high".to_owned());
    let Resolution::Admitted(resolved) = resolve_entry(
        "echo",
        &ThreadSettings::default(),
        &entry,
        &ThreadSettings::default(),
    )
    .expect("default thinking is admitted") else {
        panic!("expected admitted settings");
    };
    assert_eq!(resolved.settings().model.as_deref(), Some("deep"));
    assert_eq!(resolved.settings().thinking.as_deref(), Some("high"));
    assert!(!resolved.settings().options.contains_key("effort"));

    entry.default_model = Some("echo".to_owned());
    let desired = settings(Some("deep"), None, BTreeMap::new());
    let Resolution::Admitted(cleared) =
        resolve_entry("echo", &ThreadSettings::default(), &entry, &desired)
            .expect("non-default model thinking default is admitted")
    else {
        panic!("expected admitted settings");
    };
    assert_eq!(cleared.settings().model.as_deref(), Some("deep"));
    assert_eq!(cleared.settings().thinking.as_deref(), Some("high"));
}

#[test]
fn selections_reject_unknown_models_and_offered_choices() {
    let desired = settings(Some("nope"), None, BTreeMap::new());
    let error = resolve_entry("echo", &ThreadSettings::default(), &entry(), &desired)
        .expect_err("unknown model");
    assert_eq!(error.field(), Some("model"));
    assert_eq!(error.offered(), ["echo", "deep"]);
    assert_eq!(
        RpcError::from(error).code,
        ErrorCode::InvalidInput,
        "invalid model is an input error"
    );

    let mut no_model = entry();
    no_model.info.options.retain(|option| option.id != "model");
    let error = resolve_entry(
        "echo",
        &ThreadSettings::default(),
        &no_model,
        &settings(Some("echo"), None, BTreeMap::new()),
    )
    .expect_err("missing model option");
    assert_eq!(error.field(), Some("model"));
    assert!(error.reason().contains("does not offer model selection"));
    assert_eq!(error.offered(), &[] as &[String]);
}

#[test]
fn known_thinking_requires_a_valid_choice() {
    let Resolution::Admitted(resolved) = resolve_entry(
        "echo",
        &ThreadSettings::default(),
        &entry(),
        &settings(Some("deep"), Some("high"), BTreeMap::new()),
    )
    .expect("high is a valid deep thinking level") else {
        panic!("expected admitted settings");
    };
    assert_eq!(resolved.settings().thinking.as_deref(), Some("high"));

    let error = resolve_entry(
        "echo",
        &ThreadSettings::default(),
        &entry(),
        &settings(Some("deep"), Some("bogus"), BTreeMap::new()),
    )
    .expect_err("bogus thinking level");
    assert_eq!(error.field(), Some("thinking"));
    assert_eq!(error.offered(), ["low", "high"]);
    assert_eq!(RpcError::from(error).code, ErrorCode::InvalidInput);
}

#[test]
fn unsupported_thinking_is_rejected_without_discovery() {
    let error = resolve_entry(
        "echo",
        &ThreadSettings::default(),
        &entry(),
        &settings(Some("echo"), Some("high"), BTreeMap::new()),
    )
    .expect_err("echo does not support thinking");
    assert_eq!(error.field(), Some("thinking"));
    assert!(error.reason().contains("does not offer thinking levels"));
    assert_eq!(error.offered(), &[] as &[String]);

    let error = resolve_entry(
        "echo",
        &ThreadSettings::default(),
        &entry(),
        &settings(None, Some("high"), BTreeMap::new()),
    )
    .expect_err("default model is echo and unsupported");
    assert_eq!(error.field(), Some("thinking"));
}

#[test]
fn unknown_thinking_requests_targeted_discovery() {
    let mut absent = entry();
    let _removed = absent.info.model_thinking.remove("deep");
    match resolve_entry(
        "echo",
        &ThreadSettings::default(),
        &absent,
        &settings(Some("deep"), Some("high"), BTreeMap::new()),
    )
    .expect("unknown thinking needs discovery")
    {
        Resolution::NeedsDiscovery {
            harness_id,
            model,
            discovery,
        } => {
            assert_eq!(discovery, DiscoveryKind::ThinkingChoices);
            assert_eq!(harness_id, "echo");
            assert_eq!(model, "deep");
        }
        Resolution::Admitted(_) => panic!("expected discovery"),
    }

    let mut unknown = entry();
    let _previous = unknown
        .info
        .model_thinking
        .insert("deep".to_owned(), Knowledge::Unknown);
    assert!(matches!(
        resolve_entry(
            "echo",
            &ThreadSettings::default(),
            &unknown,
            &settings(Some("deep"), Some("low"), BTreeMap::new()),
        )
        .expect("unknown knowledge needs discovery"),
        Resolution::NeedsDiscovery { .. }
    ));
}

#[test]
fn custom_options_validate_existence_kind_and_value() {
    let mut desired = settings(
        None,
        None,
        BTreeMap::from([("speed".to_owned(), OptionValue::Select("fast".to_owned()))]),
    );
    assert!(matches!(
        resolve_entry("echo", &ThreadSettings::default(), &entry(), &desired)
            .expect("valid option"),
        Resolution::Admitted(_)
    ));

    desired = settings(
        None,
        None,
        BTreeMap::from([("nope".to_owned(), OptionValue::Boolean(true))]),
    );
    let error = resolve_entry("echo", &ThreadSettings::default(), &entry(), &desired)
        .expect_err("unknown option");
    assert_eq!(error.field(), Some("options.nope"));
    assert!(error.offered().contains(&"speed".to_owned()));
    assert!(error.offered().contains(&"verbose".to_owned()));
    assert!(!error.offered().contains(&"model".to_owned()));
    assert!(!error.offered().contains(&"mode".to_owned()));
    assert!(!error.offered().contains(&"thinking".to_owned()));

    desired = settings(
        None,
        None,
        BTreeMap::from([("speed".to_owned(), OptionValue::Select("warp".to_owned()))]),
    );
    let error = resolve_entry("echo", &ThreadSettings::default(), &entry(), &desired)
        .expect_err("unknown select choice");
    assert_eq!(error.field(), Some("options.speed"));
    assert_eq!(error.offered(), ["standard", "fast"]);

    desired = settings(
        None,
        None,
        BTreeMap::from([("verbose".to_owned(), OptionValue::Select("yes".to_owned()))]),
    );
    let error = resolve_entry("echo", &ThreadSettings::default(), &entry(), &desired)
        .expect_err("kind mismatch");
    assert_eq!(error.field(), Some("options.verbose"));
    assert_eq!(error.offered(), ["true", "false"]);

    desired = settings(
        None,
        None,
        BTreeMap::from([("speed".to_owned(), OptionValue::Boolean(true))]),
    );
    let error = resolve_entry("echo", &ThreadSettings::default(), &entry(), &desired)
        .expect_err("kind mismatch");
    assert_eq!(error.field(), Some("options.speed"));
    assert_eq!(error.offered(), ["standard", "fast"]);

    desired = settings(
        None,
        None,
        BTreeMap::from([("verbose".to_owned(), OptionValue::Boolean(true))]),
    );
    assert!(matches!(
        resolve_entry("echo", &ThreadSettings::default(), &entry(), &desired)
            .expect("boolean option"),
        Resolution::Admitted(_)
    ));
}

#[test]
fn mode_options_are_rejected_as_generic_options() {
    let desired = settings(
        None,
        None,
        BTreeMap::from([(
            "mode".to_owned(),
            OptionValue::Select("full-access".to_owned()),
        )]),
    );
    let error = resolve_entry("echo", &ThreadSettings::default(), &entry(), &desired)
        .expect_err("mode by id");
    assert_eq!(error.field(), Some("options.mode"));
    assert!(error.reason().contains("mode options"));

    let mut categorized = entry();
    categorized.info.options.push(select(
        "access",
        Some(OptionCategory::Mode),
        "ask",
        &["ask", "full-access"],
    ));
    let desired = settings(
        None,
        None,
        BTreeMap::from([(
            "access".to_owned(),
            OptionValue::Select("full-access".to_owned()),
        )]),
    );
    let error = resolve_entry("echo", &ThreadSettings::default(), &categorized, &desired)
        .expect_err("mode by category");
    assert_eq!(error.field(), Some("options.access"));
    assert!(error.reason().contains("mode options"));
}

#[test]
fn model_and_thinking_are_rejected_as_generic_options() {
    for id in [
        "model",
        "thinking",
        "thought_level",
        "reasoning_effort",
        "effort",
    ] {
        let desired = settings(
            Some("deep"),
            None,
            BTreeMap::from([(id.to_owned(), OptionValue::Select("echo".to_owned()))]),
        );
        let error = resolve_entry("echo", &ThreadSettings::default(), &entry(), &desired)
            .expect_err("special option by id");
        assert_eq!(error.field(), Some(format!("options.{id}").as_str()));
        assert!(
            error.reason().contains("generic options"),
            "{id}: {}",
            error.reason()
        );
    }
    let mut categorized = entry();
    categorized.info.options.push(select(
        "custom_model",
        Some(OptionCategory::Model),
        "echo",
        &["echo"],
    ));
    categorized.info.options.push(select(
        "custom_thinking",
        Some(OptionCategory::ThoughtLevel),
        "low",
        &["low"],
    ));
    for id in ["custom_model", "custom_thinking"] {
        let desired = settings(
            None,
            None,
            BTreeMap::from([(id.to_owned(), OptionValue::Select("echo".to_owned()))]),
        );
        let error = resolve_entry("echo", &ThreadSettings::default(), &categorized, &desired)
            .expect_err("special option by category");
        assert_eq!(error.field(), Some(format!("options.{id}").as_str()));
        assert!(error.reason().contains("generic options"));
    }
}

#[test]
fn harness_selection_reports_offered_configs() {
    let catalog = catalog();
    assert_eq!(catalog.select_harness(None).expect("default"), "echo");
    let error = catalog
        .select_harness(Some("missing"))
        .expect_err("unknown harness");
    assert_eq!(error.field(), Some("harness"));
    assert_eq!(error.offered(), ["echo"]);
    assert_eq!(RpcError::from(error).code, ErrorCode::InvalidInput);
}

#[test]
fn no_harness_selected_without_default_is_invalid_input() {
    let config = HarnessConfig {
        name: None,
        command: "true".to_owned(),
        args: Vec::new(),
        env: BTreeMap::new(),
        idle_timeout_secs: None,
        settings: ThreadSettings::default(),
    };
    let catalog = HarnessCatalog::new(
        BTreeMap::from([("echo".to_owned(), config)]),
        None,
        std::path::PathBuf::from("/tmp/probe"),
        tokio::sync::broadcast::channel(1).0,
        ProcessTracker::new(),
        CancellationToken::new(),
        TaskTracker::new(),
        super::super::CatalogTiming::default(),
    );
    let error = catalog.select_harness(None).expect_err("no default");
    assert_eq!(error.field(), Some("harness"));
    assert!(error.reason().contains("no default harness"));
}

#[test]
fn retryable_catalog_errors_map_to_unavailable() {
    let discovering = SettingsError::Discovering {
        harness: "echo".to_owned(),
    };
    assert!(discovering.retryable());
    let rpc = RpcError::from(discovering);
    assert_eq!(rpc.code, ErrorCode::Unavailable);
    assert!(
        rpc.message
            .contains("harness echo is still discovering capabilities; retry shortly"),
        "{}",
        rpc.message
    );
    let retryable = SettingsError::Retryable {
        harness: "echo".to_owned(),
        message: "harness did not activate model \"deep\"".to_owned(),
    };
    assert!(retryable.retryable());
    let rpc = RpcError::from(retryable);
    assert_eq!(rpc.code, ErrorCode::Unavailable);
    assert!(rpc.message.contains("retry shortly"), "{}", rpc.message);
    for error in [
        SettingsError::Unavailable {
            harness: "echo".to_owned(),
            message: "missing binary".to_owned(),
        },
        SettingsError::NeedsAuth {
            harness: "echo".to_owned(),
            message: "sign in".to_owned(),
        },
    ] {
        assert!(!error.retryable());
        let rpc = RpcError::from(error);
        assert_eq!(rpc.code, ErrorCode::Unavailable);
    }
}
