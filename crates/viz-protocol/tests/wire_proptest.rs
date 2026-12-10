//! Property tests for `viz-protocol` wire round-trips, independent
//! `snake_case` JSON shapes, and invalid-input rejection.

use std::{collections::BTreeMap, num::NonZeroU32};

use proptest::prelude::*;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use viz_protocol::{
    AgentInfo, AnswerRequest, AnsweredBy, BlobDigest, Body, CancelDelivery, CancelWork,
    DeliveryCancelled, Draft, DraftId, DraftLaunch, DraftTarget, DraftWritten, EntryId, FieldKind,
    FieldOption, FileChange, ForkThread, FormValue, HarnessRequestId, HostId, IdempotencyKey, Json,
    Launched, NoticeSeverity, Patch, Placement, Plan, PlanContent, ProjectId, Prompt,
    PromptAttachment, QuestionField, RequestAnswer, RequestBody, RequestBodyView, RequestState,
    RunId, RunState, RunStatus, SaveDraft, SessionMessageRecord, SessionNotice, StopReason,
    StopScope, StopThread, SubagentInfo, SubagentState, ThreadChange, ThreadId, ToolContent,
    ToolDiff, VizUri, WireBytes, Withdrawal, WorkItem, WorktreeTarget, decode, encode,
};

fn assert_round_trip<T>(value: &T) -> Value
where
    T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let postcard_bytes = encode(value).expect("encode postcard wire value");
    let postcard_decoded: T = decode(&postcard_bytes).expect("decode postcard wire value");
    assert_eq!(
        &postcard_decoded,
        value,
        "postcard round-trip mismatch ({} bytes)",
        postcard_bytes.len()
    );

    let encoded = serde_json::to_value(value).expect("serialize json wire value");
    let decoded: T = serde_json::from_value(encoded.clone()).expect("deserialize json wire value");
    assert_eq!(&decoded, value, "json round-trip mismatch for {encoded}");
    encoded
}

/// Asserts that every object key outside user-controlled maps is lowercase
/// `snake_case` (no uppercase ASCII letters).
fn assert_snake_case_keys(value: &Value, skip_map_keys: &[&str]) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                assert!(
                    !key.bytes().any(|byte| byte.is_ascii_uppercase()),
                    "non-snake_case wire key `{key}` in {value}"
                );
                if !skip_map_keys.contains(&key.as_str()) {
                    assert_snake_case_keys(child, skip_map_keys);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                assert_snake_case_keys(item, skip_map_keys);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}

/// Collects every wire method name from [`viz_protocol::operations`].
use viz_protocol::flat_operations;

macro_rules! method_names {
    ($($lane:ident $params:ty => $name:literal, $response:ty, $scope:ident, $write:ident, $payload:ident;)*) => {
        [$($name),*]
    };
}

#[test]
fn rpc_method_names_are_snake_case() {
    for name in viz_protocol::operations!(flat_operations, method_names) {
        assert!(
            name.split('.').all(|segment| {
                !segment.is_empty()
                    && segment
                        .bytes()
                        .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
            }),
            "RPC method `{name}` is not dot-separated snake_case"
        );
    }
}

fn arb_thread_id() -> impl Strategy<Value = ThreadId> {
    any::<u128>().prop_map(ThreadId::from_u128)
}

/// A thread ID whose hex form has at least one `a`–`f` nibble, so
/// uppercasing it changes the text.
fn arb_lettered_thread_id() -> impl Strategy<Value = ThreadId> {
    (any::<u128>(), 0..32_u32, 0xa..=0xf_u128).prop_map(|(bits, nibble, letter)| {
        let shift = nibble * 4;
        ThreadId::from_u128((bits & !(0xf << shift)) | (letter << shift))
    })
}

fn arb_run_id() -> impl Strategy<Value = RunId> {
    any::<u128>().prop_map(RunId::from_u128)
}

fn arb_entry_id() -> impl Strategy<Value = EntryId> {
    any::<u128>().prop_map(EntryId::from_u128)
}

fn arb_request_id() -> impl Strategy<Value = HarnessRequestId> {
    any::<u128>().prop_map(HarnessRequestId::from_u128)
}

