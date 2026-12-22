//! Environment and CLI configuration for the mock ACP harness.

use std::{
    env,
    ffi::OsString,
    fs,
    io::Write as _,
    path::{Path, PathBuf},
};

use agent_client_protocol_schema::v1::Error;

const LOG_ENV: &str = "VIZ_MOCK_ACP_PROMPT_LOG";
const RESUME_ENV: &str = "VIZ_MOCK_ACP_RESUME";
const LEGACY_MODES_ENV: &str = "VIZ_MOCK_ACP_LEGACY_MODES";
const LOAD_NO_OPTIONS_ENV: &str = "VIZ_MOCK_ACP_LOAD_NO_OPTIONS";
const LOAD_LIVE_OPTIONS_ENV: &str = "VIZ_MOCK_ACP_LOAD_LIVE_OPTIONS";
const ASK_ON_OPEN_ENV: &str = "VIZ_MOCK_ACP_ASK_ON_OPEN";
const ASK_ON_LOAD_ENV: &str = "VIZ_MOCK_ACP_ASK_ON_LOAD";
const CRASH_ON_OPEN_ENV: &str = "VIZ_MOCK_ACP_CRASH_ON_OPEN";
const CONFIG_GATE_ENV: &str = "VIZ_MOCK_ACP_CONFIG_GATE";
const PID_FILE_ENV: &str = "VIZ_MOCK_ACP_PID_FILE";
const IGNORE_SIGTERM_ENV: &str = "VIZ_MOCK_ACP_IGNORE_SIGTERM";
const NEEDS_AUTH_ENV: &str = "VIZ_MOCK_ACP_NEEDS_AUTH";
const SLOW_PROBE_MS_ENV: &str = "VIZ_MOCK_ACP_SLOW_PROBE_MS";
const LATE_OPTIONS_MS_ENV: &str = "VIZ_MOCK_ACP_LATE_OPTIONS_MS";
const DELETE_SESSION_ENV: &str = "VIZ_MOCK_ACP_DELETE_SESSION";
const DELETE_LOG_ENV: &str = "VIZ_MOCK_ACP_DELETE_LOG";
const MODEL_LOG_ENV: &str = "VIZ_MOCK_ACP_MODEL_LOG";
const REJECT_LIVE_MODEL_ENV: &str = "VIZ_MOCK_ACP_REJECT_LIVE_MODEL";
const REJECT_LIVE_OPTION_ENV: &str = "VIZ_MOCK_ACP_REJECT_LIVE_OPTION";
const IGNORE_LIVE_OPTION_ENV: &str = "VIZ_MOCK_ACP_IGNORE_LIVE_OPTION";
const NEW_SESSION_GATE_ENV: &str = "VIZ_MOCK_ACP_NEW_SESSION_GATE";
const LIVE_OPEN_GATE_ENV: &str = "VIZ_MOCK_ACP_LIVE_OPEN_GATE";
const IGNORE_MODEL_SWITCH_ONCE_ENV: &str = "VIZ_MOCK_ACP_IGNORE_MODEL_SWITCH_ONCE";
const NO_ACCESS_MODE_ENV: &str = "VIZ_MOCK_ACP_NO_ACCESS_MODE";
const SPEED_RESETS_MODEL_ENV: &str = "VIZ_MOCK_ACP_SPEED_RESETS_MODEL";

/// How earlier `echo-*` sessions can be restored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeMode {
    /// Restore through `session/load` only.
    Load,
    /// Advertise and restore through `session/resume`.
    Resume,
    /// Advertise `session/resume`, reject it, then fall back to `session/load`.
    BrokenResume,
}

impl ResumeMode {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "load" => Some(Self::Load),
            "resume" => Some(Self::Resume),
            "broken-resume" => Some(Self::BrokenResume),
            _ => None,
        }
    }

    /// Whether `initialize` advertises the `session/resume` capability.
    #[must_use]
    pub const fn advertises_resume(self) -> bool {
        matches!(self, Self::Resume | Self::BrokenResume)
    }
}

