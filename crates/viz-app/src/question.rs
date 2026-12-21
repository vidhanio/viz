//! Shared form values for ACP `Question::Form` prompts.

use std::collections::BTreeMap;

use serde_json::Value;
use viz_protocol::{QuestionAnswer, QuestionField, QuestionFieldKind};

/// State of one form field.
#[derive(Debug, Clone)]
enum FieldState {
    Text(String),
    Select {
        options: Vec<(String, String)>,
        selected: usize,
    },
    Boolean(bool),
}

/// One field's identity, schema metadata, and mutable value.
#[derive(Debug, Clone)]
struct FormField {
    id: String,
    label: String,
    required: bool,
    state: FieldState,
}

/// Mutable values for one structured form, bound to its field schema.
#[derive(Debug, Clone)]
pub struct FormValues {
    fields: Vec<FormField>,
}

impl FormValues {
    /// Creates field values bound to `fields`, applying defaults.
    #[must_use]
    pub fn new(fields: &[QuestionField]) -> Self {
        Self {
            fields: fields
                .iter()
                .map(|field| FormField {
                    id: field.id.clone(),
                    label: field.label.clone(),
                    required: field.required,
                    state: match &field.kind {
                        QuestionFieldKind::Text { default } => {
                            FieldState::Text(default.clone().unwrap_or_default())
                        }
                        QuestionFieldKind::Select { options, default } => FieldState::Select {
                            selected: default
                                .as_deref()
                                .and_then(|wanted| {
                                    options.iter().position(|option| option.id == wanted)
                                })
                                .unwrap_or(0),
                            options: options
                                .iter()
                                .map(|option| (option.id.clone(), option.label.clone()))
                                .collect(),
                        },
                        QuestionFieldKind::Boolean { default } => {
                            FieldState::Boolean(default.unwrap_or(false))
                        }
                    },
                })
                .collect(),
        }
    }

    /// Display value of field `index`.
    #[must_use]
    pub fn display(&self, index: usize) -> String {
        match self.fields.get(index).map(|field| &field.state) {
            Some(FieldState::Text(value)) => value.clone(),
            Some(FieldState::Select { options, selected }) => options
                .get(*selected)
                .map_or_else(String::new, |(_, label)| label.clone()),
            Some(FieldState::Boolean(value)) => if *value { "yes" } else { "no" }.to_owned(),
            None => String::new(),
        }
    }

    /// Appends `text` to text field `index`; other field kinds ignore it.
    pub fn append_text(&mut self, index: usize, text: &str) -> bool {
        let Some(FieldState::Text(value)) = self.fields.get_mut(index).map(|f| &mut f.state) else {
            return false;
        };
        value.push_str(text);
        !text.is_empty()
    }

    /// Removes the final character of text field `index`.
    pub fn backspace(&mut self, index: usize) -> bool {
        let Some(FieldState::Text(value)) = self.fields.get_mut(index).map(|f| &mut f.state) else {
            return false;
        };
        value.pop().is_some()
    }

    /// Selects `option_id` on select field `index`; unknown ids leave it
    /// unchanged.
    pub fn select(&mut self, index: usize, option_id: &str) -> bool {
        let Some(FieldState::Select { options, selected }) =
            self.fields.get_mut(index).map(|f| &mut f.state)
        else {
            return false;
        };
        let Some(next) = options.iter().position(|(id, _)| id == option_id) else {
            return false;
        };
        let changed = next != *selected;
        *selected = next;
        changed
    }

    /// Moves select field `index` to its previous or next option.
    pub fn choose(&mut self, index: usize, forward: bool) -> bool {
        let Some(FieldState::Select { options, selected }) =
            self.fields.get_mut(index).map(|f| &mut f.state)
        else {
            return false;
        };
        let next = if forward {
            (*selected + 1).min(options.len().saturating_sub(1))
        } else {
            selected.saturating_sub(1)
        };
        let changed = next != *selected;
        *selected = next;
        changed
    }

    /// Flips boolean field `index`.
    pub fn toggle(&mut self, index: usize) -> bool {
        let Some(FieldState::Boolean(value)) = self.fields.get_mut(index).map(|f| &mut f.state)
        else {
            return false;
        };
        *value = !*value;
        true
    }

    /// Validates required fields and builds the answer map.
    ///
    /// # Errors
    /// Returns the label of the first missing required field.
    pub fn accept(&self) -> Result<BTreeMap<String, Value>, String> {
        let mut values = BTreeMap::new();
        for field in &self.fields {
            if field.required
                && matches!(&field.state, FieldState::Text(value) if value.trim().is_empty())
            {
                return Err(format!("{} is required", field.label));
            }
            let value = match &field.state {
                FieldState::Text(value) => Value::String(value.clone()),
                FieldState::Select { options, selected } => Value::String(
                    options
                        .get(*selected)
                        .map_or_else(String::new, |(id, _)| id.clone()),
                ),
                FieldState::Boolean(value) => Value::Bool(*value),
            };
            values.insert(field.id.clone(), value);
        }
        Ok(values)
    }

    /// Validates required fields and builds the wire [`QuestionAnswer`].
    ///
    /// # Errors
    /// Returns the label of the first missing required field.
    pub fn answer(&self) -> Result<QuestionAnswer, String> {
        self.accept()
            .map(|fields| QuestionAnswer::Accept { fields })
    }
}