fn arb_project_id() -> impl Strategy<Value = ProjectId> {
    any::<u128>().prop_map(ProjectId::from_u128)
}

fn arb_blob_digest() -> impl Strategy<Value = BlobDigest> {
    prop::collection::vec(0_u8..16, 64).prop_map(|nibbles| {
        let hex: String = nibbles
            .into_iter()
            .map(|nibble| char::from_digit(u32::from(nibble), 16).expect("hex nibble"))
            .collect();
        BlobDigest::try_from(hex).expect("64 lowercase hex chars")
    })
}

fn arb_idempotency_key() -> impl Strategy<Value = IdempotencyKey> {
    "[A-Za-z0-9_.:/-]{1,64}".prop_map(|text| IdempotencyKey::try_from(text).expect("valid key"))
}

fn arb_host_id() -> impl Strategy<Value = HostId> {
    "[A-Za-z0-9_.:/-]{1,64}".prop_map(|text| HostId::try_from(text).expect("valid host id"))
}

fn arb_segment() -> impl Strategy<Value = String> {
    "[a-zA-Z0-9._-]{1,24}".prop_filter("normalized path segment", |seg| {
        !matches!(seg.as_str(), "." | "..")
    })
}

fn arb_viz_uri() -> impl Strategy<Value = VizUri> {
    let thread = (arb_thread_id(), prop::option::of(arb_entry_id()))
        .prop_map(|(thread, entry)| VizUri::Thread { thread, entry });
    let entry = arb_entry_id().prop_map(|entry| VizUri::Entry { entry });
    let run = arb_run_id().prop_map(|run| VizUri::Run { run });
    let request = arb_request_id().prop_map(|request| VizUri::Request { request });
    let project = arb_project_id().prop_map(|project| VizUri::Project { project });
    let file = (
        arb_segment(),
        arb_segment(),
        prop::option::of((1_u32..500, 0_u32..100)),
    )
        .prop_map(|(dir, name, span)| VizUri::File {
            path: format!("{dir}/{name}"),
            lines: span.map(|(start, delta)| {
                (
                    NonZeroU32::new(start).expect("non-zero"),
                    NonZeroU32::new(start + delta).expect("non-zero"),
                )
            }),
        });
    let attachment =
        (arb_thread_id(), arb_segment()).prop_map(|(thread, id)| VizUri::Attachment { thread, id });
    let model = (
        prop::option::of(arb_segment().prop_filter("not wildcard", |seg| seg != "_")),
        arb_segment(),
        prop::option::of(arb_segment()),
    )
        .prop_map(|(harness, model, thinking)| VizUri::Model {
            harness,
            model,
            thinking,
        });

    prop_oneof![
        thread, entry, run, request, project, file, attachment, model,
    ]
}

fn arb_run_state() -> impl Strategy<Value = RunState> {
    prop_oneof![
        Just(RunState::Queued),
        Just(RunState::Running),
        prop::option::of(".{0,40}").prop_map(|answer| RunState::Completed { answer }),
        prop::option::of(".{0,40}").prop_map(|error| RunState::Failed { error }),
        Just(RunState::Cancelled),
        prop::option::of(".{0,40}").prop_map(|error| RunState::Interrupted { error }),
    ]
}

fn arb_form_value() -> impl Strategy<Value = FormValue> {
    prop_oneof![
        any::<bool>().prop_map(FormValue::Boolean),
        (-10_000_i64..10_000_i64)
            .prop_map(|number| FormValue::Number(Json(serde_json::Number::from(number)))),
        "[a-zA-Z0-9 _-]{0,32}".prop_map(FormValue::Text),
        prop::collection::vec("[a-zA-Z0-9_-]{1,12}", 0..4).prop_map(FormValue::Choices),
    ]
}

