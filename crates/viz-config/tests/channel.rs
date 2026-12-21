//! Default channel isolation and explicit overrides for config and state paths.

#![expect(
    unsafe_code,
    reason = "this single-test integration binary configures process environment in isolation"
)]

use std::{env, ffi::OsString, fs, path::PathBuf};

use serde::Deserialize;
use viz_config::{
    Channel, Component, ConfigRoot, LIVE_ENV, StateRoot, config_path, default_socket, runtime_dir,
};

#[derive(Debug, Default, Deserialize)]
struct ClientSelection {
    environment: Option<String>,
}

struct EnvGuard {
    saved: Vec<(&'static str, Option<OsString>)>,
}

impl EnvGuard {
    fn new(keys: &[&'static str]) -> Self {
        Self {
            saved: keys.iter().map(|&key| (key, env::var_os(key))).collect(),
        }
    }

    fn set(key: &str, value: impl Into<OsString>) {
        // SAFETY: this integration test binary contains only this test and
        // restores every touched variable in `Drop`.
        unsafe { env::set_var(key, value.into()) };
    }

    fn clear(key: &str) {
        // SAFETY: this integration test binary contains only this test and
        // restores every touched variable in `Drop`.
        unsafe { env::remove_var(key) };
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, value) in self.saved.drain(..) {
            // SAFETY: restoring the values saved before the test mutated the
            // process environment.
            unsafe {
                match value {
                    Some(value) => env::set_var(key, value),
                    None => env::remove_var(key),
                }
            }
        }
    }
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one isolated environment test covers debug, explicit, env, and live path layouts"
)]
fn debug_defaults_isolate_and_explicit_or_live_override() -> Result<(), Box<dyn std::error::Error>>
{
    let _guard = EnvGuard::new(&[
        "HOME",
        "XDG_CONFIG_HOME",
        "XDG_STATE_HOME",
        "XDG_RUNTIME_DIR",
        "STATE_DIRECTORY",
        "VIZ_CONFIG",
        LIVE_ENV,
    ]);
    let root = tempfile::tempdir()?;
    let home = root.path().join("home");
    let config_home = root.path().join("config");
    let state_home = root.path().join("state");
    let runtime = root.path().join("runtime");
    for dir in [&home, &config_home, &state_home, &runtime] {
        fs::create_dir_all(dir)?;
    }
    EnvGuard::set("HOME", &home);
    EnvGuard::set("XDG_CONFIG_HOME", &config_home);
    EnvGuard::set("XDG_STATE_HOME", &state_home);
    EnvGuard::set("XDG_RUNTIME_DIR", &runtime);
    EnvGuard::clear("STATE_DIRECTORY");
    EnvGuard::clear("VIZ_CONFIG");
    EnvGuard::clear(LIVE_ENV);

    // Debug builds isolate every default path under the dev channel.
    assert_eq!(Channel::current(), Channel::Dev);
    assert_eq!(
        config_path(None)?,
        state_home.join("viz-dev/dev/config.toml")
    );
    assert_eq!(
        ConfigRoot::resolve(None)?.path(),
        state_home.join("viz-dev/dev").as_path()
    );
    assert_eq!(
        StateRoot::new(None)?.path(),
        state_home.join("viz-dev/dev/state").as_path()
    );
    assert_eq!(
        StateRoot::load(None)?.path(),
        state_home.join("viz-dev/dev/state").as_path()
    );
    assert_eq!(
        default_socket()?.as_path(),
        runtime.join("viz-dev/dev.sock").as_path()
    );
    assert_eq!(runtime_dir(), Some(runtime.join("viz-dev")));

    // Explicit `--config` resolves exactly that file and keeps winning over
    // `$VIZ_CONFIG`.
    let explicit = root.path().join("explicit.toml");
    fs::write(&explicit, "[client]\nenvironment = \"explicit\"\n")?;
    assert_eq!(config_path(Some(&explicit))?, explicit);
    let selection: ClientSelection = Component::Client.load(Some(&explicit))?;
    assert_eq!(selection.environment.as_deref(), Some("explicit"));
    EnvGuard::set("VIZ_CONFIG", &explicit);
    assert_eq!(config_path(None)?, explicit);
    assert_eq!(config_path(Some(&explicit))?, explicit);
    EnvGuard::clear("VIZ_CONFIG");

    // `$VIZ_CONFIG` also resolves exactly that file.
    let env_config = root.path().join("env.toml");
    fs::write(&env_config, "[client]\nenvironment = \"env\"\n")?;
    EnvGuard::set("VIZ_CONFIG", &env_config);
    assert_eq!(config_path(None)?, env_config);
    let selection: ClientSelection = Component::Client.load(None)?;
    assert_eq!(selection.environment.as_deref(), Some("env"));
    EnvGuard::clear("VIZ_CONFIG");

    // `VIZ_LIVE=1` opts a debug build into the live layout.
    EnvGuard::set(LIVE_ENV, "1");
    assert_eq!(Channel::current(), Channel::Live);
    assert_eq!(config_path(None)?, config_home.join("viz/config.toml"));
    assert_eq!(
        ConfigRoot::resolve(None)?.path(),
        config_home.join("viz").as_path()
    );
    assert_eq!(
        StateRoot::new(None)?.path(),
        state_home.join("viz").as_path()
    );
    assert_eq!(
        default_socket()?.as_path(),
        runtime.join("viz/rpc.sock").as_path()
    );
    assert_eq!(runtime_dir(), Some(runtime.join("viz")));

    // Any value other than "1" leaves a debug build isolated.
    EnvGuard::set(LIVE_ENV, "0");
    assert_eq!(Channel::current(), Channel::Dev);
    assert_eq!(
        config_path(None)?,
        state_home.join("viz-dev/dev/config.toml")
    );

    // The live channel itself always resolves the release layout.
    assert_eq!(
        Channel::Live.config_path()?,
        config_home.join("viz/config.toml")
    );
    assert_eq!(Channel::Live.state_dir()?, state_home.join("viz"));
    assert_eq!(
        Channel::Live.default_socket()?.as_path(),
        runtime.join("viz/rpc.sock").as_path()
    );

    // Without a runtime directory the dev socket falls back to the dev root.
    EnvGuard::clear("XDG_RUNTIME_DIR");
    let fallback = default_socket()?;
    let expected_fallback = state_home.join("viz-dev/dev/rpc.sock");
    if PathBuf::from("/run/user").exists() {
        assert!(
            fallback.as_path() == expected_fallback
                || fallback.as_str().ends_with("/viz-dev/dev.sock"),
            "unexpected fallback socket: {}",
            fallback.as_str()
        );
    } else {
        assert_eq!(fallback.as_path(), expected_fallback.as_path());
    }
    Ok(())
}
