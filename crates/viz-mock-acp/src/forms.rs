//! Typed ACP elicitation forms and permission requests.

use std::{
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use agent_client_protocol_schema::v1::{
    CancelRequestNotification, CreateElicitationRequest, CreateElicitationResponse,
    ElicitationAction, ElicitationContentValue, ElicitationFormMode, ElicitationMode,
    ElicitationSchema, ElicitationSessionScope, Error, MultiSelectPropertySchema,
    NumberPropertySchema, PROTOCOL_LEVEL_METHOD_NAMES, PermissionOption, PermissionOptionKind,
    RequestId, RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse,
    SessionId, StringPropertySchema, ToolCallUpdate,
};

use crate::rpc::{Awaited, Connection, PollOutcome};

static NEXT_REQUEST: AtomicU64 = AtomicU64::new(1);

fn next_request_id(label: &str) -> RequestId {
    RequestId::Str(format!(
        "{label}-{}",
        NEXT_REQUEST.fetch_add(1, Ordering::Relaxed)
    ))
}

/// Result of a harness-initiated interaction, with cancellation observed while
/// waiting for the client's response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub value: String,
    pub cancelled: bool,
}

impl Outcome {
    /// A cancellation outcome with no value.
    #[must_use]
    pub const fn cancelled() -> Self {
        Self {
            value: String::new(),
            cancelled: true,
        }
    }

    fn value(value: impl Into<String>) -> Self {
        Self {
            value: value.into(),
            cancelled: false,
        }
    }
}

/// When to send `$/cancel_request` for an elicitation form request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Withdraw<'a> {
    /// Never withdraw the request.
    None,
    /// Withdraw immediately after sending it.
    Immediate,
    /// Withdraw once `gate` exists.
    AfterGate(&'a str),
}

#[derive(Debug, Clone, Copy)]
enum FieldKind {
    String,
    Number,
    StringArray,
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "shared validator covers boolean form fields even though no active form uses one"
        )
    )]
    Boolean,
}

impl FieldKind {
    fn parse(self, field: &str, value: &ElicitationContentValue) -> Result<String, String> {
        match (self, value) {
            (Self::String, ElicitationContentValue::String(text)) => Ok(text.clone()),
            (Self::Number, ElicitationContentValue::Number(number)) => Ok(format!("{number}")),
            (Self::StringArray, ElicitationContentValue::StringArray(items)) => Ok(items.join(",")),
            (Self::Boolean, ElicitationContentValue::Boolean(flag)) => Ok(flag.to_string()),
            _ => Err(format!("form field {field} does not match its schema type")),
        }
    }
}

fn form_request(
    session_id: &SessionId,
    message: &str,
    schema: ElicitationSchema,
) -> CreateElicitationRequest {
    let scope = ElicitationSessionScope::new(session_id.clone());
    let mode = ElicitationMode::Form(ElicitationFormMode::new(scope, schema));
    CreateElicitationRequest::new(mode, message)
}

fn send_form(
    conn: &mut Connection,
    id: &str,
    session_id: &SessionId,
    message: &str,
    schema: ElicitationSchema,
) -> Result<Awaited<CreateElicitationResponse>, Error> {
    let request = form_request(session_id, message, schema);
    let request_id = next_request_id(id);
    conn.send_request(request_id.clone(), "elicitation/create", &request)?;
    conn.wait_response(&request_id, session_id)
}

pub fn action_text(response: Option<&CreateElicitationResponse>) -> String {
    let Some(response) = response else {
        return "error".to_owned();
    };
    match &response.action {
        ElicitationAction::Accept(_) => "accept".to_owned(),
        ElicitationAction::Decline => "decline".to_owned(),
        ElicitationAction::Cancel => "cancel".to_owned(),
        ElicitationAction::Other(other) => other.action.clone(),
        _ => "error".to_owned(),
    }
}

fn content_field(
    response: Option<&CreateElicitationResponse>,
    field: &str,
    kind: FieldKind,
) -> Result<String, Error> {
    let Some(response) = response else {
        return Err(Error::new(-32603, "missing elicitation response"));
    };
    let ElicitationAction::Accept(accept) = &response.action else {
        return Err(Error::new(-32603, "elicitation form was not accepted"));
    };
    let Some(content) = accept.content.as_ref() else {
        return Err(Error::new(-32603, "accepted elicitation has no content"));
    };
    let Some(value) = content.get(field) else {
        return Err(Error::new(
            -32603,
            format!("form response is missing field {field}"),
        ));
    };
    kind.parse(field, value)
        .map_err(|message| Error::new(-32603, message))
}

fn send_cancel_request(conn: &mut Connection, request_id: &RequestId) -> Result<(), Error> {
    conn.send_notification(
        PROTOCOL_LEVEL_METHOD_NAMES.cancel_request,
        &CancelRequestNotification::new(request_id.clone()),
    )
}