fn arb_request_state() -> impl Strategy<Value = RequestState> {
    let answered_by = prop_oneof![
        Just(AnsweredBy::User),
        arb_thread_id().prop_map(AnsweredBy::Agent),
    ];
    let answer = prop_oneof![
        prop::collection::btree_map("[a-z_]{1,12}", arb_form_value(), 0..3)
            .prop_map(|fields| RequestAnswer::Accept { fields }),
        Just(RequestAnswer::Decline),
    ];
    let withdrawal = prop_oneof![
        Just(Withdrawal::Cancelled),
        Just(Withdrawal::Steered),
        Just(Withdrawal::Harness),
        Just(Withdrawal::TurnEnded),
        Just(Withdrawal::Restarted),
    ];
    prop_oneof![
        Just(RequestState::Pending),
        (0_i64..10_000_000, answered_by, answer)
            .prop_map(|(at, by, answer)| RequestState::Answered { at, by, answer }),
        (0_i64..10_000_000, withdrawal)
            .prop_map(|(at, reason)| RequestState::Withdrawn { at, reason }),
    ]
}

fn arb_work_item() -> impl Strategy<Value = WorkItem> {
    prop_oneof![
        arb_segment().prop_map(|id| WorkItem::Terminal { id }),
        arb_segment().prop_map(|id| WorkItem::ToolCall { id }),
        arb_segment().prop_map(|session_id| WorkItem::Subagent { session_id }),
    ]
}

fn arb_file_change() -> impl Strategy<Value = FileChange> {
    prop_oneof![
        Just(FileChange::Add),
        Just(FileChange::Delete),
        Just(FileChange::Modify),
        arb_segment().prop_map(|from| FileChange::Move { from }),
        arb_segment().prop_map(|from| FileChange::Copy { from }),
    ]
}

fn arb_worktree_target() -> impl Strategy<Value = WorktreeTarget> {
    prop_oneof![
        Just(WorktreeTarget::Local),
        prop::option::of(arb_segment()).prop_map(|base| WorktreeTarget::New { base, branch: None }),
        arb_segment().prop_map(|path| WorktreeTarget::Existing {
            path: format!("/tmp/{path}"),
        }),
    ]
}

