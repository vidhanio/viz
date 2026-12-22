//! Integration tests for client configuration endpoint resolution.

use std::{fs, path::Path};

use viz_client::ClientConfig;
use viz_config::{Endpoint, EnvId, ResolveEndpointError, SocketPath};

fn write_config(directory: &Path, text: &str) -> std::path::PathBuf {
    let path = directory.join("config.toml");
    fs::write(&path, text).expect("write test config");
    path
}

#[test]
fn endpoints_order_local_first_and_deduplicate_local() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = write_config(
        directory.path(),
        r#"
[server]
socket = "/tmp/viz-test-local.sock"

[environments.peer]
endpoint = "unix:/tmp/viz-test-peer.sock"

[environments.local]
endpoint = "tailnet://ignored:7650"

[environments.alpha]
endpoint = "local"
"#,
    );
    let endpoints = ClientConfig::endpoints(Some(&path)).expect("resolve endpoints");
    let ids: Vec<&str> = endpoints.iter().map(|target| target.id.as_str()).collect();
    assert_eq!(ids, vec!["alpha", "peer"]);
    assert_eq!(endpoints[0].id, EnvId::parse("alpha").expect("alpha"));
    assert!(endpoints[0].local);
    assert_eq!(
        endpoints[0].endpoint,
        Endpoint::Unix(SocketPath::new("/tmp/viz-test-local.sock".into()).expect("socket"))
    );
    assert_eq!(endpoints[1].id, EnvId::parse("peer").expect("peer"));
    assert!(!endpoints[1].local);
    assert_eq!(
        endpoints[1].endpoint,
        Endpoint::Unix(SocketPath::new("/tmp/viz-test-peer.sock".into()).expect("socket"))
    );
}

#[test]
fn explicit_local_environment_replaces_implicit_local_once() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = write_config(
        directory.path(),
        r#"
[server]
socket = "/tmp/viz-test-local.sock"

[environments.workstation]
endpoint = "local"

[environments.peer]
endpoint = "unix:/tmp/viz-test-peer.sock"
"#,
    );
    let endpoints = ClientConfig::endpoints(Some(&path)).expect("resolve endpoints");
    let ids: Vec<&str> = endpoints.iter().map(|target| target.id.as_str()).collect();
    assert_eq!(ids, vec!["workstation", "peer"]);
    assert!(endpoints[0].local);
    assert_eq!(
        endpoints[0].endpoint,
        Endpoint::Unix(SocketPath::new("/tmp/viz-test-local.sock".into()).expect("socket"))
    );
    let target = ClientConfig::resolve_target(Some(&path), None, None).expect("default local");
    assert_eq!(target.id, EnvId::parse("workstation").expect("workstation"));
    let local =
        ClientConfig::resolve_target(Some(&path), Some("local"), None).expect("alias local");
    assert_eq!(local.id, EnvId::parse("workstation").expect("workstation"));
}

#[test]
fn resolve_target_prefers_explicit_then_default_then_local() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = write_config(
        directory.path(),
        r#"
[server]
socket = "/tmp/viz-test-local.sock"

[environments.alpha]
endpoint = "unix:/tmp/viz-test-alpha.sock"

[environments.peer]
endpoint = "unix:/tmp/viz-test-peer.sock"
"#,
    );
    let explicit = ClientConfig::resolve_target(Some(&path), Some("peer"), Some("alpha"))
        .expect("explicit target");
    assert_eq!(explicit.id, EnvId::parse("peer").expect("peer"));
    let default =
        ClientConfig::resolve_target(Some(&path), None, Some("alpha")).expect("default target");
    assert_eq!(default.id, EnvId::parse("alpha").expect("alpha"));
    let local = ClientConfig::resolve_target(Some(&path), None, None).expect("local target");
    assert_eq!(local.id, EnvId::local());
    assert!(local.local);
    let explicit_local = ClientConfig::resolve_target(Some(&path), Some("local"), Some("peer"))
        .expect("explicit local wins");
    assert_eq!(explicit_local.id, EnvId::local());
    assert!(matches!(
        ClientConfig::resolve_target(Some(&path), Some("missing"), None),
        Err(ResolveEndpointError::Unknown(name)) if name == "missing"
    ));
}

#[test]
fn selected_target_honors_client_environment_and_explicit_override() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let path = write_config(
        directory.path(),
        r#"
[server]
socket = "/tmp/viz-test-local.sock"

[client]
environment = "peer"

[environments.peer]
endpoint = "unix:/tmp/viz-test-peer.sock"

[environments.alpha]
endpoint = "unix:/tmp/viz-test-alpha.sock"
"#,
    );
    let client = ClientConfig::load(Some(&path)).expect("load client config");
    let selected = client.select_target(Some(&path), None).expect("selected");
    assert_eq!(selected.id, EnvId::parse("peer").expect("peer"));
    let explicit = client
        .select_target(Some(&path), Some("alpha"))
        .expect("explicit");
    assert_eq!(explicit.id, EnvId::parse("alpha").expect("alpha"));
    let local = client
        .select_target(Some(&path), Some("local"))
        .expect("local");
    assert_eq!(local.id, EnvId::local());
}