enum GateWait {
    Ready,
    Cancelled,
    Eof,
}

fn wait_for_gate(
    conn: &mut Connection,
    gate: &str,
    session_id: &SessionId,
) -> Result<GateWait, Error> {
    loop {
        if Path::new(gate).exists() {
            return Ok(GateWait::Ready);
        }
        match conn.poll_message(Duration::from_millis(10), session_id)? {
            PollOutcome::Cancelled => return Ok(GateWait::Cancelled),
            PollOutcome::Eof => return Ok(GateWait::Eof),
            PollOutcome::Message | PollOutcome::Timeout => {}
        }
    }
}

/// Sends an empty "Go ahead?" form and returns its action plus whether a
/// session cancellation arrived while waiting.
pub fn question_outcome(
    conn: &mut Connection,
    session_id: &SessionId,
    id: &str,
    withdraw: Withdraw<'_>,
) -> Result<Outcome, Error> {
    let request = form_request(session_id, "Go ahead?", ElicitationSchema::new());
    let request_id = next_request_id(id);
    conn.send_request(request_id.clone(), "elicitation/create", &request)?;
    match withdraw {
        Withdraw::None => {}
        Withdraw::Immediate => send_cancel_request(conn, &request_id)?,
        Withdraw::AfterGate(gate) => match wait_for_gate(conn, gate, session_id)? {
            GateWait::Ready => send_cancel_request(conn, &request_id)?,
            GateWait::Cancelled => return Ok(Outcome::cancelled()),
            GateWait::Eof => {
                return Err(Error::new(
                    -32603,
                    "stdin closed while waiting for withdraw gate",
                ));
            }
        },
    }
    let waited = conn.wait_response::<CreateElicitationResponse>(&request_id, session_id)?;
    Ok(Outcome {
        value: action_text(waited.value.as_ref()),
        cancelled: waited.cancelled,
    })
}

/// Asks for a color and reports the answer.
pub fn ask(conn: &mut Connection, session_id: &SessionId) -> Result<Outcome, Error> {
    let schema = ElicitationSchema::new().property(
        "color",
        StringPropertySchema::new().title("Color"),
        true,
    );
    let waited = send_form(conn, "fixture-question", session_id, "Which color?", schema)?;
    if waited.cancelled {
        return Ok(Outcome::cancelled());
    }
    let action = action_text(waited.value.as_ref());
    if action != "accept" {
        return Ok(Outcome::value(format!("declined {action}")));
    }
    Ok(Outcome::value(format!(
        "color {}",
        content_field(waited.value.as_ref(), "color", FieldKind::String)?
    )))
}

/// Asks for typed values and reports the answer.
pub fn ask_typed(conn: &mut Connection, session_id: &SessionId) -> Result<Outcome, Error> {
    let tags =
        MultiSelectPropertySchema::new(vec!["alpha".to_owned(), "beta".to_owned()]).title("Tags");
    let schema = ElicitationSchema::new()
        .property("ratio", NumberPropertySchema::new().title("Ratio"), true)
        .property("tags", tags, true)
        .property("note", StringPropertySchema::new().title("Note"), true);
    let waited = send_form(conn, "fixture-typed", session_id, "Typed values?", schema)?;
    if waited.cancelled {
        return Ok(Outcome::cancelled());
    }
    let action = action_text(waited.value.as_ref());
    if action != "accept" {
        return Ok(Outcome::value(format!("typed declined {action}")));
    }
    Ok(Outcome::value(format!(
        "typed ratio={} tags={} note={}",
        content_field(waited.value.as_ref(), "ratio", FieldKind::Number)?,
        content_field(waited.value.as_ref(), "tags", FieldKind::StringArray)?,
        content_field(waited.value.as_ref(), "note", FieldKind::String)?,
    )))
}

/// Asks an empty form and reports whether it was accepted.
pub fn ask_empty(conn: &mut Connection, session_id: &SessionId) -> Result<Outcome, Error> {
    let waited = send_form(
        conn,
        "fixture-empty",
        session_id,
        "Anything else?",
        ElicitationSchema::new(),
    )?;
    if waited.cancelled {
        return Ok(Outcome::cancelled());
    }
    Ok(Outcome::value(format!(
        "empty {}",
        action_text(waited.value.as_ref())
    )))
}

/// Asks a form with enough explanatory text to scroll above its first field.
pub fn form_scroll(conn: &mut Connection, session_id: &SessionId) -> Result<Outcome, Error> {
    let message = (0..24)
        .map(|index| format!("intro line {index}"))
        .collect::<Vec<_>>()
        .join("\n");
    let schema = ElicitationSchema::new().property(
        "answer",
        StringPropertySchema::new().title("Answer"),
        true,
    );
    let waited = send_form(conn, "fixture-form-scroll", session_id, &message, schema)?;
    if waited.cancelled {
        return Ok(Outcome::cancelled());
    }
    Ok(Outcome::value(format!(
        "form-scroll {}",
        action_text(waited.value.as_ref())
    )))
}

