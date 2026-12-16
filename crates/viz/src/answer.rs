use std::collections::BTreeMap;

use serde_json::Value;
use viz_protocol::QuestionAnswer;
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AnswerInput {
    pub option: Option<String>,
    pub fields: Vec<(String, Value)>,
    pub decline: bool,
    pub cancel: bool,
}
impl AnswerInput {
    pub fn resolve(self) -> Result<QuestionAnswer, String> {
        let choices = [
            self.option.is_some(),
            !self.fields.is_empty(),
            self.decline,
            self.cancel,
        ];
        if choices.iter().filter(|chosen| **chosen).count() > 1 {
            return Err("contradictory answer choices".into());
        }
        if self.cancel {
            return Ok(QuestionAnswer::Cancel);
        }
        if self.decline {
            return Ok(QuestionAnswer::Decline);
        }
        if let Some(option_id) = self.option {
            return Ok(QuestionAnswer::Permission { option_id });
        }
        let mut fields = BTreeMap::new();
        for (name, value) in self.fields {
            if fields.insert(name.clone(), value).is_some() {
                return Err(format!("answer field {name} given more than once"));
            }
        }
        Ok(QuestionAnswer::Accept { fields })
    }
}
