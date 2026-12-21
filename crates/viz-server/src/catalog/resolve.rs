//! Harness catalog admission resolution and the single validated
//! [`ResolvedSettings`] token.

use std::collections::BTreeMap;

use viz_protocol::{
    HarnessOption, Knowledge, OptionCategory, OptionChoice, OptionKind, OptionValue, ThreadSettings,
};

use super::{HarnessEntry, ResolvedSettings, SettingsError, model_option};

/// Result of validating settings against one ready catalog entry.
#[derive(Debug)]
pub enum Resolution {
    Admitted(ResolvedSettings),
    NeedsDiscovery {
        harness_id: String,
        model: String,
        effective: ThreadSettings,
    },
}

/// Validates one ready catalog entry without performing discovery.
pub fn resolve_entry(
    harness_id: &str,
    defaults: &ThreadSettings,
    entry: &HarnessEntry,
    desired: &ThreadSettings,
) -> Result<Resolution, SettingsError> {
    let effective = desired.clone().or(defaults);
    let info = &entry.info;
    let model_option = model_option(&info.options);
    if let Some(model) = effective.model.as_deref() {
        let option = model_option.ok_or_else(|| {
            invalid(
                "model",
                format!("harness {harness_id} does not offer model selection"),
                Vec::new(),
            )
        })?;
        validate_select_offer("model", option, model)?;
    }
    validate_options(&info.options, &effective.options)?;
    if let Some(thinking) = effective.thinking.as_deref() {
        let model = effective
            .model
            .clone()
            .or_else(|| entry.default_model.clone())
            .or_else(|| model_option.and_then(current_select_value));
        let Some(model) = model else {
            return Err(invalid(
                "thinking",
                format!("harness {harness_id} has no model to determine thinking levels"),
                Vec::new(),
            ));
        };
        match info.model_thinking.get(&model) {
            Some(Knowledge::Known(choices)) => {
                if !choices.iter().any(|choice| choice.value == thinking) {
                    return Err(invalid(
                        "thinking",
                        format!("unknown thinking level {thinking:?} for model {model:?}"),
                        choice_values(choices),
                    ));
                }
            }
            Some(Knowledge::Unsupported) => {
                return Err(invalid(
                    "thinking",
                    format!("model {model:?} does not offer thinking levels"),
                    Vec::new(),
                ));
            }
            None | Some(Knowledge::Unknown) => {
                return Ok(Resolution::NeedsDiscovery {
                    harness_id: harness_id.to_owned(),
                    model,
                    effective,
                });
            }
        }
    }
    Ok(Resolution::Admitted(ResolvedSettings::new(
        harness_id.to_owned(),
        effective,
    )))
}

fn validate_select_offer(
    field: &str,
    option: &HarnessOption,
    value: &str,
) -> Result<(), SettingsError> {
    match &option.kind {
        OptionKind::Select { choices, .. } => {
            if choices.iter().any(|choice| choice.value == value) {
                Ok(())
            } else {
                Err(invalid(
                    field,
                    format!("unknown {field} {value:?}"),
                    choice_values(choices),
                ))
            }
        }
        OptionKind::Boolean { .. } => Err(invalid(
            field,
            format!("{field} option is not a select option"),
            Vec::new(),
        )),
    }
}

fn validate_options(
    options: &[HarnessOption],
    desired: &BTreeMap<String, OptionValue>,
) -> Result<(), SettingsError> {
    for (id, value) in desired {
        let field = format!("options.{id}");
        if id == "mode" {
            return Err(invalid(
                field,
                "mode options cannot be set as generic options",
                Vec::new(),
            ));
        }
        let Some(option) = options.iter().find(|option| &option.id == id) else {
            return Err(invalid(
                field,
                format!("harness does not offer option {id:?}"),
                options
                    .iter()
                    .filter(|option| {
                        option.category != Some(OptionCategory::Mode) && option.id != "mode"
                    })
                    .map(|option| option.id.clone())
                    .collect(),
            ));
        };
        if option.category == Some(OptionCategory::Mode) {
            return Err(invalid(
                field,
                "mode options cannot be set as generic options",
                Vec::new(),
            ));
        }
        match (&option.kind, value) {
            (OptionKind::Select { choices, .. }, OptionValue::Select(selected)) => {
                if !choices.iter().any(|choice| choice.value == *selected) {
                    return Err(invalid(
                        field,
                        format!("unknown value {selected:?} for option {id:?}"),
                        choice_values(choices),
                    ));
                }
            }
            (OptionKind::Boolean { .. }, OptionValue::Boolean(_)) => {}
            (OptionKind::Boolean { .. }, OptionValue::Select(_)) => {
                return Err(invalid(
                    field,
                    format!("option {id:?} is a boolean option"),
                    vec!["true".to_owned(), "false".to_owned()],
                ));
            }
            (OptionKind::Select { choices, .. }, OptionValue::Boolean(_)) => {
                return Err(invalid(
                    field,
                    format!("option {id:?} is a select option"),
                    choice_values(choices),
                ));
            }
        }
    }
    Ok(())
}

pub fn validate_thinking_knowledge(
    harness_id: &str,
    model: &str,
    thinking: &str,
    knowledge: &Knowledge<Vec<OptionChoice>>,
) -> Result<(), SettingsError> {
    match knowledge {
        Knowledge::Known(choices) => {
            if choices.iter().any(|choice| choice.value == thinking) {
                Ok(())
            } else {
                Err(invalid(
                    "thinking",
                    format!("unknown thinking level {thinking:?} for model {model:?}"),
                    choice_values(choices),
                ))
            }
        }
        Knowledge::Unsupported => Err(invalid(
            "thinking",
            format!("model {model:?} does not offer thinking levels"),
            Vec::new(),
        )),
        Knowledge::Unknown => Err(SettingsError::Unavailable {
            harness: harness_id.to_owned(),
            message: format!("could not discover thinking levels for model {model:?}"),
        }),
    }
}

fn current_select_value(option: &HarnessOption) -> Option<String> {
    match &option.kind {
        OptionKind::Select { value, .. } => Some(value.clone()),
        OptionKind::Boolean { .. } => None,
    }
}

fn choice_values(choices: &[OptionChoice]) -> Vec<String> {
    choices.iter().map(|choice| choice.value.clone()).collect()
}

pub fn invalid(
    field: impl Into<String>,
    reason: impl Into<String>,
    offered: Vec<String>,
) -> SettingsError {
    SettingsError::Invalid {
        field: field.into(),
        reason: reason.into(),
        offered,
    }
}

#[cfg(test)]
mod tests {
    use tokio_util::{sync::CancellationToken, task::TaskTracker};
    use viz_acp::{HarnessConfig, ProcessTracker};
    use viz_protocol::{
        ErrorCode, HarnessCapabilities, HarnessInfo, HarnessProbeState, OptionChoice, OptionKind,
        RpcError, ThreadSettings,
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
            has_ready: true,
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
        assert_eq!(resolved.settings().model, None);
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
                effective,
            } => {
                assert_eq!(harness_id, "echo");
                assert_eq!(model, "deep");
                assert_eq!(effective.thinking.as_deref(), Some("high"));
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
        assert!(error.offered().contains(&"model".to_owned()));
        assert!(!error.offered().contains(&"mode".to_owned()));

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
}
