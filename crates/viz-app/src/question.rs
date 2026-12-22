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

/// Read-only typed view of one form field's current value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormValue<'a> {
    /// Free-form text field value.
    Text(&'a str),
    /// Select field options (`(id, label)`) and selected index.
    Select {
        /// Selectable `(id, label)` pairs in schema order.
        options: &'a [(String, String)],
        /// Index of the currently selected option.
        selected: usize,
    },
    /// Boolean field value.
    Boolean(bool),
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

    /// Number of form fields.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.fields.len()
    }

    /// Whether the form has no fields.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }

    /// Field identifier of field `index`.
    #[must_use]
    pub fn id(&self, index: usize) -> Option<&str> {
        self.fields.get(index).map(|field| field.id.as_str())
    }

    /// Display label of field `index`.
    #[must_use]
    pub fn label(&self, index: usize) -> Option<&str> {
        self.fields.get(index).map(|field| field.label.as_str())
    }

    /// Whether field `index` is required.
    #[must_use]
    pub fn required(&self, index: usize) -> Option<bool> {
        self.fields.get(index).map(|field| field.required)
    }

    /// Replaces text field `index`'s value, returning whether it changed.
    pub fn set_text(&mut self, index: usize, text: impl Into<String>) -> bool {
        let text = text.into();
        let Some(FieldState::Text(value)) =
            self.fields.get_mut(index).map(|field| &mut field.state)
        else {
            return false;
        };
        if *value == text {
            return false;
        }
        *value = text;
        true
    }

    /// Typed value of field `index`.
    #[must_use]
    pub fn value(&self, index: usize) -> Option<FormValue<'_>> {
        self.fields.get(index).map(|field| match &field.state {
            FieldState::Text(value) => FormValue::Text(value),
            FieldState::Select { options, selected } => FormValue::Select {
                options,
                selected: *selected,
            },
            FieldState::Boolean(value) => FormValue::Boolean(*value),
        })
    }

    /// Alias for [`Self::value`].
    #[must_use]
    pub fn field(&self, index: usize) -> Option<FormValue<'_>> {
        self.value(index)
    }

    /// Text field `index`'s current value, when it is a text field.
    #[must_use]
    pub fn text(&self, index: usize) -> Option<&str> {
        match self.fields.get(index).map(|field| &field.state) {
            Some(FieldState::Text(value)) => Some(value),
            Some(FieldState::Select { .. } | FieldState::Boolean(_)) | None => None,
        }
    }

    /// Select field `index`'s `(id, label)` options, or an empty slice for
    /// another field kind.
    #[must_use]
    pub fn options(&self, index: usize) -> &[(String, String)] {
        match self.fields.get(index).map(|field| &field.state) {
            Some(FieldState::Select { options, .. }) => options,
            Some(FieldState::Text(_) | FieldState::Boolean(_)) | None => &[],
        }
    }

    /// Select field `index`'s selected option id, when it is a select field.
    #[must_use]
    pub fn selected_option(&self, index: usize) -> Option<&str> {
        match self.fields.get(index).map(|field| &field.state) {
            Some(FieldState::Select { options, selected }) => {
                options.get(*selected).map(|(id, _)| id.as_str())
            }
            Some(FieldState::Text(_) | FieldState::Boolean(_)) | None => None,
        }
    }

    /// Alias for [`Self::selected_option`].
    #[must_use]
    pub fn option(&self, index: usize) -> Option<&str> {
        self.selected_option(index)
    }

    /// Select field `index`'s selected index, when it is a select field.
    #[must_use]
    pub fn selected_index(&self, index: usize) -> Option<usize> {
        match self.fields.get(index).map(|field| &field.state) {
            Some(FieldState::Select { selected, .. }) => Some(*selected),
            Some(FieldState::Text(_) | FieldState::Boolean(_)) | None => None,
        }
    }

    /// Boolean field `index`'s current value, when it is a boolean field.
    #[must_use]
    pub fn boolean(&self, index: usize) -> Option<bool> {
        match self.fields.get(index).map(|field| &field.state) {
            Some(FieldState::Boolean(value)) => Some(*value),
            Some(FieldState::Text(_) | FieldState::Select { .. }) | None => None,
        }
    }

    /// Alias for [`Self::boolean`].
    #[must_use]
    pub fn bool_value(&self, index: usize) -> Option<bool> {
        self.boolean(index)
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
            if field.required {
                let missing = match &field.state {
                    FieldState::Text(value) => value.trim().is_empty(),
                    FieldState::Select { options, .. } => options.is_empty(),
                    FieldState::Boolean(_) => false,
                };
                if missing {
                    return Err(format!("{} is required", field.label));
                }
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
