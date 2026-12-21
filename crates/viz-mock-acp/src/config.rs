//! Environment and CLI configuration for the mock ACP harness.

use std::{collections::BTreeMap, path::PathBuf};

const LOG_ENV: &str = "VIZ_MOCK_ACP_PROMPT_LOG";
const RESUME_ENV: &str = "VIZ_MOCK_ACP_RESUME";
const LEGACY_MODES_ENV: &str = "VIZ_MOCK_ACP_LEGACY_MODES";
const LOAD_NO_OPTIONS_ENV: &str = "VIZ_MOCK_ACP_LOAD_NO_OPTIONS";
const LOAD_LIVE_OPTIONS_ENV: &str = "VIZ_MOCK_ACP_LOAD_LIVE_OPTIONS";
const ASK_ON_OPEN_ENV: &str = "VIZ_MOCK_ACP_ASK_ON_OPEN";
const ASK_ON_LOAD_ENV: &str = "VIZ_MOCK_ACP_ASK_ON_LOAD";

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
    /// Do not advertise or accept the ACP `systemPrompt`.
    pub no_system_prompt: bool,
}

impl MockConfig {
    /// Reads configuration from the process environment and CLI arguments.
    #[must_use]
    pub fn from_env_and_args() -> Self {
        let args = std::env::args().skip(1).collect::<Vec<_>>();
        let env = std::env::vars().collect::<BTreeMap<_, _>>();
        Self::from_parts(&args, &env)
    }

    /// Parses configuration from explicit arguments and environment variables.
    #[must_use]
    pub fn from_parts(args: &[String], env: &BTreeMap<String, String>) -> Self {
        let flag = |name: &str| env.get(name).is_some_and(|value| value == "1");
        Self {
            log_path: env
                .get(LOG_ENV)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from),
            resume: env
                .get(RESUME_ENV)
                .and_then(|value| ResumeMode::parse(value)),
            legacy_modes: flag(LEGACY_MODES_ENV),
            load_no_options: flag(LOAD_NO_OPTIONS_ENV),
            load_live_options: flag(LOAD_LIVE_OPTIONS_ENV),
            ask_on_open: flag(ASK_ON_OPEN_ENV),
            ask_on_load: flag(ASK_ON_LOAD_ENV),
            no_system_prompt: args.iter().any(|arg| arg == "--no-system-prompt"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
        entries
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn defaults_are_empty() {
        assert_eq!(
            MockConfig::from_parts(&[], &BTreeMap::new()),
            MockConfig::default()
        );
    }

    #[test]
    fn parses_resume_modes() {
        let parse =
            |value| MockConfig::from_parts(&[], &env(&[("VIZ_MOCK_ACP_RESUME", value)])).resume;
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
        let config = MockConfig::from_parts(
            &["--no-system-prompt".to_owned()],
            &env(&[
                ("VIZ_MOCK_ACP_LEGACY_MODES", "1"),
                ("VIZ_MOCK_ACP_LOAD_NO_OPTIONS", "1"),
                ("VIZ_MOCK_ACP_LOAD_LIVE_OPTIONS", "1"),
                ("VIZ_MOCK_ACP_ASK_ON_OPEN", "1"),
                ("VIZ_MOCK_ACP_ASK_ON_LOAD", "1"),
                ("VIZ_MOCK_ACP_PROMPT_LOG", "/tmp/prompts.jsonl"),
            ]),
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
                no_system_prompt: true,
            }
        );
    }

    #[test]
    fn empty_log_path_and_non_one_flags_are_off() {
        let config = MockConfig::from_parts(
            &[],
            &env(&[
                ("VIZ_MOCK_ACP_PROMPT_LOG", ""),
                ("VIZ_MOCK_ACP_LEGACY_MODES", "true"),
                ("VIZ_MOCK_ACP_ASK_ON_OPEN", "0"),
            ]),
        );
        assert!(!config.legacy_modes);
        assert!(!config.ask_on_open);
        assert_eq!(config.log_path, None);
    }
}