proptest! {
    /// Cancelling one piece of live work and a hunk of a multi-file edit
    /// cross the wire unchanged.
    #[test]
    fn live_work_and_file_diffs_round_trip(
        thread in arb_thread_id(),
        item in arb_work_item(),
        change in arb_file_change(),
        old_text in prop::option::of(".{0,40}"),
        new_text in ".{0,40}",
        skip in any::<u32>(),
    ) {
        let cancel = CancelWork { thread, item };
        assert_snake_case_keys(&assert_round_trip(&cancel), &[]);
        let mut diff = ToolDiff::new("/repo/src/lib.rs".to_owned(), old_text, new_text);
        diff.change = change;
        diff.skip = skip;
        assert_snake_case_keys(&assert_round_trip(&ToolContent::Diff(diff)), &[]);
    }

    #[test]
    fn prefixed_ids_and_keys_round_trip(
        thread in arb_thread_id(),
        run in arb_run_id(),
        entry in arb_entry_id(),
        request in arb_request_id(),
        project in arb_project_id(),
        digest in arb_blob_digest(),
        key in arb_idempotency_key(),
        host in arb_host_id(),
    ) {
        let draft = DraftId::for_thread(thread);
        assert_eq!(draft.as_uuid(), thread.as_uuid());

        for (encoded, prefix) in [
            (assert_round_trip(&thread), "thr_"),
            (assert_round_trip(&run), "run_"),
            (assert_round_trip(&entry), "ent_"),
            (assert_round_trip(&request), "req_"),
            (assert_round_trip(&project), "prj_"),
            (assert_round_trip(&draft), "drf_"),
        ] {
            let text = encoded.as_str().expect("id serializes as string");
            prop_assert!(text.starts_with(prefix), "missing prefix {prefix}: {text}");
            prop_assert_eq!(text.len(), prefix.len() + 36);
        }
        assert_round_trip(&digest);
        assert_round_trip(&key);
        assert_round_trip(&host);
    }

    #[test]
    fn viz_uri_display_and_parse_round_trip(uri in arb_viz_uri()) {
        let rendered = uri.to_string();
        prop_assert!(rendered.starts_with("viz://"), "unexpected URI: {rendered}");
        let parsed = VizUri::parse(&rendered);
        prop_assert_eq!(parsed, Some(uri));
    }

    #[test]
    fn wire_envelopes_round_trip_with_snake_case_keys(
        thread in arb_thread_id(),
        run in arb_run_id(),
        request in arb_request_id(),
        digest in arb_blob_digest(),
        key in arb_idempotency_key(),
        run_state in arb_run_state(),
        req_state in arb_request_state(),
        worktree in arb_worktree_target(),
        revision in prop::option::of(1_u64..10_000),
    ) {
        let mut prompt = Prompt::new("hello world");
        prompt.append_attachment(PromptAttachment {
            id: digest.to_string(),
            name: "note.txt".to_owned(),
            mime: "text/plain".to_owned(),
        });
        assert_snake_case_keys(&assert_round_trip(&prompt), &[]);
        assert_snake_case_keys(&assert_round_trip(&run_state), &[]);
        assert_snake_case_keys(&assert_round_trip(&req_state), &["fields"]);

        let save_draft = SaveDraft {
            draft: Draft {
                id: DraftId::for_thread(thread),
                target: DraftTarget::Thread { thread },
                prompt: prompt.clone(),
                updated_at: 1_700_000_000_000,
            },
            expected_revision: revision,
        };
        assert_snake_case_keys(&assert_round_trip(&save_draft), &[]);

        let launch_draft = Draft {
            id: DraftId::from_u128(thread.as_uuid().as_u128()),
            target: DraftTarget::Launch(Box::new(DraftLaunch {
                placement: Placement {
                    harness: Some("echo".to_owned()),
                    project: Some("/repo".to_owned()),
                    worktree: Some(worktree),
                    model: None,
                    thinking: None,
                },
                remote_base: revision.is_some(),
                options: BTreeMap::new(),
            })),
            prompt,
            updated_at: 42,
        };
        assert_snake_case_keys(&assert_round_trip(&launch_draft), &["options"]);

        let cancel = CancelDelivery { thread, request_id: key };
        assert_snake_case_keys(&assert_round_trip(&cancel), &[]);

        let decision = DeliveryCancelled::Accepted {
            launched: Launched { thread, run: Some(run) },
        };
        assert_snake_case_keys(&assert_round_trip(&decision), &[]);

        let stop = StopThread {
            thread,
            scope: StopScope::Run { run },
        };
        assert_snake_case_keys(&assert_round_trip(&stop), &[]);

        let answer = AnswerRequest {
            thread,
            request,
            answer: RequestAnswer::Decline,
            on_behalf_of: Some(thread),
        };
        assert_snake_case_keys(&assert_round_trip(&answer), &[]);

        let fork = ForkThread {
            thread,
            title: Some("Forked".to_owned()),
        };
        assert_snake_case_keys(&assert_round_trip(&fork), &[]);

        let notice = ThreadChange::Notice(SessionNotice {
            severity: NoticeSeverity::Warning,
            title: "Quota low".to_owned(),
            description: Some("Switch models soon".to_owned()),
        });
        assert_snake_case_keys(&assert_round_trip(&notice), &[]);

        let removed_plan = Plan {
            id: Some("plan-1".to_owned()),
            at: Some(42),
            content: PlanContent::Removed,
        };
        assert_snake_case_keys(&assert_round_trip(&removed_plan), &[]);

        let url_req = RequestBodyView::Inline(RequestBody::Url {
            message: "Sign in".to_owned(),
            url: "https://example.com/auth".to_owned(),
            elicitation_id: "elic-1".to_owned(),
        });
        assert_snake_case_keys(&assert_round_trip(&url_req), &[]);

        let agent = AgentInfo {
            name: "viz-echo".to_owned(),
            version: "1.0.0".to_owned(),
            title: Some("Viz Echo".to_owned()),
        };
        assert_snake_case_keys(&assert_round_trip(&agent), &[]);

        for state in [
            None,
            Some(SubagentState::Running),
            Some(SubagentState::Idle { stop_reason: None }),
            Some(SubagentState::Idle {
                stop_reason: Some(StopReason::EndTurn),
            }),
            Some(SubagentState::Idle {
                stop_reason: Some(StopReason::Cancelled),
            }),
            Some(SubagentState::RequiresAction),
            Some(SubagentState::Unknown),
        ] {
            let info = SubagentInfo {
                session_id: "child-1".to_owned(),
                title: Some("Researcher".to_owned()),
                description: Some("Reads docs".to_owned()),
                state,
                can_cancel: revision.is_some(),
                cwd: Some("/repo".to_owned()),
            };
            assert_snake_case_keys(&assert_round_trip(&info), &[]);
        }

        let session_msg = Body::SessionMessage(SessionMessageRecord {
            id: "msg-1".to_owned(),
            sender_session_id: Some("parent".to_owned()),
            recipient_session_id: Some("child-1".to_owned()),
            text: "Please check the build".to_owned(),
        });
        assert_snake_case_keys(&assert_round_trip(&session_msg), &[]);

        let tool_session = ToolContent::Session {
            session_id: "child-1".to_owned(),
        };
        assert_snake_case_keys(&assert_round_trip(&tool_session), &[]);
    }

    #[test]
    fn rejects_malformed_prefixed_ids(
        raw in "[A-Za-z0-9_ -]{0,48}",
        thread in arb_lettered_thread_id(),
    ) {
        // Wrong prefix: a valid run_ string never parses as ThreadId or DraftId.
        let run_str = RunId::from_uuid(thread.as_uuid()).to_string();
        prop_assert!(run_str.parse::<ThreadId>().is_err());
        prop_assert!(run_str.parse::<DraftId>().is_err());

        // Uppercase hex UUID digits are rejected on wire even with valid prefix.
        let upper = format!(
            "thr_{}",
            thread.as_uuid().hyphenated().to_string().to_uppercase()
        );
        prop_assert!(upper.parse::<ThreadId>().is_err());

        // Arbitrary non-UUID strings are rejected by serde too.
        if !raw.starts_with("thr_") || raw.len() != 40 {
            let as_json = Value::String(raw);
            prop_assert!(serde_json::from_value::<ThreadId>(as_json).is_err());
        }
    }

    #[test]
    fn rejects_invalid_blob_digests_and_keys(
        bad_len in "[0-9a-f]{0,63}|[0-9a-f]{65,80}",
        upper_hex in "[0-9a-f]{63}[A-F]",
        overlong in "[a-z]{257,300}",
        with_ctrl in "[a-z]{1,8}[\x00-\x1f][a-z]{0,8}",
    ) {
        prop_assert!(BlobDigest::try_from(bad_len).is_err());
        prop_assert!(BlobDigest::try_from(upper_hex).is_err());
        prop_assert!(serde_json::from_value::<BlobDigest>(json!("not-a-digest")).is_err());

        prop_assert!(IdempotencyKey::try_from(String::new()).is_err());
        prop_assert!(IdempotencyKey::try_from(overlong.clone()).is_err());
        prop_assert!(IdempotencyKey::try_from(with_ctrl.clone()).is_err());
        prop_assert!(HostId::try_from(String::new()).is_err());
        prop_assert!(HostId::try_from(overlong).is_err());
        prop_assert!(HostId::try_from(with_ctrl).is_err());
    }

    #[test]
    fn rejects_malformed_viz_uris(
        scheme in "(http|https|file|ftp|ssh)",
        host in "[a-z]{1,12}",
        path in "[a-z0-9/_-]{0,24}",
    ) {
        prop_assert_eq!(VizUri::parse(&format!("{scheme}://{host}/{path}")), None);
        prop_assert_eq!(VizUri::parse(&format!("viz://unknown/{path}")), None);
        prop_assert_eq!(VizUri::parse("viz://thread/not-a-uuid"), None);
        prop_assert_eq!(VizUri::parse("viz://file/a/."), None);
        prop_assert_eq!(VizUri::parse("viz://file/a/.."), None);
        prop_assert_eq!(VizUri::parse(" viz://file/ok"), None);
    }
}

