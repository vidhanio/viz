//! The stored encoding of transcript entries: `entries.data` and the spilled
//! payload blobs of entries too large to keep inline.

use viz_protocol as wire;

use crate::error::Error;

/// The stored JSON of `data`.
pub(super) fn encode(data: &wire::EntryData) -> Result<String, Error> {
    Ok(serde_json::to_string(data)?)
}

/// The entry `json` stores.
pub(super) fn decode(json: &[u8]) -> Result<wire::EntryData, Error> {
    serde_json::from_slice(json).map_err(Error::corrupt)
}

/// The blobs `data` names: its prompt's attachments, or the agent media
/// extracted from it.
pub(super) fn blobs(data: &wire::EntryData) -> Vec<wire::BlobDigest> {
    match data {
        wire::EntryData::Prompt { prompt, .. } => prompt
            .attachments()
            .map(|attachment| attachment.id)
            .collect(),
        wire::EntryData::Transcript(entry) => match &entry.body {
            wire::Body::Media(media) => media.blob.iter().map(|blob| blob.id.clone()).collect(),
            wire::Body::Text(_)
            | wire::Body::Thought(_)
            | wire::Body::Tool(_)
            | wire::Body::Plan(_)
            | wire::Body::Compaction(_)
            | wire::Body::SessionMessage(_) => Vec::new(),
        },
        wire::EntryData::ToolUpdate { .. }
        | wire::EntryData::Run(_)
        | wire::EntryData::Continued
        | wire::EntryData::Resumed
        | wire::EntryData::TaskResult { .. }
        | wire::EntryData::Reply { .. } => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Map, Number, json};
    use viz_protocol as wire;

    use super::*;

    fn sample_tool() -> wire::ToolCall {
        let mut meta = Map::new();
        meta.insert("k".to_owned(), json!(["a", 1, true]));
        let mut tool = wire::ToolCall::new("tool-1".to_owned());
        tool.title = "Run checks".to_owned();
        tool.name = Some("bash".to_owned());
        tool.status = wire::ToolCallStatus::Completed;
        tool.raw_input = Some(wire::Json(json!({"cmd": "cargo test"})));
        tool.raw_output = Some(wire::Json(json!({"ok": true})));
        tool.meta = Some(wire::Json(meta));
        tool.content = vec![
            wire::ToolContent::Block(Box::new(wire::ContentBlock {
                kind: wire::ContentKind::Text,
                payload: wire::Json(json!({"type": "text", "text": "done"})),
            })),
            wire::ToolContent::Session {
                session_id: "child-1".to_owned(),
            },
        ];
        tool
    }

    fn sample_run_end() -> wire::RunEnd {
        wire::RunEnd {
            stop_reason: Some(wire::StopReason::EndTurn),
            answer: Some("ok".to_owned()),
            error: None,
            usage: Some(wire::TurnUsage {
                context: Some(wire::ContextUsage {
                    used: 120,
                    size: 1000,
                }),
                cost: Some(wire::UsageCost {
                    currency: "USD".to_owned(),
                    amount: wire::Json(Number::from(3)),
                }),
                tokens: Some(wire::TurnTokens {
                    total_tokens: 15,
                    input_tokens: 10,
                    output_tokens: 5,
                    thought_tokens: None,
                    cached_read_tokens: None,
                    cached_write_tokens: None,
                }),
            }),
            failure: None,
        }
    }

    /// One of every kind of entry.
    fn sample_entries() -> Vec<wire::EntryData> {
        let mut prompt = wire::Prompt::new("hi");
        prompt.append_reference(
            "a.rs",
            wire::PromptRef::File {
                path: "a.rs".to_owned(),
                directory: false,
            },
        );

        vec![
            wire::EntryData::Prompt {
                prompt,
                cause: wire::PromptCause::Reminder {
                    reminder: wire::ReminderId::new(),
                },
            },
            wire::EntryData::Transcript(wire::TranscriptEntry {
                key: "k1".to_owned(),
                order: 3,
                body: wire::Body::Tool(Box::new(sample_tool())),
            }),
            wire::EntryData::Transcript(wire::TranscriptEntry {
                key: "k2".to_owned(),
                order: 4,
                body: wire::Body::Plan(wire::Plan {
                    id: Some("plan-1".to_owned()),
                    at: Some(42),
                    content: wire::PlanContent::Removed,
                }),
            }),
            wire::EntryData::Transcript(wire::TranscriptEntry {
                key: "k3".to_owned(),
                order: 5,
                body: wire::Body::SessionMessage(wire::SessionMessageRecord {
                    id: "msg-1".to_owned(),
                    sender_session_id: Some("parent".to_owned()),
                    recipient_session_id: Some("child-1".to_owned()),
                    text: "Check the logs".to_owned(),
                }),
            }),
            wire::EntryData::ToolUpdate {
                entry: wire::EntryId::from_u128(1),
                record: Box::new(sample_tool()),
            },
            wire::EntryData::Run(sample_run_end()),
            wire::EntryData::Continued,
            wire::EntryData::Resumed,
            wire::EntryData::TaskResult {
                thread: wire::ThreadId::from_u128(9),
                text: "done".to_owned(),
                outcome: Some(wire::TaskOutcome {
                    title: "child".to_owned(),
                    environment: "local".to_owned(),
                    thread: Some(wire::ThreadId::from_u128(9)),
                    status: wire::RunStatus::Completed,
                }),
            },
        ]
    }

    #[test]
    fn entry_data_round_trips_through_stored_json_and_postcard() {
        for sample in sample_entries() {
            let stored = encode(&sample).expect("encode stored entry");
            let from_sql = decode(stored.as_bytes()).expect("decode stored entry");
            assert_eq!(from_sql, sample);

            let wire_bytes = wire::encode(&from_sql).expect("encode postcard entry");
            let from_wire: wire::EntryData =
                wire::decode(&wire_bytes).expect("decode postcard entry");
            assert_eq!(from_wire, sample);
        }
    }
}