/// Typed mock harness configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent environment switches for a dev-only test harness"
)]
pub struct MockConfig {
    /// File that receives one JSON line per prompt the harness receives.
    pub log_path: Option<PathBuf>,
    /// How `echo-*` sessions may be restored.
    pub resume: Option<ResumeMode>,
    /// Advertise legacy ACP session modes instead of a `mode` config option.
    pub legacy_modes: bool,
    /// Omit `configOptions` from `session/load` responses.
    pub load_no_options: bool,
    /// Report live config options while replaying a loaded session.
    pub load_live_options: bool,
    /// Ask a form question while `session/new` is being answered.
    pub ask_on_open: bool,
    /// Ask a form question while `session/load` is replaying.
    pub ask_on_load: bool,
    /// Write `<gate>.started`, wait for `gate`, then exit during session/new.
    pub crash_on_open: Option<PathBuf>,
    /// Block the first config option update until `gate` exists.
    pub config_gate: Option<PathBuf>,
    /// File that receives this process's PID on startup.
    pub pid_file: Option<PathBuf>,
    /// Ignore SIGTERM to exercise forced SIGKILL teardown.
    pub ignore_sigterm: bool,
    /// Do not advertise or accept the ACP `systemPrompt`.
    pub no_system_prompt: bool,
    /// Fail `session/new` with ACP `AUTH_REQUIRED` (`-32000`).
    pub needs_auth: bool,
    /// Delay `session/new` by this many milliseconds.
    pub slow_probe_ms: Option<u64>,
    /// Send late `config_option_update`/`available_commands_update` after
    /// `session/new`.
    pub late_options_ms: Option<u64>,
    /// Advertise and accept `session/delete`.
    pub delete_session: bool,
    /// Append deleted session ids to this file.
    pub delete_log: Option<PathBuf>,
    /// Append each `session/set_config_option` model value to this file.
    pub model_log: Option<PathBuf>,
    /// Reject this model value on live sessions only.
    pub reject_live_model: Option<String>,
    /// Reject this option id on live sessions only.
    pub reject_live_option: Option<String>,
    /// Accept but ignore changes to this option id on live sessions only.
    pub ignore_live_option: Option<String>,
    /// Write `<gate>.started`, wait for `gate`, then finish `session/new`.
    pub new_session_gate: Option<PathBuf>,
    /// Write `<gate>.started`, wait for `gate` for live (prompt-bearing)
    /// sessions only.
    pub live_open_gate: Option<PathBuf>,
    /// Ignore the next probe model switch and delete this marker file.
    pub ignore_model_switch_once: Option<PathBuf>,
    /// Advertise no native access mode, config option, or legacy modes.
    pub no_access_mode: bool,
    /// Changing `speed` silently resets the model to `echo`.
    pub speed_resets_model: bool,
}

impl MockConfig {
    /// Reads configuration from the process environment and CLI arguments.
    #[must_use]
    pub fn from_env_and_args() -> Self {
        let args = env::args_os().skip(1).collect::<Vec<_>>();
        Self::from_lookup(&args, |name| env::var_os(name))
    }

    fn from_lookup(args: &[OsString], lookup: impl Fn(&str) -> Option<OsString>) -> Self {
        let text = |name: &str| lookup(name).and_then(|value| value.into_string().ok());
        let flag = |name: &str| lookup(name).is_some_and(|value| value.to_str() == Some("1"));
        let millis = |name: &str| text(name).and_then(|value| value.parse::<u64>().ok());
        let path = |name: &str| {
            text(name)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        Self {
            log_path: lookup(LOG_ENV)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from),
            resume: text(RESUME_ENV).and_then(|value| ResumeMode::parse(&value)),
            legacy_modes: flag(LEGACY_MODES_ENV),
            load_no_options: flag(LOAD_NO_OPTIONS_ENV),
            load_live_options: flag(LOAD_LIVE_OPTIONS_ENV),
            ask_on_open: flag(ASK_ON_OPEN_ENV),
            ask_on_load: flag(ASK_ON_LOAD_ENV),
            crash_on_open: text(CRASH_ON_OPEN_ENV)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from),
            config_gate: text(CONFIG_GATE_ENV)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from),
            pid_file: text(PID_FILE_ENV)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from),
            ignore_sigterm: flag(IGNORE_SIGTERM_ENV),
            no_system_prompt: args
                .iter()
                .any(|arg| arg.to_str() == Some("--no-system-prompt")),
            needs_auth: flag(NEEDS_AUTH_ENV),
            slow_probe_ms: millis(SLOW_PROBE_MS_ENV),
            late_options_ms: millis(LATE_OPTIONS_MS_ENV),
            delete_session: flag(DELETE_SESSION_ENV),
            delete_log: path(DELETE_LOG_ENV),
            model_log: path(MODEL_LOG_ENV),
            reject_live_model: text(REJECT_LIVE_MODEL_ENV).filter(|value| !value.is_empty()),
            reject_live_option: text(REJECT_LIVE_OPTION_ENV).filter(|value| !value.is_empty()),
            ignore_live_option: text(IGNORE_LIVE_OPTION_ENV).filter(|value| !value.is_empty()),
            new_session_gate: path(NEW_SESSION_GATE_ENV),
            live_open_gate: path(LIVE_OPEN_GATE_ENV),
            ignore_model_switch_once: path(IGNORE_MODEL_SWITCH_ONCE_ENV),
            no_access_mode: flag(NO_ACCESS_MODE_ENV),
            speed_resets_model: flag(SPEED_RESETS_MODEL_ENV),
        }
    }
}

