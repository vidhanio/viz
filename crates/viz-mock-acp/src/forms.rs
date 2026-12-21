//! Typed ACP elicitation forms and permission requests.

use std::{path::Path, thread, time::Duration};

use agent_client_protocol_schema::v1::{
    CreateElicitationRequest, CreateElicitationResponse, ElicitationAction,
    ElicitationContentValue, ElicitationFormMode, ElicitationMode, ElicitationSchema,
    ElicitationSessionScope, Error, MultiSelectPropertySchema, NumberPropertySchema,
    PermissionOption, PermissionOptionKind, RequestId, RequestPermissionOutcome,
    RequestPermissionRequest, RequestPermissionResponse, SessionId, StringPropertySchema,
    ToolCallUpdate,
};

use crate::rpc::{Awaited, CancelRequestParams, Connection};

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
    conn.send_request(
        RequestId::Str(id.to_owned()),
        "elicitation/create",
        &request,
    )?;
    conn.wait_response(&RequestId::Str(id.to_owned()))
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

fn content_value_text(value: &ElicitationContentValue) -> String {
    match value {
        ElicitationContentValue::String(text) => text.clone(),
        ElicitationContentValue::Integer(number) => number.to_string(),
        ElicitationContentValue::Number(number) => format!("{number}"),
        ElicitationContentValue::Boolean(value) => value.to_string(),
        ElicitationContentValue::StringArray(items) => items.join(","),
        _ => String::new(),
    }
}

fn content_field(response: Option<&CreateElicitationResponse>, field: &str) -> String {
    let Some(response) = response else {
        return "error".to_owned();
    };
    let ElicitationAction::Accept(accept) = &response.action else {
        return "error".to_owned();
    };
    let Some(content) = accept.content.as_ref() else {
        return "error".to_owned();
    };
    content
        .get(field)
        .map_or_else(|| "error".to_owned(), content_value_text)
}

/// Sends an empty "Go ahead?" form and returns its action plus whether a
/// session cancellation arrived while waiting.
pub fn question_outcome(
    conn: &mut Connection,
    session_id: &SessionId,
    id: &str,
    withdraw: bool,
    withdraw_gate: Option<&str>,
) -> Result<(String, bool), Error> {
    let request = form_request(session_id, "Go ahead?", ElicitationSchema::new());
    conn.send_request(
        RequestId::Str(id.to_owned()),
        "elicitation/create",
        &request,
    )?;
    let withdraw = withdraw_gate.map_or(withdraw, |gate| {
        while !Path::new(gate).exists() {
            thread::sleep(Duration::from_millis(10));
        }
        true
    });
    if withdraw {
        conn.send_notification(
            "$/cancel_request",
            &CancelRequestParams {
                request_id: RequestId::Str(id.to_owned()),
            },
        )?;
    }
    let waited = conn.wait_response::<CreateElicitationResponse>(&RequestId::Str(id.to_owned()))?;
    Ok((action_text(waited.value.as_ref()), waited.cancelled))
}

/// Asks for a color and reports the answer.
pub fn ask(conn: &mut Connection, session_id: &SessionId) -> Result<String, Error> {
    let schema = ElicitationSchema::new().property(
        "color",
        StringPropertySchema::new().title("Color"),
        true,
    );
    let waited = send_form(conn, "fixture-question", session_id, "Which color?", schema)?;
    let action = action_text(waited.value.as_ref());
    if action != "accept" {
        return Ok(format!("declined {action}"));
    }
    Ok(format!(
        "color {}",
        content_field(waited.value.as_ref(), "color")
    ))
}

/// Asks for typed values and reports the answer.
pub fn ask_typed(conn: &mut Connection, session_id: &SessionId) -> Result<String, Error> {
    let tags =
        MultiSelectPropertySchema::new(vec!["alpha".to_owned(), "beta".to_owned()]).title("Tags");
    let schema = ElicitationSchema::new()
        .property("ratio", NumberPropertySchema::new().title("Ratio"), true)
        .property("tags", tags, true)
        .property("note", StringPropertySchema::new().title("Note"), true);
    let waited = send_form(conn, "fixture-typed", session_id, "Typed values?", schema)?;
    let action = action_text(waited.value.as_ref());
    if action != "accept" {
        return Ok(format!("typed declined {action}"));
    }
    Ok(format!(
        "typed ratio={} tags={} note={}",
        content_field(waited.value.as_ref(), "ratio"),
        content_field(waited.value.as_ref(), "tags"),
        content_field(waited.value.as_ref(), "note"),
    ))
}

/// Asks an empty form and reports whether it was accepted.
pub fn ask_empty(conn: &mut Connection, session_id: &SessionId) -> Result<String, Error> {
    let waited = send_form(
        conn,
        "fixture-empty",
        session_id,
        "Anything else?",
        ElicitationSchema::new(),
    )?;
    Ok(format!("empty {}", action_text(waited.value.as_ref())))
}

/// Asks a form with enough explanatory text to scroll above its first field.
pub fn form_scroll(conn: &mut Connection, session_id: &SessionId) -> Result<String, Error> {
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
    Ok(format!(
        "form-scroll {}",
        action_text(waited.value.as_ref())
    ))
}

/// Sends a fire-and-forget form question, as a harness answering before the
/// user replies does.
pub fn ask_then_end(conn: &mut Connection, session_id: &SessionId) -> Result<(), Error> {
    let id = RequestId::Str("fixture-unanswered".to_owned());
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
) -> Result<(String, bool), Error> {
    let request = RequestPermissionRequest::new(session_id.clone(), tool_call, options);
    conn.send_request(
        RequestId::Str(id.to_owned()),
        "session/request_permission",
        &request,
    )?;
    let waited = conn.wait_response::<RequestPermissionResponse>(&RequestId::Str(id.to_owned()))?;
    let outcome = waited.value.as_ref().map_or_else(
        || "error".to_owned(),
        |response| match &response.outcome {
            RequestPermissionOutcome::Cancelled => "cancelled".to_owned(),
            RequestPermissionOutcome::Selected(selected) => selected.option_id.0.to_string(),
            _ => "error".to_owned(),
        },
    );
    Ok((outcome, waited.cancelled))
}

/// Builds the standard allow-once/reject-once permission choices.
pub fn allow_once_options() -> Vec<PermissionOption> {
    vec![
        PermissionOption::new("allow", "Allow once", PermissionOptionKind::AllowOnce),
        PermissionOption::new("reject", "Reject once", PermissionOptionKind::RejectOnce),
    ]
}
