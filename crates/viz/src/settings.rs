//! Thread settings flags shared by `thread launch`, `thread set`, and
//! `agent spawn`.
use clap::Args;
use viz_protocol::{OptionValue, ThreadSettings};

/// Flags that set fields of a thread's [`ThreadSettings`].
#[derive(Debug, Args)]
pub struct SettingsArgs {
    /// Model identifier.
    #[arg(long)]
    model: Option<String>,
    /// Thinking level, selected as the harness's thought-level option.
    #[arg(long, value_name = "LEVEL")]
    thinking: Option<String>,
    /// Set a harness option as KEY=VALUE; repeatable. Values `true` and
    /// `false` select a boolean, and any other non-empty value selects a
    /// string choice.
    #[arg(long = "option", value_name = "KEY=VALUE", value_parser = parse_option)]
    options: Vec<(String, OptionValue)>,
}

impl SettingsArgs {
    /// `settings` with every given flag applied.
    pub fn apply(self, settings: ThreadSettings) -> ThreadSettings {
        let mut options = settings.options;
        options.extend(self.options);
        ThreadSettings {
            model: self.model.or(settings.model),
            thinking: self.thinking.or(settings.thinking),
            options,
        }
    }

    /// Whether no flag was given.
    pub const fn is_empty(&self) -> bool {
        self.model.is_none() && self.thinking.is_none() && self.options.is_empty()
    }
}

fn parse_option(text: &str) -> Result<(String, OptionValue), String> {
    let (key, value) = text
        .split_once('=')
        .ok_or_else(|| "expected KEY=VALUE".to_owned())?;
    if key.is_empty() {
        return Err("option key must not be empty".into());
    }
    if key.chars().any(char::is_whitespace) {
        return Err("option key must not contain whitespace".into());
    }
    if value.is_empty() {
        return Err("option value must not be empty".into());
    }
    let value = match value {
        "true" => OptionValue::Boolean(true),
        "false" => OptionValue::Boolean(false),
        other => OptionValue::Select(other.to_owned()),
    };
    Ok((key.to_owned(), value))
}

#[cfg(test)]
mod tests {
    use clap::Parser as _;
    use viz_protocol::OptionValue;

    use super::{SettingsArgs, parse_option};

    #[test]
    fn options_parse_select_and_boolean_values() {
        assert_eq!(
            parse_option("speed=fast"),
            Ok(("speed".to_owned(), OptionValue::Select("fast".to_owned())))
        );
        assert_eq!(
            parse_option("verbose=true"),
            Ok(("verbose".to_owned(), OptionValue::Boolean(true)))
        );
        assert_eq!(
            parse_option("verbose=false"),
            Ok(("verbose".to_owned(), OptionValue::Boolean(false)))
        );
        assert_eq!(
            parse_option("mode=a=b"),
            Ok(("mode".to_owned(), OptionValue::Select("a=b".to_owned())))
        );
    }

    #[test]
    fn options_reject_malformed_input() {
        assert_eq!(parse_option("speed").unwrap_err(), "expected KEY=VALUE");
        assert_eq!(
            parse_option("=fast").unwrap_err(),
            "option key must not be empty"
        );
        assert_eq!(
            parse_option("speed=").unwrap_err(),
            "option value must not be empty"
        );
        assert_eq!(
            parse_option("bad key=fast").unwrap_err(),
            "option key must not contain whitespace"
        );
    }

    #[test]
    fn repeated_option_flags_keep_the_last_value() {
        #[derive(clap::Parser)]
        struct Args {
            #[command(flatten)]
            settings: SettingsArgs,
        }
        let args = Args::try_parse_from([
            "viz",
            "--option",
            "speed=fast",
            "--option",
            "verbose=true",
            "--option",
            "speed=standard",
        ])
        .expect("parse repeated options");
        let settings = args.settings.apply(viz_protocol::ThreadSettings::default());
        assert_eq!(
            settings.options.get("speed"),
            Some(&OptionValue::Select("standard".to_owned()))
        );
        assert_eq!(
            settings.options.get("verbose"),
            Some(&OptionValue::Boolean(true))
        );
        assert_eq!(settings.options.len(), 2);
    }
}
