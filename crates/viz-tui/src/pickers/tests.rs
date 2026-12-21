use std::collections::BTreeMap;

use viz_app::{
    EnvId, ThreadKey,
    protocol::{
        HarnessCapabilities, HarnessInfo, HarnessOption, HarnessProbeState, Knowledge,
        OptionCategory, OptionChoice, OptionKind, OptionValue, ThreadId, ThreadSettings,
    },
};

use super::{
    DraftTarget, NewThreadSettings, PickerAction, attachment_picker_items, effective_harness,
    effective_model, harness_picker_items, model_option_in, model_picker_items,
    option_choice_items, option_picker_items, probe_badge, thinking_choices, thinking_option_in,
    thinking_picker_items,
};
use crate::attach::AttachmentMeta;

fn choice(value: &str, name: &str, description: Option<&str>) -> OptionChoice {
    OptionChoice {
        value: value.into(),
        name: name.into(),
        description: description.map(ToOwned::to_owned),
        group: None,
    }
}

fn option(
    id: &str,
    name: &str,
    category: Option<OptionCategory>,
    kind: OptionKind,
) -> HarnessOption {
    HarnessOption {
        id: id.into(),
        name: name.into(),
        description: None,
        category,
        kind,
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "one fixture harness advertises model, thinking, mode, select, boolean, and text options"
)]
fn harness(id: &str, name: &str, probe_state: HarnessProbeState) -> HarnessInfo {
    HarnessInfo {
        id: id.into(),
        name: name.into(),
        default: id == "echo",
        options: vec![
            option(
                "mode",
                "Access",
                Some(OptionCategory::Mode),
                OptionKind::Select {
                    value: "full-access".into(),
                    choices: vec![choice("full-access", "Full access", None)],
                },
            ),
            option(
                "model",
                "Model",
                Some(OptionCategory::Model),
                OptionKind::Select {
                    value: "echo".into(),
                    choices: vec![
                        choice("echo", "Echo", Some("Fast default model")),
                        choice("deep", "Deep", Some("Reasoning model")),
                    ],
                },
            ),
            option(
                "speed",
                "Speed",
                Some(OptionCategory::Other("speed".into())),
                OptionKind::Select {
                    value: "standard".into(),
                    choices: vec![
                        choice("standard", "Standard", None),
                        choice("fast", "Fast", None),
                    ],
                },
            ),
            option(
                "verbose",
                "Verbose",
                None,
                OptionKind::Boolean { value: false },
            ),
            option(
                "custom_text",
                "Custom text",
                Some(OptionCategory::Other("custom".into())),
                OptionKind::Select {
                    value: String::new(),
                    choices: Vec::new(),
                },
            ),
            option(
                "effort",
                "Thinking",
                Some(OptionCategory::ThoughtLevel),
                OptionKind::Select {
                    value: "high".into(),
                    choices: vec![choice("low", "Low", None), choice("high", "High", None)],
                },
            ),
        ],
        commands: Vec::new(),
        probe_state,
        capabilities: HarnessCapabilities::default(),
        model_thinking: BTreeMap::from([
            (
                "echo".into(),
                Knowledge::Known(vec![
                    choice("low", "Low", None),
                    choice("high", "High", None),
                ]),
            ),
            ("deep".into(), Knowledge::Unsupported),
        ]),
    }
}

