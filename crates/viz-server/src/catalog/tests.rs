//! Unit tests for in-memory catalog entry merging and live observations.

use super::*;

fn options() -> Vec<HarnessOption> {
    vec![
        HarnessOption {
            id: "model".into(),
            name: "Model".into(),
            description: None,
            category: Some(OptionCategory::Model),
            kind: OptionKind::Select {
                value: "echo".into(),
                choices: vec![OptionChoice {
                    value: "deep".into(),
                    name: "Deep".into(),
                    description: None,
                    group: None,
                }],
            },
        },
        HarnessOption {
            id: "effort".into(),
            name: "Effort".into(),
            description: None,
            category: Some(OptionCategory::ThoughtLevel),
            kind: OptionKind::Select {
                value: "high".into(),
                choices: vec![OptionChoice {
                    value: "low".into(),
                    name: "Low".into(),
                    description: None,
                    group: None,
                }],
            },
        },
    ]
}

#[test]
fn model_and_thinking_options_prefer_categories_and_fall_back_to_ids() {
    let options = options();
    assert_eq!(
        model_option(&options).map(|option| option.id.as_str()),
        Some("model")
    );
    assert_eq!(
        thinking_option(&options).map(|option| option.id.as_str()),
        Some("effort")
    );
    let fallback = vec![
        HarnessOption {
            id: "model".into(),
            name: "Model".into(),
            description: None,
            category: None,
            kind: OptionKind::Select {
                value: "echo".into(),
                choices: Vec::new(),
            },
        },
        HarnessOption {
            id: "thought_level".into(),
            name: "Thinking".into(),
            description: None,
            category: None,
            kind: OptionKind::Select {
                value: "low".into(),
                choices: Vec::new(),
            },
        },
    ];
    assert_eq!(
        model_option(&fallback).map(|option| option.id.as_str()),
        Some("model")
    );
    assert_eq!(
        thinking_option(&fallback).map(|option| option.id.as_str()),
        Some("thought_level")
    );
    assert_eq!(
        default_model_from_options(&fallback).as_deref(),
        Some("echo")
    );
    assert_eq!(
        thinking_from_options(&fallback),
        Knowledge::Known(Vec::new())
    );
    assert_eq!(
        thinking_from_options(&[fallback[0].clone()]),
        Knowledge::Unsupported
    );
}

fn make_entry(state: HarnessProbeState) -> HarnessEntry {
    HarnessEntry {
        info: HarnessInfo {
            id: "echo".to_owned(),
            name: "Echo".to_owned(),
            default: true,
            options: Vec::new(),
            commands: Vec::new(),
            probe_state: state,
            capabilities: HarnessCapabilities::default(),
            model_thinking: BTreeMap::new(),
        },
        default_model: None,
        model_default_thinking: BTreeMap::new(),
        has_ready: false,
        epoch: 0,
    }
}

#[test]
fn commands_only_live_observation_never_promotes_a_probing_harness() {
    let mut entry = make_entry(HarnessProbeState::Probing);
    let commands = vec![SlashCommand {
        name: "compact".to_owned(),
        description: None,
    }];
    assert!(observe_live_entry(&mut entry, None, Some(&commands)));
    assert_eq!(entry.info.probe_state, HarnessProbeState::Probing);
    assert_eq!(entry.info.options, Vec::new());
    assert_eq!(entry.info.commands, commands);
}

#[test]
fn live_options_merge_model_thinking_without_replacing_global_options() {
    let mut entry = make_entry(HarnessProbeState::Probing);
    let global = options();
    entry.info.options = global.clone();
    entry.default_model = Some("echo".to_owned());
    let mut live = options();
    for option in &mut live {
        match option.id.as_str() {
            "model" => {
                option.kind = OptionKind::Select {
                    value: "deep".to_owned(),
                    choices: vec![OptionChoice {
                        value: "echo".to_owned(),
                        name: "Echo".to_owned(),
                        description: None,
                        group: None,
                    }],
                };
            }
            "effort" => {
                option.kind = OptionKind::Select {
                    value: "low".to_owned(),
                    choices: vec![
                        OptionChoice {
                            value: "low".to_owned(),
                            name: "Low".to_owned(),
                            description: None,
                            group: None,
                        },
                        OptionChoice {
                            value: "high".to_owned(),
                            name: "High".to_owned(),
                            description: None,
                            group: None,
                        },
                    ],
                };
            }
            _ => {}
        }
    }
    assert!(observe_live_entry(&mut entry, Some(&live), None));
    assert_eq!(entry.info.probe_state, HarnessProbeState::Ready);
    assert_eq!(entry.info.options, global, "global options stay intact");
    assert_eq!(entry.default_model.as_deref(), Some("echo"));
    assert!(matches!(
        entry.info.model_thinking.get("deep"),
        Some(Knowledge::Known(_))
    ));
    assert!(
        entry.model_default_thinking.is_empty(),
        "live thinking values must not populate advertised model defaults"
    );

    let mut fresh = make_entry(HarnessProbeState::Unprobed);
    assert!(observe_live_entry(&mut fresh, Some(&live), None));
    assert_eq!(fresh.info.options, live, "empty options are seeded");
    assert_eq!(fresh.info.probe_state, HarnessProbeState::Ready);
}

#[test]
fn refresh_merge_preserves_offered_models_and_drops_removed_ones() {
    let choice = |value: &str| OptionChoice {
        value: value.to_owned(),
        name: value.to_owned(),
        description: None,
        group: None,
    };
    let previous = BTreeMap::from([
        ("echo".to_owned(), Knowledge::Unsupported),
        (
            "deep".to_owned(),
            Knowledge::Known(vec![choice("low"), choice("high")]),
        ),
        ("gone".to_owned(), Knowledge::Unsupported),
    ]);
    let fresh = BTreeMap::from([("echo".to_owned(), Knowledge::Unsupported)]);
    let merged = merge_model_thinking(&previous, fresh, &["echo".to_owned(), "deep".to_owned()]);
    assert_eq!(merged.get("echo"), Some(&Knowledge::Unsupported));
    assert!(matches!(merged.get("deep"), Some(Knowledge::Known(_))));
    assert!(!merged.contains_key("gone"));
}
