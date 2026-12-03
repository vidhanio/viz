//! Reconcile thread summary labels with the options reported by ACP.

use viz_protocol::{ConfigOption, OptionRole};

/// The model and thinking labels come from the selected choices in the latest
/// snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Labels<'a> {
    pub(crate) model: Option<&'a str>,
    pub(crate) thinking: Option<&'a str>,
}

impl<'a> Labels<'a> {
    /// A selected value without a known choice retains its identifier as the
    /// label.
    #[must_use]
    pub(crate) fn from_options(options: &'a [ConfigOption]) -> Self {
        let label = |role| {
            options
                .iter()
                .find(|option| option.role() == role)
                .and_then(ConfigOption::selected_label)
        };
        Self {
            model: label(OptionRole::Model),
            thinking: label(OptionRole::Thinking),
        }
    }
}
