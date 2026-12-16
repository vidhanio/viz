//! Integration tests for config loading, secrets, roots, and endpoints.

use std::{fs, path::Path};

use serde::Deserialize;
use viz_config::{Component, ConfigRoot, Endpoint, ExposeSecret as _, Secret, StateRoot};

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
    Ok(())
}
