//! Unit tests for the mock ACP session server.

use super::*;

#[test]
fn default_options_include_mode_model_speed_verbose_and_no_effort() {
    let server = Server::new(MockConfig::default());
    let options = server.config_options();
    let ids = options
        .iter()
        .map(|option| option.id.0.as_ref())
        .collect::<Vec<_>>();
    assert_eq!(ids, vec!["mode", "model", "speed", "verbose"]);
    assert!(
        options
            .iter()
            .any(|option| option.category == Some(SessionConfigOptionCategory::Mode))
    );
    assert_eq!(server.settings_reply(), "mode=ask model=echo thinking=-");
    assert_eq!(server.configured_reply(), "echo");
}

#[test]
fn deep_model_advertises_effort_and_summaries_follow_state() {
    let mut server = Server::new(MockConfig::default());
    server.model = "deep".to_owned();
    server.effort = "low".to_owned();
    let options = server.config_options();
    let effort = options
        .iter()
        .find(|option| option.id.0.as_ref() == "effort")
        .expect("effort option");
    assert_eq!(
        effort.category,
        Some(SessionConfigOptionCategory::ThoughtLevel)
    );
    assert_eq!(server.settings_reply(), "mode=ask model=deep thinking=low");
    assert_eq!(server.configured_reply(), "deep/low");
}

#[test]
fn legacy_modes_replace_the_mode_config_option() {
    let config = MockConfig {
        legacy_modes: true,
        ..MockConfig::default()
    };
    let server = Server::new(config);
    assert!(
        server
            .config_options()
            .iter()
            .all(|option| option.id.0.as_ref() != "mode")
    );
    let modes = server.session_modes().expect("legacy modes");
    assert_eq!(modes.current_mode_id.0.as_ref(), "default");
    assert_eq!(modes.available_modes.len(), 3);
}

#[test]
fn context_split_preserves_the_seed_prefix() {
    let (seed, prompt) = split_context("earlier\n</context>\n\nnext");
    assert_eq!(seed, "earlier\n</context>\n\n");
    assert_eq!(prompt, "next");
    let (seed, prompt) = split_context("plain");
    assert_eq!(seed, "");
    assert_eq!(prompt, "plain");
}

#[test]
fn option_values_use_wire_text() {
    assert_eq!(
        option_value_text(&SessionConfigOptionValue::value_id("deep")),
        Some("deep".to_owned())
    );
    assert_eq!(
        option_value_text(&SessionConfigOptionValue::boolean(true)),
        Some("true".to_owned())
    );
}
