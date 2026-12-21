//! Application configuration parsing: full `[client]` table versus the lean
//! connection projection used by the CLI.

use std::fs;

use viz_app::{AppConfig, ClientConfig, theme::Appearance};

fn write_config(directory: &tempfile::TempDir, text: &str) -> std::path::PathBuf {
    let path = directory.path().join("config.toml");
    fs::write(&path, text).expect("write config");
    path
}

#[test]
fn app_config_parses_environment_and_theme_while_client_config_ignores_theme() {
    let directory = tempfile::tempdir().expect("tempdir");
    let path = write_config(
        &directory,
        r#"
[client]
environment = "studio"

[client.theme]
dark = "ayu-dark"
light = "github"
"#,
    );
    let app = AppConfig::load(Some(&path)).expect("full client table parses");
    assert_eq!(app.environment.as_deref(), Some("studio"));
    let dark = app
        .theme
        .scheme(Appearance::Dark)
        .expect("dark scheme loads");
    assert_eq!(dark.appearance(), Appearance::Dark);
    let light = app
        .theme
        .scheme(Appearance::Light)
        .expect("light scheme loads");
    assert_eq!(light.appearance(), Appearance::Light);

    let lean = ClientConfig::load(Some(&path)).expect("lean client config ignores theme");
    assert_eq!(lean.environment.as_deref(), Some("studio"));
}

#[test]
fn app_config_rejects_unknown_client_keys() {
    let directory = tempfile::tempdir().expect("tempdir");
    let path = write_config(
        &directory,
        r#"
[client]
environment = "local"
mystery = true
"#,
    );
    let _rejected = AppConfig::load(Some(&path)).expect_err("unknown client key rejected");
    let _accepted = ClientConfig::load(Some(&path)).expect("lean config ignores unknown keys");
}