fn target() -> DraftTarget {
    DraftTarget::Thread(ThreadKey::new(EnvId::local(), ThreadId::new()))
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario checks every probe badge, current marker, and refresh row"
)]
fn harness_picker_shows_states_reasons_current_mark_and_refresh() {
    let harnesses = vec![
        harness("echo", "Echo", HarnessProbeState::Ready),
        harness("probing", "Probing", HarnessProbeState::Probing),
        harness(
            "stale",
            "Stale",
            HarnessProbeState::Stale {
                message: "probe timed out".into(),
            },
        ),
        harness(
            "auth",
            "Needs Auth",
            HarnessProbeState::NeedsAuth {
                message: "sign in first".into(),
            },
        ),
        harness(
            "down",
            "Down",
            HarnessProbeState::Unavailable {
                message: "binary missing".into(),
            },
        ),
    ];
    let env = EnvId::local();
    let items = harness_picker_items(&harnesses, Some("stale"), &target(), &env);
    let hint = |id: &str| {
        items
            .iter()
            .find(|item| item.label.contains(id))
            .expect("harness row")
            .hint
            .clone()
    };
    assert!(hint("Echo").contains("Ready"));
    assert!(!hint("Echo").contains("current"));
    assert!(hint("Probing").contains("Probing"));
    assert!(hint("Stale").contains("Stale: probe timed out"));
    assert!(hint("Stale").contains("✓ current"));
    assert!(hint("Needs Auth").contains("NeedsAuth: sign in first"));
    assert!(hint("Down").contains("Unavailable: binary missing"));
    let refresh = items.last().expect("refresh row");
    assert_eq!(refresh.label, "Refresh catalog");
    assert_eq!(
        refresh.value,
        PickerAction::RefreshCatalog {
            env: EnvId::local()
        }
    );
    for state in [
        HarnessProbeState::Ready,
        HarnessProbeState::Probing,
        HarnessProbeState::Stale {
            message: "m".into(),
        },
        HarnessProbeState::NeedsAuth {
            message: "m".into(),
        },
        HarnessProbeState::Unavailable {
            message: "m".into(),
        },
    ] {
        assert_ne!(probe_badge(&state), "");
    }
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario checks default, described models, and every subpicker entry"
)]
fn model_picker_shows_descriptions_default_and_subpickers() {
    let harness = harness("echo", "Echo", HarnessProbeState::Ready);
    let target = target();
    let items = model_picker_items(Some(&harness), Some("deep"), &target);
    let default = &items[0];
    assert_eq!(default.label, "Default");
    assert!(default.hint.contains("default echo"));
    assert_eq!(
        default.value,
        PickerAction::ChooseModel {
            target: target.clone(),
            model: None,
        }
    );
    let deep = items
        .iter()
        .find(|item| item.label == "Deep")
        .expect("deep model");
    assert!(deep.hint.contains("✓ current"));
    assert!(deep.hint.contains("Reasoning model"));
    assert_eq!(
        deep.value,
        PickerAction::ChooseModel {
            target: target.clone(),
            model: Some("deep".into()),
        }
    );
    assert!(items.iter().any(|item| {
        item.label == "Switch harness…"
            && item.value
                == PickerAction::OpenHarnessPicker {
                    target: target.clone(),
                }
    }));
    assert!(items.iter().any(|item| {
        item.label == "Thinking level…"
            && item.value
                == PickerAction::OpenThinkingPicker {
                    target: target.clone(),
                }
    }));
    assert!(items.iter().any(|item| {
        item.label == "Custom options…"
            && item.value
                == PickerAction::OpenOptionsPicker {
                    target: target.clone(),
                }
    }));
    assert_eq!(
        effective_model(Some(&harness), Some("deep")).as_deref(),
        Some("deep")
    );
    assert_eq!(
        effective_model(Some(&harness), None).as_deref(),
        Some("echo")
    );
    assert_eq!(
        effective_harness(std::slice::from_ref(&harness), None)
            .expect("default harness")
            .id,
        "echo"
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario covers known, unsupported, unknown, and live thinking pickers"
)]
fn thinking_picker_handles_known_unsupported_unknown_and_live_options() {
    let harness = harness("echo", "Echo", HarnessProbeState::Ready);
    let target = target();
    let known = thinking_picker_items(Some(&harness), Some("echo"), Some("low"), &[], &target);
    assert_eq!(known[0].label, "Default");
    assert_eq!(
        known[0].value,
        PickerAction::ChooseThinking {
            target: target.clone(),
            thinking: None,
        }
    );
    let low = known
        .iter()
        .find(|item| item.label == "Low")
        .expect("low choice");
    assert!(low.hint.contains("✓ current"));
    assert_eq!(
        low.value,
        PickerAction::ChooseThinking {
            target: target.clone(),
            thinking: Some("low".into()),
        }
    );

    let unsupported = thinking_picker_items(Some(&harness), Some("deep"), None, &[], &target);
    assert_eq!(unsupported.len(), 1);
    assert!(
        unsupported[0]
            .hint
            .contains("does not expose thinking levels")
    );
    assert_eq!(unsupported[0].value, PickerAction::Noop);

    let unknown = thinking_picker_items(Some(&harness), Some("missing"), None, &[], &target);
    assert!(
        unknown
            .iter()
            .any(|item| item.label == "Thinking level unknown")
    );
    assert!(unknown.iter().any(|item| {
        item.value
            == PickerAction::RefreshCatalog {
                env: EnvId::local(),
            }
    }));

    let live = vec![
        option(
            "model",
            "Model",
            Some(OptionCategory::Model),
            OptionKind::Select {
                value: "missing".into(),
                choices: vec![choice("missing", "Missing", None)],
            },
        ),
        option(
            "effort",
            "Effort",
            Some(OptionCategory::ThoughtLevel),
            OptionKind::Select {
                value: "high".into(),
                choices: vec![choice("low", "Low", None), choice("high", "High", None)],
            },
        ),
    ];
    let live_items = thinking_picker_items(Some(&harness), Some("missing"), None, &live, &target);
    assert!(live_items.iter().any(|item| item.label == "Low"));
    assert!(live_items.iter().any(|item| item.label == "High"));
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario exercises reserved filtering and select, boolean, and text option paths"
)]
fn option_picker_filters_reserved_and_supports_select_boolean_text() {
    let harness = harness("echo", "Echo", HarnessProbeState::Ready);
    let target = target();
    let env = EnvId::local();
    let current = BTreeMap::from([("verbose".into(), OptionValue::Boolean(true))]);
    let items = option_picker_items(Some(&harness), &current, &[], &target, &env);
    let labels: Vec<&str> = items.iter().map(|item| item.label.as_str()).collect();
    assert!(labels.contains(&"Speed"));
    assert!(labels.contains(&"Verbose"));
    assert!(labels.contains(&"Custom text"));
    for reserved in ["Model", "Thinking", "Access"] {
        assert!(
            !labels.contains(&reserved),
            "reserved option leaked: {reserved}"
        );
    }
    let speed = items
        .iter()
        .find(|item| item.label == "Speed")
        .expect("speed row");
    assert!(speed.hint.contains("speed=standard"));
    assert_eq!(
        speed.value,
        PickerAction::OpenOptionChoices {
            target: target.clone(),
            id: "speed".into(),
        }
    );
    let verbose = items
        .iter()
        .find(|item| item.label == "Verbose")
        .expect("verbose row");
    assert!(verbose.hint.contains("verbose=on"));
    assert_eq!(
        verbose.value,
        PickerAction::ChooseOption {
            target: target.clone(),
            id: "verbose".into(),
            value: OptionValue::Boolean(false),
        }
    );
    let text = items
        .iter()
        .find(|item| item.label == "Custom text")
        .expect("text row");
    assert!(text.hint.contains("no choices"));
    assert_eq!(text.value, PickerAction::Noop);
    let text_option = harness
        .options
        .iter()
        .find(|option| option.id == "custom_text")
        .expect("text option");
    assert!(option_choice_items(text_option, None, &target).is_empty());

    let speed_option = harness
        .options
        .iter()
        .find(|option| option.id == "speed")
        .expect("speed option");
    let choices = option_choice_items(
        speed_option,
        Some(&OptionValue::Select("fast".into())),
        &target,
    );
    let fast = choices
        .iter()
        .find(|item| item.label == "Fast")
        .expect("fast choice");
    assert!(fast.hint.contains("✓ current"));
    assert_eq!(
        fast.value,
        PickerAction::ChooseOption {
            target,
            id: "speed".into(),
            value: OptionValue::Select("fast".into()),
        }
    );
}

