//! Shared form value coercion, validation, and schema binding.

use serde_json::Value;
use viz_app::{
    protocol::{QuestionAnswer, QuestionField, QuestionFieldKind, QuestionOption},
    question::FormValues,
};

fn field(id: &str, label: &str, required: bool, kind: QuestionFieldKind) -> QuestionField {
    QuestionField {
        id: id.into(),
        label: label.into(),
        description: None,
        kind,
        required,
    }
}

#[test]
fn form_values_bind_schema_and_select_options_by_id() {
    let fields = vec![
        field(
            "note",
            "Note",
            true,
            QuestionFieldKind::Text { default: None },
        ),
        field(
            "color",
            "Color",
            false,
            QuestionFieldKind::Select {
                options: vec![
                    QuestionOption {
                        id: "red".into(),
                        label: "Red".into(),
                    },
                    QuestionOption {
                        id: "blue".into(),
                        label: "Blue".into(),
                    },
                ],
                default: Some("blue".into()),
            },
        ),
        field(
            "confirm",
            "Confirm",
            false,
            QuestionFieldKind::Boolean {
                default: Some(true),
            },
        ),
    ];
    let mut values = FormValues::new(&fields);
    assert_eq!(values.display(1), "Blue");
    assert_eq!(values.display(2), "yes");
    assert_eq!(
        values.accept().expect_err("note is required"),
        "Note is required"
    );
    assert!(values.append_text(0, "ship it"));
    assert_eq!(values.display(0), "ship it");
    assert!(values.backspace(0));
    assert_eq!(values.display(0), "ship i");
    assert!(values.select(1, "red"));
    assert!(!values.select(1, "red"));
    assert!(!values.select(1, "missing"));
    assert_eq!(values.display(1), "Red");
    assert!(values.toggle(2));
    let accepted = values.accept().expect("form accepted");
    assert_eq!(accepted.get("note"), Some(&Value::String("ship i".into())));
    assert_eq!(accepted.get("color"), Some(&Value::String("red".into())));
    assert_eq!(accepted.get("confirm"), Some(&Value::Bool(false)));
    let answer = values.answer().expect("answer built");
    assert_eq!(answer, QuestionAnswer::Accept { fields: accepted });
}