/// Sends a fire-and-forget form question, as a harness answering before the
/// user replies does.
pub fn ask_then_end(conn: &mut Connection, session_id: &SessionId) -> Result<(), Error> {
    let id = next_request_id("fixture-unanswered");
    let request = form_request(session_id, "Go ahead?", ElicitationSchema::new());
    conn.send_request(id, "elicitation/create", &request)
}

/// Sends a permission request and returns the selected option or `cancelled`,
/// plus whether a session cancellation arrived while waiting.
pub fn permission_outcome(
    conn: &mut Connection,
    session_id: &SessionId,
    id: &str,
    options: Vec<PermissionOption>,
    tool_call: ToolCallUpdate,
) -> Result<Outcome, Error> {
    let request = RequestPermissionRequest::new(session_id.clone(), tool_call, options);
    let request_id = next_request_id(id);
    conn.send_request(request_id.clone(), "session/request_permission", &request)?;
    let waited = conn.wait_response::<RequestPermissionResponse>(&request_id, session_id)?;
    let value = waited.value.as_ref().map_or_else(
        || "error".to_owned(),
        |response| match &response.outcome {
            RequestPermissionOutcome::Cancelled => "cancelled".to_owned(),
            RequestPermissionOutcome::Selected(selected) => selected.option_id.0.to_string(),
            _ => "error".to_owned(),
        },
    );
    Ok(Outcome {
        value,
        cancelled: waited.cancelled,
    })
}

/// Builds the standard allow-once/reject-once permission choices.
pub fn allow_once_options() -> Vec<PermissionOption> {
    vec![
        PermissionOption::new("allow", "Allow once", PermissionOptionKind::AllowOnce),
        PermissionOption::new("reject", "Reject once", PermissionOptionKind::RejectOnce),
    ]
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use agent_client_protocol_schema::v1::ElicitationAcceptAction;

    use super::*;

    fn accepted(fields: &[(&str, ElicitationContentValue)]) -> CreateElicitationResponse {
        let content = fields
            .iter()
            .map(|(name, value)| ((*name).to_owned(), value.clone()))
            .collect::<BTreeMap<_, _>>();
        CreateElicitationResponse::new(ElicitationAction::Accept(
            ElicitationAcceptAction::new().content(content),
        ))
    }

    #[test]
    fn exact_content_variants_are_required_and_malformed_types_rejected() {
        let response = accepted(&[
            ("ratio", ElicitationContentValue::Number(1.5)),
            (
                "tags",
                ElicitationContentValue::StringArray(vec!["alpha".to_owned(), "beta".to_owned()]),
            ),
            ("note", ElicitationContentValue::String("ok".to_owned())),
            ("flag", ElicitationContentValue::Boolean(true)),
        ]);
        assert_eq!(
            content_field(Some(&response), "ratio", FieldKind::Number).expect("ratio is a number"),
            "1.5"
        );
        assert_eq!(
            content_field(Some(&response), "tags", FieldKind::StringArray)
                .expect("tags is a string array"),
            "alpha,beta"
        );
        assert_eq!(
            content_field(Some(&response), "note", FieldKind::String).expect("note is a string"),
            "ok"
        );
        assert_eq!(
            content_field(Some(&response), "flag", FieldKind::Boolean).expect("flag is a boolean"),
            "true"
        );

        let wrong_ratio = accepted(&[("ratio", ElicitationContentValue::String("1.5".into()))]);
        assert!(
            content_field(Some(&wrong_ratio), "ratio", FieldKind::Number).is_err(),
            "a string ratio must be rejected"
        );
        let wrong_tags =
            accepted(&[("tags", ElicitationContentValue::String("alpha,beta".into()))]);
        assert!(
            content_field(Some(&wrong_tags), "tags", FieldKind::StringArray).is_err(),
            "a string tags value must be rejected"
        );
        let wrong_note = accepted(&[(
            "note",
            ElicitationContentValue::StringArray(vec!["ok".into()]),
        )]);
        assert!(
            content_field(Some(&wrong_note), "note", FieldKind::String).is_err(),
            "an array note must be rejected"
        );
        let wrong_flag = accepted(&[("flag", ElicitationContentValue::String("true".into()))]);
        assert!(
            content_field(Some(&wrong_flag), "flag", FieldKind::Boolean).is_err(),
            "a string boolean must be rejected"
        );
        assert!(
            content_field(Some(&response), "missing", FieldKind::String).is_err(),
            "a missing field must be rejected"
        );
    }
}
