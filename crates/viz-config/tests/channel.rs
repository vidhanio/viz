//! Default channel isolation, inherited env gating, and explicit overrides.

#![expect(
    unsafe_code,
    reason = "this single-test integration binary configures process environment in isolation"
)]

use std::{env, ffi::OsString, fs, path::Path};

use serde::Deserialize;
use viz_config::{
    Channel, Component, ConfigRoot, DEV_SANDBOX_ENV, LIVE_ENV, StateRoot, config_path,
    default_socket, runtime_dir,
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

fn load_selection(config: Option<&Path>) -> Result<ClientSelection, Box<dyn std::error::Error>> {
    Ok(Component::Client.load(config)?)
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one isolated environment test covers debug/release, explicit, env, and live layouts"
)]
fn defaults_respect_build_profile_and_env_opt_ins() -> Result<(), Box<dyn std::error::Error>> {
    let _guard = EnvGuard::new(&[
        "HOME",
        "XDG_CONFIG_HOME",
        "XDG_STATE_HOME",
        "XDG_RUNTIME_DIR",
        "STATE_DIRECTORY",
        "VIZ_CONFIG",
        LIVE_ENV,
        DEV_SANDBOX_ENV,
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
    EnvGuard::clear(DEV_SANDBOX_ENV);

    let explicit = root.path().join("explicit.toml");
    fs::write(&explicit, "[client]\nenvironment = \"explicit\"\n")?;
    let env_config = root.path().join("env.toml");
    fs::write(&env_config, "[client]\nenvironment = \"env\"\n")?;

    let live_config = config_home.join("viz/config.toml");
    let live_state = state_home.join("viz");
    let live_socket = runtime.join("viz/rpc.sock");
    let dev_config = state_home.join("viz-dev/dev/config.toml");
    let dev_state = state_home.join("viz-dev/dev/state");
    let dev_socket = runtime.join("viz-dev/dev.sock");

    // Explicit `--config` always resolves exactly that file.
    assert_eq!(config_path(Some(&explicit))?, explicit);
    assert_eq!(
        load_selection(Some(&explicit))?.environment.as_deref(),
        Some("explicit")
    );

    if cfg!(debug_assertions) {
        // Debug defaults isolate unless explicitly opted into live paths.
        assert_eq!(Channel::current(), Channel::Dev);
        assert!(!Channel::honors_inherited_env());
        assert_eq!(config_path(None)?, dev_config);
        assert_eq!(
            ConfigRoot::resolve(None)?.path(),
            state_home.join("viz-dev/dev").as_path()
        );
        assert_eq!(StateRoot::new(None)?.path(), dev_state.as_path());
        assert_eq!(StateRoot::load(None)?.path(), dev_state.as_path());
        assert_eq!(default_socket()?.as_path(), dev_socket.as_path());
        assert_eq!(runtime_dir(), Some(runtime.join("viz-dev")));

        // Inherited `$VIZ_CONFIG` is ignored without an opt-in.
        EnvGuard::set("VIZ_CONFIG", &env_config);
        assert_eq!(config_path(None)?, dev_config);
        assert_eq!(load_selection(None)?.environment, None);
        assert_eq!(config_path(Some(&explicit))?, explicit);

        // `VIZ_DEV_SANDBOX=1` opts a debug build into `$VIZ_CONFIG`.
        EnvGuard::set(DEV_SANDBOX_ENV, "1");
        assert!(Channel::honors_inherited_env());
        assert_eq!(Channel::current(), Channel::Dev);
        assert_eq!(config_path(None)?, env_config);
        assert_eq!(load_selection(None)?.environment.as_deref(), Some("env"));
        assert_eq!(config_path(Some(&explicit))?, explicit);
        EnvGuard::clear(DEV_SANDBOX_ENV);

        // `VIZ_LIVE=1` opts into inherited `$VIZ_CONFIG` and live paths.
        EnvGuard::set(LIVE_ENV, "1");
        assert!(Channel::honors_inherited_env());
        assert_eq!(Channel::current(), Channel::Live);
        assert_eq!(config_path(None)?, env_config);
        assert_eq!(load_selection(None)?.environment.as_deref(), Some("env"));
        EnvGuard::clear("VIZ_CONFIG");
        assert_eq!(config_path(None)?, live_config);
        assert_eq!(
            ConfigRoot::resolve(None)?.path(),
            config_home.join("viz").as_path()
        );
        assert_eq!(StateRoot::new(None)?.path(), live_state.as_path());
        assert_eq!(default_socket()?.as_path(), live_socket.as_path());
        assert_eq!(runtime_dir(), Some(runtime.join("viz")));

        // Any value other than "1" leaves a debug build isolated.
        EnvGuard::set(LIVE_ENV, "0");
        assert!(!Channel::honors_inherited_env());
        assert_eq!(Channel::current(), Channel::Dev);
        assert_eq!(config_path(None)?, dev_config);
    } else {
        // Release builds always use live paths and honor inherited env.
        assert_eq!(Channel::current(), Channel::Live);
        assert!(Channel::honors_inherited_env());
        assert_eq!(config_path(None)?, live_config);
        assert_eq!(
            ConfigRoot::resolve(None)?.path(),
            config_home.join("viz").as_path()
        );
        assert_eq!(StateRoot::new(None)?.path(), live_state.as_path());
        assert_eq!(default_socket()?.as_path(), live_socket.as_path());
        assert_eq!(runtime_dir(), Some(runtime.join("viz")));

        EnvGuard::set("VIZ_CONFIG", &env_config);
        assert_eq!(config_path(None)?, env_config);
        assert_eq!(load_selection(None)?.environment.as_deref(), Some("env"));
        assert_eq!(config_path(Some(&explicit))?, explicit);
        EnvGuard::clear("VIZ_CONFIG");

        EnvGuard::set(LIVE_ENV, "0");
        assert_eq!(Channel::current(), Channel::Live);
        assert_eq!(config_path(None)?, live_config);
    }

    // The dev channel itself always resolves the isolated layout.
    assert_eq!(Channel::Dev.config_path()?, dev_config);
    assert_eq!(Channel::Dev.state_dir()?, dev_state);
    assert_eq!(
        Channel::Dev.default_socket()?.as_path(),
        dev_socket.as_path()
    );
    assert_eq!(Channel::Live.config_path()?, live_config);
    assert_eq!(Channel::Live.state_dir()?, live_state);
    assert_eq!(
        Channel::Live.default_socket()?.as_path(),
        live_socket.as_path()
    );

    // Default socket resolution is lazy: a valid runtime directory works
    // without HOME/XDG_STATE_HOME.
    EnvGuard::clear("HOME");
    EnvGuard::clear("XDG_CONFIG_HOME");
    EnvGuard::clear("XDG_STATE_HOME");
    EnvGuard::clear("STATE_DIRECTORY");
    EnvGuard::clear(LIVE_ENV);
    EnvGuard::clear(DEV_SANDBOX_ENV);
    EnvGuard::set("XDG_RUNTIME_DIR", &runtime);
    assert_eq!(
        Channel::Live.default_socket()?.as_path(),
        live_socket.as_path()
    );
    assert_eq!(
        Channel::Dev.default_socket()?.as_path(),
        dev_socket.as_path()
    );
    Ok(())
}