/// Independent expected `snake_case` JSON shapes (externally tagged, matching
/// postcard's serde conventions) and compact postcard binary properties.
#[test]
fn independent_expected_run_and_delivery_wire_shapes() {
    let thread = ThreadId::from_u128(1);
    let run = RunId::from_u128(2);
    let key = IdempotencyKey::try_from("req-key-1".to_owned()).expect("valid key");

    // Prefixed UUIDs are 16 raw bytes in postcard.
    assert_eq!(encode(&thread).expect("encode id").len(), 16);
    assert_eq!(encode(&run).expect("encode id").len(), 16);

    // WireBytes stays raw in postcard and base64 in JSON.
    let raw = WireBytes(vec![0, 1, 2, 255]);
    assert_eq!(encode(&raw).expect("encode bytes"), vec![4, 0, 1, 2, 255]);
    assert_eq!(
        serde_json::to_value(&raw).expect("json bytes"),
        json!("AAEC/w==")
    );

    // Patch is a regular 3-variant enum.
    for patch in [Patch::Keep, Patch::Clear, Patch::Set("hello".to_owned())] {
        assert_round_trip(&patch);
    }

    let expected_state = json!("cancelled");
    assert_eq!(
        serde_json::to_value(RunState::Cancelled).expect("encode"),
        expected_state
    );
    assert_eq!(
        serde_json::from_value::<RunState>(expected_state).expect("decode"),
        RunState::Cancelled
    );

    let expected_fenced = json!("fenced");
    assert_eq!(
        serde_json::to_value(DeliveryCancelled::Fenced).expect("encode"),
        expected_fenced
    );
    let expected_accepted = json!({
        "accepted": {
            "launched": {
                "thread": thread.to_string(),
                "run": run.to_string(),
            }
        }
    });
    assert_eq!(
        serde_json::to_value(DeliveryCancelled::Accepted {
            launched: Launched {
                thread,
                run: Some(run),
            },
        })
        .expect("encode"),
        expected_accepted
    );

    let extra_field = json!({
        "thread": thread.to_string(),
        "request_id": key.as_str(),
        "unexpected": true,
    });
    serde_json::from_value::<CancelDelivery>(extra_field).expect_err("extra field rejected");
    serde_json::from_value::<RunStatus>(json!("bogus")).expect_err("unknown status rejected");
}

