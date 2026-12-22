use std::collections::BTreeMap;

use viz_app::{
    DraftTarget, EnvId, ThreadKey,
    protocol::{
        HarnessCapabilities, HarnessInfo, HarnessOption, HarnessProbeState, Knowledge,
        OptionCategory, OptionChoice, OptionKind, OptionValue, ThreadId, ThreadSettings,
    },
};

use super::{
    NewThreadSettings, PickerAction, attachment_picker_items, effective_harness, effective_model,
    model_option_in, model_picker_items, next_thinking, option_choice_items, option_picker_items,
    thinking_choices, thinking_option_in, thinking_picker_items,
};
use crate::{
    attach::AttachmentMeta,
    dialog::{Item, Mark},
};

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

fn row<'a>(items: &'a [Item<PickerAction>], label: &str) -> &'a Item<PickerAction> {
    items
        .iter()
        .find(|item| item.label == label)
        .unwrap_or_else(|| panic!("no {label:?} row"))
}

fn target() -> DraftTarget {
    DraftTarget::Thread(ThreadKey::new(EnvId::local(), ThreadId::new()))
}

#[test]
fn model_picker_lists_every_harness_with_the_current_one_first() {
    let harnesses = [
        harness("claude", "Claude", HarnessProbeState::Ready),
        harness("echo", "Echo", HarnessProbeState::Ready),
    ];
    let target = target();
    let items = model_picker_items(&harnesses, Some(&harnesses[1]), Some("deep"), &target);
    let rows: Vec<_> = items
        .iter()
        .map(|item| (item.group.as_ref(), item.label.as_str(), item.mark))
        .collect();
    assert_eq!(
        rows,
        [
            ("Echo", "Echo", Mark::None),
            ("Echo", "Deep", Mark::Current),
            ("Claude", "Echo", Mark::None),
            ("Claude", "Deep", Mark::None),
        ]
    );
    assert_eq!(items[1].hint, "Reasoning model");
    assert_eq!(
        items[3].value,
        PickerAction::ChooseModel {
            target,
            harness: "claude".into(),
            model: Some("deep".into()),
        }
    );
}

#[test]
fn harnesses_without_models_offer_one_retry_row() {
    let message = || "details".to_owned();
    for (state, label) in [
        (
            HarnessProbeState::NeedsAuth { message: message() },
            "Sign in required",
        ),
        (
            HarnessProbeState::Unavailable { message: message() },
            "Unavailable",
        ),
        (HarnessProbeState::Probing, "Loading…"),
    ] {
        let mut info = harness("echo", "Echo", state);
        info.options.clear();
        let items = model_picker_items(std::slice::from_ref(&info), Some(&info), None, &target());
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].label, label);
        assert_eq!(
            items[0].value,
            PickerAction::RefreshCatalog {
                env: EnvId::local()
            }
        );
    }
    let mut ready = harness("echo", "Echo", HarnessProbeState::Ready);
    ready.options.clear();
    let items = model_picker_items(std::slice::from_ref(&ready), Some(&ready), None, &target());
    assert_eq!(row(&items, "Default model").mark, Mark::Current);
}

#[test]
fn effective_model_and_harness_fall_back_to_defaults() {
    let harness = harness("echo", "Echo", HarnessProbeState::Ready);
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
fn thinking_picker_marks_the_current_level_and_cycling_wraps_to_default() {
    let levels = [choice("low", "Low", None), choice("high", "High", None)];
    let target = target();
    let items = thinking_picker_items(&levels, Some("low"), &target);
    let labels: Vec<_> = items.iter().map(|item| item.label.as_str()).collect();
    assert_eq!(labels, ["Default", "Low", "High"]);
    assert_eq!(items[0].mark, Mark::None);
    assert_eq!(items[1].mark, Mark::Current);
    assert_eq!(
        items[1].value,
        PickerAction::ChooseThinking {
            target: target.clone(),
            thinking: Some("low".into()),
        }
    );
    assert_eq!(
        thinking_picker_items(&levels, None, &target)[0].mark,
        Mark::Current
    );

    assert_eq!(next_thinking(&levels, None).as_deref(), Some("low"));
    assert_eq!(next_thinking(&levels, Some("low")).as_deref(), Some("high"));
    assert_eq!(next_thinking(&levels, Some("high")), None);
    assert_eq!(next_thinking(&levels, Some("gone")).as_deref(), Some("low"));
}

#[test]
fn option_picker_filters_reserved_and_shows_live_values() {
    let harness = harness("echo", "Echo", HarnessProbeState::Ready);
    let target = target();
    let current = BTreeMap::from([("verbose".into(), OptionValue::Boolean(true))]);
    let items = option_picker_items(&harness.options, &current, &target);
    let labels: Vec<&str> = items.iter().map(|item| item.label.as_str()).collect();
    assert_eq!(
        labels,
        ["Speed", "Verbose"],
        "reserved options have their own pickers, and an empty select offers nothing"
    );
    let speed = row(&items, "Speed");
    assert_eq!(speed.hint, "Standard");
    assert_eq!(
        speed.value,
        PickerAction::OpenOptionChoices {
            target: target.clone(),
            id: "speed".into(),
        }
    );
    let verbose = row(&items, "Verbose");
    assert_eq!(verbose.hint, "on");
    assert_eq!(
        verbose.value,
        PickerAction::ChooseOption {
            target: target.clone(),
            id: "verbose".into(),
            value: OptionValue::Boolean(false),
        }
    );

    let speed_option = harness
        .options
        .iter()
        .find(|option| option.id == "speed")
        .expect("speed option");
    let fast_value = OptionValue::Select("fast".into());
    let choices = option_choice_items(speed_option, Some(&fast_value), &target);
    let fast = row(&choices, "Fast");
    assert_eq!(fast.mark, Mark::Current);
    assert_eq!(
        fast.value,
        PickerAction::ChooseOption {
            target,
            id: "speed".into(),
            value: fast_value,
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
}
