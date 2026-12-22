//! Integration tests for config loading, secrets, roots, and endpoints.

use std::{fs, path::Path};

use serde::Deserialize;
use viz_config::{
    Component, ConfigFile, ConfigRoot, Endpoint, Error as ConfigError, ExposeSecret as _, Secret,
    SocketPath, StateRoot,
};

#[derive(Debug, Deserialize)]
struct SecretDocument {
    token: Secret,
}

#[derive(Debug, Default, Deserialize)]
struct ClientSelection {
    environment: Option<String>,
}

fn write_config(directory: &Path, text: &str) -> Result<std::path::PathBuf, std::io::Error> {
    let path = directory.join("config.toml");
    fs::write(&path, text)?;
    Ok(path)
}

#[test]
fn secret_sources_parse_and_resolve() -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let secret_path = root.path().join("token");
    fs::write(&secret_path, "s3cret\n")?;
    let path = secret_path.display();

    let document: SecretDocument = toml::from_str(&format!("token = {{ file = {path:?} }}"))?;
    assert_eq!(document.token.resolve()?.expose_secret(), "s3cret");

    let document: SecretDocument = toml::from_str("token = { env = \"VIZ_TEST_UNSET_TOKEN\" }")?;
    assert!(matches!(
        document.token.resolve(),
        Err(viz_config::ResolveSecretError::Env { .. })
    ));

    toml::from_str::<SecretDocument>("token = \"inline\"")
        .expect_err("inline secrets are rejected");
    toml::from_str::<SecretDocument>("token = { file = \"/run/a\", env = \"A\" }")
        .expect_err("a secret takes one source");
    let missing = root.path().join("missing-secret");
    let error = toml::from_str::<SecretDocument>(&format!(
        "token = {{ file = {:?} }}",
        missing.display().to_string()
    ))?
    .token
    .resolve()
    .expect_err("missing secret file fails");
    let message = error.to_string();
    assert!(
        message.contains("No such file") || message.contains("os error"),
        "secret file error must include its I/O source: {message}"
    );
    Ok(())
}

#[test]
fn config_loads_component_tables_and_roots() -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let state = root.path().join("state");
    let config = write_config(
        root.path(),
        &format!(
            "[server]\nstate_dir = {:?}\n\n[client]\nenvironment = \"studio\"\n\n[environments.studio]\nendpoint = \"unix:/tmp/studio.sock\"\n",
            state.display().to_string()
        ),
    )?;

    let client: ClientSelection = Component::Client.load(Some(&config))?;
    assert_eq!(client.environment.as_deref(), Some("studio"));
    let Endpoint::Unix(socket) = Endpoint::resolve(client.environment.as_deref(), Some(&config))?
    else {
        panic!("studio environment endpoint should be Unix");
    };
    assert_eq!(socket.as_str(), "/tmp/studio.sock");
    Endpoint::resolve(Some("missing"), Some(&config)).expect_err("unknown environment");
    assert!(matches!(
        Endpoint::resolve(Some("../escape"), Some(&config)),
        Err(viz_config::ResolveEndpointError::InvalidEnvironment(_))
    ));

    let state_root = StateRoot::load(Some(&config))?;
    assert_eq!(state_root.client(), state.join("client"));
    let config_root = ConfigRoot::resolve(Some(&config))?;
    assert!(config_root.profile()?.is_none());
    Ok(())
}

#[test]
fn pinned_repos_load_expand_and_default_empty() -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let absent = write_config(root.path(), "[server]\n")?;
    assert_eq!(
        viz_config::pinned_repos(Some(&absent))?,
        Vec::<String>::new()
    );

    let config = write_config(
        root.path(),
        "projects = [\"~/Projects/viz\", \"/srv/other\"]\n\n[server]\n",
    )?;
    let home = std::env::var("HOME")?;
    let expanded = std::path::PathBuf::from(home)
        .join("Projects/viz")
        .to_string_lossy()
        .into_owned();
    assert_eq!(
        viz_config::pinned_repos(Some(&config))?,
        vec![expanded, "/srv/other".to_owned()]
    );

    let invalid = write_config(root.path(), "projects = \"not-a-list\"\n")?;
    viz_config::pinned_repos(Some(&invalid)).expect_err("projects must be a list of paths");
    Ok(())
}

#[test]
fn endpoints_validate_addresses() -> Result<(), Box<dyn std::error::Error>> {
    let Endpoint::Tailnet(addr) = "tailnet://studio".parse::<Endpoint>()? else {
        panic!("host-only tailnet endpoint should parse");
    };
    assert_eq!(addr.authority(), "studio:7650");

    let Endpoint::Tailnet(addr) = "tailnet://[::1]:9000".parse::<Endpoint>()? else {
        panic!("IPv6 tailnet endpoint should parse");
    };
    assert_eq!(addr.authority(), "[::1]:9000");

    let Endpoint::Unix(socket) = "unix:/tmp/viz.sock".parse::<Endpoint>()? else {
        panic!("unix endpoint should parse");
    };
    assert_eq!(socket.as_str(), "/tmp/viz.sock");

    "tailnet://bad host"
        .parse::<Endpoint>()
        .expect_err("spaces are invalid");
    "unix:relative.sock"
        .parse::<Endpoint>()
        .expect_err("relative sockets are invalid");
    SocketPath::new("/tmp/viz.sock/".into()).expect_err("trailing slash is invalid");
    SocketPath::new("/tmp/viz.sock/.".into()).expect_err("trailing dot component is invalid");
    Ok(())
}

#[derive(Debug, Default, Deserialize)]
struct NonDestructiveSection {
    environment: Option<String>,
}

#[test]
fn config_file_section_borrows_and_repeated_reads_succeed() -> Result<(), Box<dyn std::error::Error>>
{
    let root = tempfile::tempdir()?;
    let config = write_config(
        root.path(),
        "projects = [\"/srv/one\"]\n\n[client]\nenvironment = \"studio\"\n\n[server]\n",
    )?;
    let mut file = ConfigFile::load(Some(&config))?;
    let first: NonDestructiveSection = file.section(Component::Client)?;
    let second: NonDestructiveSection = file.section(Component::Client)?;
    assert_eq!(first.environment.as_deref(), Some("studio"));
    assert_eq!(second.environment.as_deref(), Some("studio"));
    let server: toml::Table = file.section(Component::Server)?;
    assert!(server.is_empty());
    assert_eq!(file.pinned_repos()?, vec!["/srv/one".to_owned()]);
    Ok(())
}

#[test]
fn config_error_display_includes_underlying_io_and_toml_details()
-> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let missing = root.path().join("missing.toml");
    let error = ConfigFile::load(Some(&missing)).expect_err("missing explicit config must fail");
    let ConfigError::Read { source, .. } = &error else {
        panic!("expected Read error, got {error}");
    };
    let display = error.to_string();
    assert!(
        display.contains(&source.to_string()),
        "Read Display must include the OS error: {display}"
    );

    let invalid = write_config(root.path(), "not toml =\n")?;
    let error = ConfigFile::load(Some(&invalid)).expect_err("malformed config must fail");
    let display = error.to_string();
    assert!(
        display.contains("TOML parse error"),
        "Parse Display must include the TOML diagnostic: {display}"
    );
    Ok(())
}
