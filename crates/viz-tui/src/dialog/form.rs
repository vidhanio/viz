use crossterm::event::{KeyCode as Code, KeyEvent, KeyModifiers as Mods};
use viz_app::{
    ThreadKey,
    protocol::{Question, QuestionAnswer, QuestionField, RequestId},
    question::FormValues,
};

#[derive(Debug)]
pub struct Form {
    pub key: ThreadKey,
    pub question: Question,
    pub values: FormValues,
    pub index: usize,
    pub error: String,
    pub submitting: bool,
}

impl Form {
    pub fn new(key: ThreadKey, question: Question) -> Self {
        let Question::Form { fields, .. } = &question;
        let values = FormValues::new(fields);
        Self {
            key,
            question,
            values,
            index: 0,
            error: String::new(),
            submitting: false,
        }
    }

    pub fn fields(&self) -> &[QuestionField] {
        let Question::Form { fields, .. } = &self.question;
        fields
    }

    pub const fn id(&self) -> &RequestId {
        self.question.id()
    }

    pub fn mark_submitting(&mut self) {
        self.submitting = true;
        self.error.clear();
    }

    pub fn fail(&mut self, error: impl Into<String>) {
        self.submitting = false;
        self.error = error.into();
    }

    pub fn paste(&mut self, text: &str) -> bool {
        if self.submitting {
            return false;
        }
        let changed = self.values.append_text(self.index, text);
        if changed {
            self.error.clear();
        }
        changed
    }

    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "ignore keys unrelated to form input"
    )]
    pub fn key(&mut self, key: KeyEvent) -> Option<QuestionAnswer> {
        if self.submitting {
            return None;
        }
        if key.code == Code::Esc {
            return Some(QuestionAnswer::Cancel);
        }
        if key.modifiers.contains(Mods::CONTROL) {
            return match key.code {
                Code::Char('d' | 'D') => Some(QuestionAnswer::Decline),
                Code::Char('c' | 'C') => Some(QuestionAnswer::Cancel),
                _ => None,
            };
        }
        if key.modifiers.contains(Mods::ALT) {
            return None;
        }
        let count = self.fields().len().max(1);
        let index = self.index;
        match key.code {
            Code::Tab | Code::Down => {
                self.index = (index + 1) % count;
                self.error.clear();
            }
            Code::BackTab | Code::Up => {
                self.index = (index + count - 1) % count;
                self.error.clear();
            }
            Code::Left | Code::Right => {
                if self.values.choose(index, key.code == Code::Right) {
                    self.error.clear();
                }
            }
            Code::Backspace => {
                if self.values.backspace(index) {
                    self.error.clear();
                }
            }
            Code::Char(ch) => {
                if ch.is_control() {
                    return None;
                }
                if (ch != ' ' || !self.values.toggle(index))
                    && !self.values.append_text(index, &ch.to_string())
                {
                    return None;
                }
                self.error.clear();
            }
            Code::Enter => match self.values.answer() {
                Ok(value) => return Some(value),
                Err(error) => self.error = error,
            },
            _ => {}
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use viz_app::{
        EnvId, ThreadKey,
        protocol::{Question, QuestionField, QuestionFieldKind, RequestId, ThreadId},
    };

    use super::{Code, Form, KeyEvent, Mods, QuestionAnswer};

    fn form() -> Form {
        let question = Question::Form {
            id: RequestId::new(),
            message: "Message".into(),
            fields: vec![QuestionField {
                id: "value".into(),
                label: "Value".into(),
                description: None,
                kind: QuestionFieldKind::Text {
                    default: Some("a".into()),
                },
                required: false,
            }],
        };
        Form::new(ThreadKey::new(EnvId::local(), ThreadId::new()), question)
    }

    #[test]
    fn form_rejects_modified_character_keys() {
        let mut form = form();
        assert!(
            form.key(KeyEvent::new(Code::Char('z'), Mods::ALT))
                .is_none()
        );
        assert!(
            form.key(KeyEvent::new(Code::Char('z'), Mods::CONTROL))
                .is_none()
        );
        assert_eq!(form.values.display(0), "a");
        assert!(
            form.key(KeyEvent::new(Code::Char('z'), Mods::NONE))
                .is_none()
        );
        assert_eq!(form.values.display(0), "az");
        assert_eq!(
            form.key(KeyEvent::new(Code::Char('d'), Mods::CONTROL)),
            Some(QuestionAnswer::Decline)
        );
    }
}
