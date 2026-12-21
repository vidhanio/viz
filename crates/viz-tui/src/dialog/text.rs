//! Inline text prompt dialog for free-form custom option values.

use viz_app::protocol::OptionValue;

use crate::pickers::DraftTarget;

/// One inline text prompt bound to a custom option.
#[derive(Debug)]
pub struct TextDialog {
    pub title: &'static str,
    pub prompt: String,
    pub input: String,
    pub error: String,
    pub target: DraftTarget,
    pub option_id: String,
}

impl TextDialog {
    pub fn new(target: DraftTarget, option_id: String, name: &str) -> Self {
        Self {
            title: "Option value",
            prompt: format!("{name} ({option_id})"),
            input: String::new(),
            error: String::new(),
            target,
            option_id,
        }
    }

    pub fn push_str(&mut self, text: &str) {
        self.input.push_str(text);
        self.error.clear();
    }

    pub fn backspace(&mut self) {
        let _removed = self.input.pop();
        self.error.clear();
    }

    pub fn submit(&mut self) -> Option<OptionValue> {
        let value = self.input.trim();
        if value.is_empty() {
            self.error = "value is required".into();
            return None;
        }
        Some(OptionValue::Select(value.to_owned()))
    }
}
