//! Typed-method wire contract: flat `{"method": ...}` JSON, `Method::decode`,
//! and the protocol-3 sync/catalog types.

use std::collections::BTreeMap;

use serde_json::json;
use uuid::Uuid;
use viz_protocol::{
    DeltaKind, DirectMethod, EntryData, EntryId, HarnessCapabilities, HarnessInfo, HarnessPresence,
    HarnessProbeState, Knowledge, Method, PlanEntry, PlanPriority, PlanStatus, Request, Response,
    StreamOverlay, SubscriptionId, ThreadId, TurnId, UnexpectedResponse, WaitOutcome, methods,
};

fn thread_id() -> ThreadId {
    ThreadId::from_uuid(Uuid::from_u128(1))
}

#[test]
fn params_serialize_flat_under_the_method_tag() {
    let request = Request::from(methods::ThreadGet { id: thread_id() });
    assert_eq!(
        serde_json::to_value(&request).expect("encode"),
        json!({ "method": "thread.get", "id": thread_id() })
    );
    assert_eq!(request.method(), methods::ThreadGet::NAME);

    let unit = Request::from(methods::WorkspaceSnapshot);
    assert_eq!(
        serde_json::to_value(&unit).expect("encode"),
        json!({ "method": "workspace.snapshot" })
    );
    let decoded: Request =
        serde_json::from_value(json!({ "method": "harnesses.refresh" })).expect("decode unit");
    assert_eq!(
        decoded,
        Request::HarnessesRefresh(methods::HarnessesRefresh)
    );
}

#[test]
fn thread_send_turn_id_is_optional_on_the_wire() {
    let request: Request = serde_json::from_value(json!({
        "method": "thread.send",
        "id": thread_id(),
        "text": "hi",
        "attachments": [],
    }))
    .expect("decode send without turn_id");
    assert_eq!(
        request,
        Request::ThreadSend(methods::ThreadSend {
            id: thread_id(),
            text: "hi".into(),
            attachments: Vec::new(),
            turn_id: None,
        })
    );

    let turn = TurnId::from_uuid(Uuid::from_u128(9));
    let value = serde_json::to_value(Request::from(methods::ThreadSend {
        id: thread_id(),
        text: "hi".into(),
        attachments: Vec::new(),
        turn_id: Some(turn.clone()),
    }))
    .expect("encode");
    assert_eq!(value["turn_id"], json!(turn));
}

#[test]
fn decode_accepts_only_the_answering_variant() {
    assert_eq!(methods::ThreadStop::decode(Response::Ok), Ok(()));
    assert_eq!(
        methods::ThreadWait::decode(Response::Wait {
            outcome: WaitOutcome::Timeout,
        }),
        Ok(WaitOutcome::Timeout)
    );

    let error = methods::ThreadStop::decode(Response::Wait {
        outcome: WaitOutcome::Timeout,
    })
    .expect_err("wait does not answer thread.stop");
    assert_eq!(
        error,
        UnexpectedResponse::new(
            "thread.stop",
            Response::Wait {
                outcome: WaitOutcome::Timeout,
            },
        )
    );
    assert!(
        error
            .to_string()
            .starts_with("unexpected thread.stop response")
    );
}

#[test]
fn subscription_ids_use_their_own_prefix() {
    let id = SubscriptionId::new();
    assert!(id.as_str().starts_with("sub_"));
    SubscriptionId::parse(thread_id().as_str()).expect_err("thread ids are not subscription ids");
}