pub fn append_line(path: &Path, value: &str) -> Result<(), Error> {
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|error| Error::new(-32603, format!("open log {}: {error}", path.display())))?;
    file.write_all(value.as_bytes())
        .and_then(|()| file.write_all(b"\n"))
        .map_err(|error| Error::new(-32603, format!("write log {}: {error}", path.display())))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str], env: &[(&str, &str)]) -> MockConfig {
        let args = args.iter().map(OsString::from).collect::<Vec<_>>();
        MockConfig::from_lookup(&args, |name| {
            env.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| OsString::from(value))
        })
    }

    #[test]
    fn defaults_are_empty() {
        assert_eq!(parse(&[], &[]), MockConfig::default());
    }

    #[test]
    fn parses_resume_modes() {
        let parse = |value| parse(&[], &[("VIZ_MOCK_ACP_RESUME", value)]).resume;
        assert_eq!(parse("load"), Some(ResumeMode::Load));
        assert_eq!(parse("resume"), Some(ResumeMode::Resume));
        assert_eq!(parse("broken-resume"), Some(ResumeMode::BrokenResume));
        assert_eq!(parse("unknown"), None);
        assert!(ResumeMode::Resume.advertises_resume());
        assert!(ResumeMode::BrokenResume.advertises_resume());
        assert!(!ResumeMode::Load.advertises_resume());
        assert_eq!(ResumeMode::parse("resume"), Some(ResumeMode::Resume));
        assert_eq!(ResumeMode::parse("load"), Some(ResumeMode::Load));
        assert_eq!(
            ResumeMode::parse("broken-resume"),
            Some(ResumeMode::BrokenResume)
        );
    }

    #[test]
    fn parses_flags_and_cli_argument() {
        let config = parse(
            &["--no-system-prompt"],
            &[
                ("VIZ_MOCK_ACP_LEGACY_MODES", "1"),
                ("VIZ_MOCK_ACP_LOAD_NO_OPTIONS", "1"),
                ("VIZ_MOCK_ACP_LOAD_LIVE_OPTIONS", "1"),
                ("VIZ_MOCK_ACP_ASK_ON_OPEN", "1"),
                ("VIZ_MOCK_ACP_ASK_ON_LOAD", "1"),
                ("VIZ_MOCK_ACP_PROMPT_LOG", "/tmp/prompts.jsonl"),
                ("VIZ_MOCK_ACP_PID_FILE", "/tmp/pid"),
                ("VIZ_MOCK_ACP_IGNORE_SIGTERM", "1"),
            ],
        );
        assert_eq!(
            config,
            MockConfig {
                log_path: Some(PathBuf::from("/tmp/prompts.jsonl")),
                resume: None,
                legacy_modes: true,
                load_no_options: true,
                load_live_options: true,
                ask_on_open: true,
                ask_on_load: true,
                crash_on_open: None,
                config_gate: None,
                pid_file: Some(PathBuf::from("/tmp/pid")),
                ignore_sigterm: true,
                no_system_prompt: true,
                ..MockConfig::default()
            }
        );
    }

    #[test]
    fn empty_log_path_and_non_one_flags_are_off() {
        let config = parse(
            &[],
            &[
                ("VIZ_MOCK_ACP_PROMPT_LOG", ""),
                ("VIZ_MOCK_ACP_LEGACY_MODES", "true"),
                ("VIZ_MOCK_ACP_ASK_ON_OPEN", "0"),
            ],
        );
        assert!(!config.legacy_modes);
        assert!(!config.ask_on_open);
        assert_eq!(config.log_path, None);
    }

    #[cfg(unix)]
    #[test]
    fn non_unicode_args_and_env_are_ignored_without_panicking() {
        use std::os::unix::ffi::OsStringExt as _;

        let bad = OsString::from_vec(vec![b'x', 0xff]);
        let args = [bad.clone()];
        let config = MockConfig::from_lookup(&args, |name| (name != LOG_ENV).then(|| bad.clone()));
        assert_eq!(config, MockConfig::default());
    }
}