/// Independent expected `snake_case` JSON shapes for requests.
#[test]
fn independent_expected_request_wire_shapes() {
    let expected_deferred = json!({
        "deferred": {
            "message_preview": "Big form",
        }
    });
    assert_eq!(
        serde_json::to_value(RequestBodyView::Deferred {
            message_preview: "Big form".to_owned(),
        })
        .expect("encode"),
        expected_deferred
    );

    let expected_inline = json!({
        "inline": {
            "question": {
                "message": "Pick one",
                "fields": [{
                    "name": "color",
                    "title": "Color",
                    "description": null,
                    "required": true,
                    "kind": "choices",
                    "options": [{ "value": "red", "label": "Red", "description": null }],
                }],
            }
        }
    });
    assert_eq!(
        serde_json::to_value(RequestBodyView::Inline(RequestBody::Question {
            message: "Pick one".to_owned(),
            fields: vec![QuestionField {
                name: "color".to_owned(),
                title: "Color".to_owned(),
                description: None,
                required: true,
                kind: FieldKind::Choices,
                options: vec![FieldOption {
                    value: "red".to_owned(),
                    label: "Red".to_owned(),
                    description: None,
                }],
            }],
        }))
        .expect("encode"),
        expected_inline
    );
}

/// Independent expected `snake_case` JSON shapes for drafts.
#[test]
fn independent_expected_draft_wire_shapes() {
    let thread = ThreadId::from_u128(1);
    let draft_id = DraftId::for_thread(thread);

    let expected_conflict = json!({ "conflict": { "revision": 7 } });
    assert_eq!(
        serde_json::to_value(DraftWritten::Conflict { revision: Some(7) }).expect("encode"),
        expected_conflict
    );

    let expected_save = json!({
        "draft": {
            "id": draft_id.to_string(),
            "target": {
                "thread": {
                    "thread": thread.to_string(),
                }
            },
            "prompt": { "text": "draft text", "refs": [] },
            "updated_at": 100,
        },
        "expected_revision": 3,
    });
    assert_eq!(
        serde_json::to_value(SaveDraft {
            draft: Draft {
                id: draft_id,
                target: DraftTarget::Thread { thread },
                prompt: Prompt::new("draft text"),
                updated_at: 100,
            },
            expected_revision: Some(3),
        })
        .expect("encode"),
        expected_save
    );

    serde_json::from_value::<DraftWritten>(json!("unknown"))
        .expect_err("unknown draft outcome rejected");
}