#[test]
fn stream_overlay_and_plan_entries_have_readable_json() {
    let overlay = StreamOverlay {
        entry_id: EntryId::from_uuid(Uuid::from_u128(4)),
        kind: DeltaKind::Thought,
        text: "thinking…".into(),
    };
    let value = serde_json::to_value(&overlay).expect("encode overlay");
    assert_eq!(value["kind"], json!("thought"));
    assert_eq!(value["text"], json!("thinking…"));

    let plan = EntryData::Plan {
        entries: vec![PlanEntry {
            content: "write tests".into(),
            priority: PlanPriority::High,
            status: PlanStatus::InProgress,
        }],
    };
    let value = serde_json::to_value(&plan).expect("encode plan");
    assert_eq!(
        value,
        json!({
            "kind": "plan",
            "entries": [{ "content": "write tests", "priority": "high", "status": "in_progress" }],
        })
    );
    assert_eq!(
        serde_json::from_value::<EntryData>(value).expect("decode plan"),
        plan
    );
}

#[test]
fn direct_methods_are_available_independently_of_connection_management() {
    fn assert_direct<M: DirectMethod>() {}
    assert_direct::<methods::WorkspaceSnapshot>();
    assert_direct::<methods::ThreadGet>();
    assert_direct::<methods::ThreadSend>();
    assert_direct::<methods::ThreadWait>();
    assert_direct::<methods::HarnessesRefresh>();
}

#[test]
fn harness_catalog_types_default_cleanly() {
    assert_eq!(HarnessPresence::default(), HarnessPresence::Closed);
    assert_eq!(
        serde_json::to_value(HarnessPresence::Opening).expect("encode presence"),
        json!("opening")
    );
    assert_eq!(
        serde_json::to_value(HarnessProbeState::Unprobed).expect("encode unprobed"),
        json!({ "state": "unprobed" })
    );
    assert_eq!(
        serde_json::to_value(HarnessProbeState::NeedsAuth {
            message: "run login".into(),
        })
        .expect("encode probe state"),
        json!({ "state": "needs_auth", "message": "run login" })
    );

    let info: HarnessInfo = serde_json::from_value(json!({
        "id": "echo",
        "name": "Echo",
        "default": true,
        "options": [],
        "commands": [],
        "probe_state": { "state": "unprobed" },
        "capabilities": { "images": true },
    }))
    .expect("decode harness info with partial capabilities");
    assert_eq!(info.probe_state, HarnessProbeState::Unprobed);
    assert_eq!(
        info.capabilities,
        HarnessCapabilities {
            images: true,
            ..HarnessCapabilities::default()
        }
    );
    assert!(info.model_thinking.is_empty());
}

#[test]
fn harness_model_thinking_uses_knowledge_states() {
    let info: HarnessInfo = serde_json::from_value(json!({
        "id": "echo",
        "name": "Echo",
        "default": true,
        "options": [],
        "commands": [],
        "probe_state": { "state": "unprobed" },
        "model_thinking": {
            "echo": { "state": "known", "value": [
                { "value": "high", "name": "High", "description": null, "group": null }
            ] },
            "unknown": { "state": "unknown" },
            "text": { "state": "unsupported" }
        }
    }))
    .expect("decode harness info with knowledge states");
    let expected_choice = viz_protocol::OptionChoice {
        value: "high".into(),
        name: "High".into(),
        description: None,
        group: None,
    };
    assert_eq!(
        info.model_thinking,
        BTreeMap::from([
            (
                "echo".into(),
                Knowledge::Known(vec![expected_choice.clone()]),
            ),
            ("unknown".into(), Knowledge::Unknown),
            ("text".into(), Knowledge::Unsupported),
        ])
    );
    assert_eq!(
        serde_json::to_value(Knowledge::Known(vec![expected_choice])).expect("encode knowledge"),
        json!({
            "state": "known",
            "value": [{ "value": "high", "name": "High", "description": null, "group": null }],
        })
    );
    assert_eq!(
        serde_json::to_value(Knowledge::<Vec<viz_protocol::OptionChoice>>::Unknown)
            .expect("encode unknown"),
        json!({ "state": "unknown" })
    );
    assert_eq!(
        serde_json::to_value(Knowledge::<Vec<viz_protocol::OptionChoice>>::Unsupported)
            .expect("encode unsupported"),
        json!({ "state": "unsupported" })
    );
}