#[test]
fn attachment_picker_and_new_thread_settings_map_cleanly() {
    let target = target();
    let attachments = vec![AttachmentMeta {
        name: "shot.png".into(),
        mime: "image/png".into(),
        size: 12 * 1024,
    }];
    let items = attachment_picker_items(&attachments, &target);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].label, "shot.png");
    assert!(items[0].hint.contains("12 KB"));
    assert_eq!(
        items[0].value,
        PickerAction::DetachAttachment { target, index: 0 }
    );

    let pending = NewThreadSettings {
        harness: Some("echo".into()),
        model: Some("deep".into()),
        thinking: Some("low".into()),
        options: BTreeMap::from([("verbose".into(), OptionValue::Boolean(true))]),
    };
    assert_eq!(
        pending.thread_settings(),
        ThreadSettings {
            model: Some("deep".into()),
            thinking: Some("low".into()),
            options: BTreeMap::from([("verbose".into(), OptionValue::Boolean(true))]),
        }
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario checks category-first and fallback-ID matching for model and thinking options"
)]
fn model_and_thinking_options_match_category_before_fallback_id() {
    let options = vec![
        option(
            "model",
            "Fallback model",
            Some(OptionCategory::Other("custom".into())),
            OptionKind::Select {
                value: "wrong".into(),
                choices: vec![choice("wrong", "Wrong", None)],
            },
        ),
        option(
            "primary-model",
            "Primary model",
            Some(OptionCategory::Model),
            OptionKind::Select {
                value: "right".into(),
                choices: vec![choice("right", "Right", None)],
            },
        ),
        option(
            "effort",
            "Fallback thinking",
            None,
            OptionKind::Select {
                value: "wrong".into(),
                choices: vec![choice("wrong", "Wrong", None)],
            },
        ),
        option(
            "reasoning",
            "Category thinking",
            Some(OptionCategory::ThoughtLevel),
            OptionKind::Select {
                value: "right".into(),
                choices: vec![choice("right", "Right", None)],
            },
        ),
    ];
    assert_eq!(
        model_option_in(&options).map(|option| option.id.as_str()),
        Some("primary-model")
    );
    assert_eq!(
        thinking_option_in(&options).map(|option| option.id.as_str()),
        Some("reasoning")
    );
    let fallback = vec![
        option(
            "model",
            "Model",
            None,
            OptionKind::Select {
                value: "echo".into(),
                choices: vec![choice("echo", "Echo", None)],
            },
        ),
        option(
            "effort",
            "Effort",
            None,
            OptionKind::Select {
                value: "high".into(),
                choices: vec![choice("high", "High", None)],
            },
        ),
    ];
    assert_eq!(
        model_option_in(&fallback).map(|option| option.id.as_str()),
        Some("model")
    );
    assert_eq!(
        thinking_option_in(&fallback).map(|option| option.id.as_str()),
        Some("effort")
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario verifies live thinking choices are scoped to the live model and destination catalog knowledge"
)]
fn live_thinking_choices_apply_only_to_the_live_active_model() {
    let mut harness = harness("echo", "Echo", HarnessProbeState::Ready);
    let live_choices = vec![choice("low", "Low", None), choice("high", "High", None)];
    let live_options = vec![
        option(
            "model",
            "Model",
            Some(OptionCategory::Model),
            OptionKind::Select {
                value: "live-model".into(),
                choices: vec![
                    choice("live-model", "Live", None),
                    choice("known-dest", "Known", None),
                    choice("unsupported-dest", "Unsupported", None),
                    choice("unknown-dest", "Unknown", None),
                ],
            },
        ),
        option(
            "effort",
            "Effort",
            Some(OptionCategory::ThoughtLevel),
            OptionKind::Select {
                value: "high".into(),
                choices: live_choices.clone(),
            },
        ),
    ];
    harness.model_thinking = BTreeMap::from([
        (
            "known-dest".into(),
            Knowledge::Known(vec![choice("medium", "Medium", None)]),
        ),
        ("unsupported-dest".into(), Knowledge::Unsupported),
    ]);
    assert_eq!(
        thinking_choices(Some(&harness), Some("live-model"), &live_options),
        Knowledge::Known(live_choices)
    );
    assert_eq!(
        thinking_choices(Some(&harness), Some("known-dest"), &live_options),
        Knowledge::Known(vec![choice("medium", "Medium", None)])
    );
    assert_eq!(
        thinking_choices(Some(&harness), Some("unsupported-dest"), &live_options),
        Knowledge::Unsupported
    );
    assert_eq!(
        thinking_choices(Some(&harness), Some("unknown-dest"), &live_options),
        Knowledge::Unknown
    );
    let target = target();
    let known = thinking_picker_items(
        Some(&harness),
        Some("known-dest"),
        Some("high"),
        &live_options,
        &target,
    );
    assert!(known.iter().any(|item| item.label == "Medium"));
    assert!(!known.iter().any(|item| item.label == "High"));
    let live = thinking_picker_items(
        Some(&harness),
        Some("live-model"),
        Some("low"),
        &live_options,
        &target,
    );
    let low = live
        .iter()
        .find(|item| item.label == "Low")
        .expect("live low choice");
    assert!(low.hint.contains("✓ current"));
}
