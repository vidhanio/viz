//! Transcript folding through the public read-model API.

use std::collections::HashSet;

use proptest::prelude::*;
use viz_protocol::{
    Body, Compaction, CompactionStatus, Entry, EntryData, EntryId, EntryPage, LiveDelta, LiveTurn,
    Plan, PlanContent, PlanEntry, PlanPriority, PlanStatus, Prompt, Segment, Terminal, ToolCall,
    ToolCallStatus, ToolPayload, TranscriptEntry,
};
use viz_transcript::{TimelineItem, ToolBadge, Transcript};

const fn id(n: u128) -> EntryId {
    EntryId::from_u128(n)
}

fn entry(n: u128, data: EntryData) -> Entry {
    Entry {
        reactions: Vec::new(),
        rev: 0,
        id: id(n),
        seq: u64::try_from(n).unwrap_or_default(),
        full: None,
        data,
    }
}

fn append_table_chunk(
    transcript: &mut Transcript,
    entry_id: u128,
    turn: &str,
    order: u64,
    text: &str,
) {
    let chunk = entry(
        entry_id,
        EntryData::Transcript(text_chunk(
            &format!("{turn}:{order}"),
            order,
            &format!("{turn}:0"),
            text,
        )),
    );
    transcript.append([&chunk]);
}

fn text_chunk(key: &str, order: u64, message: &str, text: &str) -> TranscriptEntry {
    TranscriptEntry {
        key: key.into(),
        order,
        body: Body::Text(Segment {
            text: text.into(),
            message: message.into(),
            started_at: None,
            ended_at: None,
        }),
    }
}

fn compaction(
    status: CompactionStatus,
    summary: &str,
    covered_through: Option<EntryId>,
    tokens_after: Option<u64>,
    ended_at: i64,
) -> TranscriptEntry {
    TranscriptEntry {
        key: "t:1".into(),
        order: 1,
        body: Body::Compaction(Compaction {
            id: "compact-1".into(),
            status,
            summary: summary.into(),
            covered_through,
            error: None,
            tokens_before: Some(100),
            tokens_after,
            started_at: 10,
            ended_at,
        }),
    }
}

fn tool_call(call_id: &str, status: ToolCallStatus, output: Option<&str>) -> ToolCall {
    ToolCall {
        payload: ToolPayload::Other { summary: None },
        id: call_id.into(),
        title: "tool".into(),
        name: None,
        kind: None,
        status,
        locations: Vec::new(),
        arguments: None,
        display_output: output.map(str::to_owned),
        raw_input: None,
        raw_output: None,
        content: Vec::new(),
        terminals: Vec::new(),
        started_at: None,
        ended_at: None,
        exit: None,
        review: None,
        meta: None,
    }
}

fn terminal(output: &str) -> Terminal {
    Terminal {
        id: "term-1".into(),
        output: output.into(),
        truncated: false,
        exit: None,
    }
}

fn tool_transcript(full: Option<u64>) -> Transcript {
    let prompt = entry(
        1,
        EntryData::Prompt {
            prompt: Prompt::new("run"),
            cause: viz_protocol::PromptCause::User,
        },
    );
    let committed = Entry {
        full,
        ..entry(
            2,
            EntryData::Transcript(tool("t:1", 1, "call-1", ToolCallStatus::InProgress, None)),
        )
    };
    Transcript::from_entries([&prompt, &committed], None)
}

fn live_tool(output: &str) -> LiveTurn {
    let mut call = tool_call("call-1", ToolCallStatus::InProgress, None);
    call.terminals.push(terminal(output));
    LiveTurn {
        turn: id(1).to_string(),
        entries: vec![TranscriptEntry {
            key: "t:1".into(),
            order: 1,
            body: Body::Tool(Box::new(call)),
        }],
    }
}

#[expect(
    clippy::panic,
    reason = "test helper asserts the committed tool row shape"
)]
fn tool_row(transcript: &Transcript) -> &viz_transcript::ToolRow {
    let TimelineItem::Tool(row) = &transcript.items[1] else {
        panic!("expected tool, got {:?}", transcript.items[1]);
    };
    row
}

fn tool(
    key: &str,
    order: u64,
    call_id: &str,
    status: ToolCallStatus,
    output: Option<&str>,
) -> TranscriptEntry {
    TranscriptEntry {
        key: key.into(),
        order,
        body: Body::Tool(Box::new(tool_call(call_id, status, output))),
    }
}

fn assert_text(item: &TimelineItem, expected: &str) {
    assert!(
        matches!(item, TimelineItem::Text { .. }),
        "expected text, got {item:?}"
    );
    if let TimelineItem::Text { text, .. } = item {
        assert_eq!(text, expected);
    }
}

#[derive(Debug, Clone)]
enum CommittedPart {
    Text(String),
    Thought(String),
    Tool,
}

#[derive(Debug, Clone)]
enum LiveExtra {
    Text { text: String, merge_message: bool },
    Thought { text: String, merge_message: bool },
    Tool,
}

fn committed_part_strategy() -> impl Strategy<Value = CommittedPart> {
    prop_oneof![
        "[a-z ]{1,8}".prop_map(CommittedPart::Text),
        "[a-z ]{1,8}".prop_map(CommittedPart::Thought),
        Just(CommittedPart::Tool),
    ]
}

fn live_extra_strategy() -> impl Strategy<Value = LiveExtra> {
    prop_oneof![
        ("[a-z]{0,6}", any::<bool>()).prop_map(|(text, merge_message)| {
            LiveExtra::Text {
                text,
                merge_message,
            }
        }),
        ("[a-z]{0,6}", any::<bool>()).prop_map(|(text, merge_message)| {
            LiveExtra::Thought {
                text,
                merge_message,
            }
        }),
        Just(LiveExtra::Tool),
    ]
}

fn committed_transcript_entry(order: u64, text: &str, thinking: bool) -> TranscriptEntry {
    let segment = Segment {
        text: text.into(),
        message: "1".into(),
        started_at: Some(0),
        ended_at: Some(1),
    };
    TranscriptEntry {
        key: format!("1:{order}"),
        order,
        body: if thinking {
            Body::Thought(segment)
        } else {
            Body::Text(segment)
        },
    }
}

fn committed_entries(parts: &[CommittedPart]) -> Vec<Entry> {
    let mut entries = Vec::with_capacity(parts.len() + 1);
    entries.push(entry(
        1,
        EntryData::Prompt {
            prompt: Prompt::new("do the thing"),
            cause: viz_protocol::PromptCause::User,
        },
    ));
    for (offset, part) in parts.iter().enumerate() {
        let order = u64::try_from(offset).unwrap_or_default();
        let entry_id = u128::try_from(offset).unwrap_or_default() + 2;
        let data = match part {
            CommittedPart::Text(text) => {
                EntryData::Transcript(committed_transcript_entry(order, text, false))
            }
            CommittedPart::Thought(text) => {
                EntryData::Transcript(committed_transcript_entry(order, text, true))
            }
            CommittedPart::Tool => EntryData::Transcript(TranscriptEntry {
                key: format!("1:{order}"),
                order,
                body: Body::Tool(Box::new(tool_call(
                    &format!("committed-{order}"),
                    ToolCallStatus::Completed,
                    Some("done"),
                ))),
            }),
        };
        entries.push(entry(entry_id, data));
    }
    entries
}

fn live_segment(text: &str, merge_message: bool, turn: &str, index: usize) -> Segment {
    Segment {
        text: text.into(),
        message: if merge_message {
            turn.into()
        } else {
            format!("{turn}:{index}")
        },
        started_at: Some(0),
        ended_at: Some(1),
    }
}

fn live_entries(
    turn: &str,
    base_index: usize,
    snapshot: usize,
    seed: &str,
    extras: &[LiveExtra],
) -> Vec<TranscriptEntry> {
    let mut entries = vec![TranscriptEntry {
        key: format!("{turn}:{base_index}"),
        order: u64::try_from(base_index).unwrap_or_default(),
        body: Body::Text(Segment {
            text: format!("{seed}{}", "x".repeat(snapshot)),
            message: turn.into(),
            started_at: Some(0),
            ended_at: Some(i64::try_from(snapshot).unwrap_or_default()),
        }),
    }];
    for (offset, extra) in extras.iter().enumerate() {
        let index = base_index + offset + 1;
        let body = match extra {
            LiveExtra::Text {
                text,
                merge_message,
            } => Body::Text(live_segment(text, *merge_message, turn, index)),
            LiveExtra::Thought {
                text,
                merge_message,
            } => Body::Thought(live_segment(text, *merge_message, turn, index)),
            LiveExtra::Tool => Body::Tool(Box::new(tool_call(
                &format!("live-{index}"),
                ToolCallStatus::Completed,
                Some("live"),
            ))),
        };
        entries.push(TranscriptEntry {
            key: format!("{turn}:{index}"),
            order: u64::try_from(index).unwrap_or_default(),
            body,
        });
    }
    entries
}

struct ToolRevisions<'a> {
    authoritative: &'a mut [Entry],
    parts: &'a [CommittedPart],
    previews: &'a [(String, Option<u64>)],
    revised: HashSet<usize>,
}

impl ToolRevisions<'_> {
    fn apply(&mut self, transcript: &mut Transcript, appended_through: usize) {
        for (part_index, part) in self.parts.iter().enumerate() {
            let entry_index = part_index + 1;
            if entry_index >= appended_through
                || !matches!(part, CommittedPart::Tool)
                || !self.revised.insert(part_index)
            {
                continue;
            }
            let Some((text, full)) = self.previews.get(part_index).cloned() else {
                continue;
            };
            let Some(original) = self.authoritative.get(entry_index) else {
                continue;
            };
            let mut entry = original.clone();
            entry.rev = original.rev + 1;
            entry.full = full;
            if let EntryData::Transcript(TranscriptEntry {
                body: Body::Tool(record),
                ..
            }) = &mut entry.data
            {
                record.status = ToolCallStatus::Completed;
                record.display_output = Some(text);
            }
            transcript.append([&entry]);
            if let Some(slot) = self.authoritative.get_mut(entry_index) {
                *slot = entry;
            }
        }
    }

    fn append_remaining(&self, transcript: &mut Transcript, from: usize) {
        if let Some(entries) = self.authoritative.get(from..) {
            transcript.append(entries);
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 64,
        ..ProptestConfig::default()
    })]

    #[test]
    fn committed_fold_and_live_deltas_match_fresh_fold(
        parts in prop::collection::vec(committed_part_strategy(), 0..8),
        cut in 0usize..=8,
        append_sizes in prop::collection::vec(0usize..=3, 5),
        revision_previews in prop::collection::vec(("[a-z]{1,6}", prop::option::of(7..5_000u64)), 8),
        live_snapshots in prop::collection::vec(
            prop::collection::vec(live_extra_strategy(), 0..3),
            5,
        ),
        seed in "[a-z]{1,4}",
    ) {
        let committed = committed_entries(&parts);
        let cut = cut.min(committed.len());
        let mut authoritative = committed.clone();
        let mut incremental = Transcript::from_entries(&committed[..cut], None);

        let turn = id(1).to_string();
        let base_index = parts.len();
        let live_turns: Vec<LiveTurn> = live_snapshots
            .iter()
            .enumerate()
            .map(|(index, extra_parts)| LiveTurn {
                turn: turn.clone(),
                entries: live_entries(&turn, base_index, index, &seed, extra_parts),
            })
            .collect();
        let mut previous_live: Option<LiveTurn> = None;
        let mut next = cut;
        {
            let mut revisions = ToolRevisions {
                authoritative: &mut authoritative,
                parts: &parts,
                previews: &revision_previews,
                revised: HashSet::new(),
            };
            for (stage, size) in append_sizes.iter().enumerate() {
                if let Some(live) = live_turns.get(stage) {
                    incremental.apply_live_delta(LiveDelta::between(
                        previous_live.as_ref(),
                        Some(live),
                    ));
                    previous_live = Some(live.clone());
                }
                let end = next.saturating_add(*size).min(revisions.authoritative.len());
                incremental.append(&revisions.authoritative[next..end]);
                next = end;
                revisions.apply(&mut incremental, next);
            }

            revisions.append_remaining(&mut incremental, next);
            let total = revisions.authoritative.len();
            revisions.apply(&mut incremental, total);
        }

        let expected_fetches: Vec<_> = authoritative.iter()
            .filter_map(|entry| Some((entry.id, entry.full?)))
            .collect();
        prop_assert_eq!(incremental.partial_entries().collect::<Vec<_>>(), expected_fetches);

        let mut fresh = Transcript::from_entries(&authoritative, None);
        if let Some(final_live) = live_turns.last() {
            fresh.sync_acp(Some(final_live));
        }
        prop_assert_eq!(&incremental.items, &fresh.items);
        prop_assert_eq!(&incremental.acp_partial, &fresh.acp_partial);
        prop_assert_eq!(incremental.displayed_history(), fresh.displayed_history());
    }
}

#[test]
fn coalesces_split_message_segments_across_committed_and_live_tail() {
    let mut transcript = Transcript::default();
    let prompt = entry(
        1,
        EntryData::Prompt {
            prompt: Prompt::new("show table"),
            cause: viz_protocol::PromptCause::User,
        },
    );
    let turn = id(1).to_string();
    transcript.append([&prompt]);
    append_table_chunk(
        &mut transcript,
        2,
        &turn,
        0,
        "| A | B |\n| - | - |\n| 1 | b",
    );
    assert_eq!(transcript.items.len(), 2);
    let rev_after_first = transcript.item_rev(1);

    // Live streaming second chunk continues the same message seamlessly.
    transcript.apply_live_delta(LiveDelta {
        turn: Some(turn.clone()),
        upsert: vec![text_chunk(
            &format!("{turn}:1"),
            1,
            &format!("{turn}:0"),
            "efore end |",
        )],
        append: Vec::new(),
        remove: Vec::new(),
    });
    assert_eq!(
        transcript.displayed_history().len(),
        1,
        "committed prefix should fold into leading live item"
    );
    assert_eq!(transcript.acp_partial.len(), 1);
    assert_text(
        &transcript.acp_partial[0],
        "| A | B |\n| - | - |\n| 1 | before end |",
    );

    // Once the second chunk commits, both merge into one committed item and
    // the live preview disappears.
    append_table_chunk(&mut transcript, 3, &turn, 1, "efore end |");
    assert_eq!(
        (transcript.items.len(), transcript.acp_partial.len()),
        (2, 0)
    );
    assert!(
        transcript.item_rev(1) > rev_after_first,
        "per-item rev must advance when a segment coalesces"
    );
    assert_text(
        &transcript.items[1],
        "| A | B |\n| - | - |\n| 1 | before end |",
    );
}

#[test]
fn coalesces_split_message_across_prepended_page_boundary() {
    let newer = EntryPage {
        entries: vec![entry(
            2,
            EntryData::Transcript(text_chunk("t:1", 1, "t:0", "efore")),
        )],
        before: Some(id(2)),
        after: None,
    };
    let mut transcript = Transcript::from_entries(&newer.entries, newer.before);

    let older = EntryPage {
        entries: vec![entry(
            1,
            EntryData::Transcript(text_chunk("t:0", 0, "t:0", "b")),
        )],
        before: None,
        after: None,
    };
    transcript.prepend(&older);
    assert_eq!(transcript.items.len(), 1);
    assert_text(&transcript.items[0], "before");
}

#[test]
fn applies_in_place_tool_revision_with_rev_incrementing() {
    let mut transcript = Transcript::default();
    let original = entry(
        1,
        EntryData::Transcript(tool(
            "t:0",
            0,
            "call-1",
            ToolCallStatus::InProgress,
            Some("running"),
        )),
    );
    transcript.append([&original]);
    let before = transcript.item_rev(0);
    let mut revised = Entry {
        rev: 1,
        full: Some(2_000),
        ..original.clone()
    };
    if let EntryData::Transcript(TranscriptEntry {
        body: Body::Tool(record),
        ..
    }) = &mut revised.data
    {
        record.status = ToolCallStatus::Completed;
        record.display_output = Some("done".into());
    }
    transcript.append([&revised]);

    assert_eq!(transcript.items.len(), 1);
    assert_eq!(transcript.entry_revision(id(1)), Some(1));
    assert!(transcript.item_rev(0) > before);
    let TimelineItem::Tool(tool_row) = &transcript.items[0] else {
        panic!("expected tool, got {:?}", transcript.items[0]);
    };
    assert_eq!(tool_row.status, ToolBadge::Done);
    assert_eq!(tool_row.output, "done");
    assert_eq!(transcript.items[0].partial_entry(), Some((id(1), 2_000)));
}

#[test]
fn applies_in_place_prose_revisions_including_merged_segments() {
    let mut transcript = Transcript::default();
    let prompt = entry(
        1,
        EntryData::Prompt {
            prompt: Prompt::new("show"),
            cause: viz_protocol::PromptCause::User,
        },
    );
    transcript.append([&prompt]);
    let first = entry(
        2,
        EntryData::Transcript(text_chunk("t:0", 0, "t:0", "before ")),
    );
    transcript.append([&first]);
    let before = transcript.item_rev(1);
    let revised = Entry {
        rev: 1,
        ..entry(
            2,
            EntryData::Transcript(text_chunk("t:0", 0, "t:0", "before the crash")),
        )
    };
    transcript.append([&revised]);
    assert_eq!(transcript.items.len(), 2);
    assert_eq!(transcript.entry_revision(id(2)), Some(1));
    assert!(transcript.item_rev(1) > before);
    assert_text(&transcript.items[1], "before the crash");

    let merged = entry(
        3,
        EntryData::Transcript(text_chunk("t:1", 1, "t:0", " after")),
    );
    transcript.append([&merged]);
    assert_eq!(transcript.items.len(), 2);
    assert_text(&transcript.items[1], "before the crash after");

    let revised_merged = Entry {
        rev: 1,
        ..entry(
            3,
            EntryData::Transcript(text_chunk("t:1", 1, "t:0", " after all")),
        )
    };
    transcript.append([&revised_merged]);
    assert_eq!(transcript.items.len(), 2);
    assert_text(&transcript.items[1], "before the crash after all");
}

#[test]
fn revises_first_coalesced_prose_segment_without_dropping_later_text() {
    let mut transcript = Transcript::default();
    let prompt = entry(
        1,
        EntryData::Prompt {
            prompt: Prompt::new("show"),
            cause: viz_protocol::PromptCause::User,
        },
    );
    let first = entry(
        2,
        EntryData::Transcript(text_chunk("t:0", 0, "t:0", "first ")),
    );
    let second = entry(
        3,
        EntryData::Transcript(text_chunk("t:1", 1, "t:0", "second")),
    );
    transcript.append([&prompt, &first, &second]);
    assert_eq!(transcript.items.len(), 2);
    assert_text(&transcript.items[1], "first second");
    let before = transcript.item_rev(1);

    let reaction_bump = Entry {
        rev: 1,
        ..first.clone()
    };
    transcript.append([&reaction_bump]);
    assert_text(&transcript.items[1], "first second");
    assert!(transcript.item_rev(1) > before);
    assert_eq!(transcript.entry_revision(id(2)), Some(1));

    let longer = Entry {
        rev: 2,
        ..entry(
            2,
            EntryData::Transcript(text_chunk("t:0", 0, "t:0", "revised longer first ")),
        )
    };
    transcript.append([&longer]);
    assert_text(&transcript.items[1], "revised longer first second");
    assert_eq!(transcript.entry_revision(id(2)), Some(2));

    let shorter = Entry {
        rev: 3,
        ..entry(2, EntryData::Transcript(text_chunk("t:0", 0, "t:0", "x ")))
    };
    transcript.append([&shorter]);
    assert_text(&transcript.items[1], "x second");
    assert_eq!(transcript.entry_revision(id(2)), Some(3));
}

#[test]
fn revises_in_progress_compaction_in_place_and_replays_leading_raw() {
    let started = entry(
        2,
        EntryData::Transcript(compaction(CompactionStatus::InProgress, "", None, None, 10)),
    );
    let mut transcript = Transcript::from_entries([&started], Some(id(2)));
    let before = transcript.item_rev(0);
    let completed = Entry {
        rev: 1,
        full: Some(4_000),
        ..entry(
            2,
            EntryData::Transcript(compaction(
                CompactionStatus::Completed,
                "compacted",
                Some(id(1)),
                Some(20),
                20,
            )),
        )
    };
    transcript.append([&completed]);
    assert_eq!(transcript.items.len(), 1);
    assert_eq!(transcript.entry_revision(id(2)), Some(1));
    assert!(transcript.item_rev(0) > before);
    let TimelineItem::Compaction(row) = &transcript.items[0] else {
        panic!("expected compaction, got {:?}", transcript.items[0]);
    };
    assert_eq!(row.status, CompactionStatus::Completed);
    assert_eq!(row.summary, "compacted");
    assert_eq!(row.covered_through, Some(id(1)));
    assert_eq!(row.tokens_after, Some(20));
    assert_eq!(transcript.items[0].partial_entry(), Some((id(2), 4_000)));

    // Re-folding the leading incomplete turn from the prepended page must use
    // the revision kept in `leading_raw`, not the stale start snapshot.
    let prompt = entry(
        1,
        EntryData::Prompt {
            prompt: Prompt::new("do it"),
            cause: viz_protocol::PromptCause::User,
        },
    );
    transcript.prepend(&EntryPage {
        entries: vec![prompt],
        before: None,
        after: None,
    });
    assert_eq!(transcript.items.len(), 2);
    let TimelineItem::Compaction(row) = &transcript.items[1] else {
        panic!(
            "expected refolded compaction, got {:?}",
            transcript.items[1]
        );
    };
    assert_eq!(row.status, CompactionStatus::Completed);
    assert_eq!(row.summary, "compacted");
    assert_eq!(row.covered_through, Some(id(1)));
}

#[test]
fn live_terminal_progress_survives_hydration_at_same_rev() {
    let mut transcript = tool_transcript(Some(2_000));
    transcript.sync_acp(Some(&live_tool("live progress\n")));
    assert_eq!(
        tool_row(&transcript).record.terminals[0].output,
        "live progress\n"
    );
    let mut stored = tool_call("call-1", ToolCallStatus::InProgress, None);
    stored.terminals.push(terminal("committed progress\n"));
    let data = EntryData::Transcript(TranscriptEntry {
        key: "t:1".into(),
        order: 1,
        body: Body::Tool(Box::new(stored)),
    });
    assert!(transcript.apply_hydration(id(2), 0, data));
    assert_eq!(transcript.items[1].partial_entry(), None);
    let row = tool_row(&transcript);
    assert_eq!(row.record.terminals[0].output, "live progress\n");
    assert!(row.output.contains("live progress"));
}

#[test]
fn clearing_live_overlay_restores_committed_tool_terminals() {
    let mut transcript = tool_transcript(None);
    let live = live_tool("live progress\n");
    transcript.sync_acp(Some(&live));
    assert_eq!(
        tool_row(&transcript).record.terminals[0].output,
        "live progress\n"
    );
    transcript.sync_acp(None);
    assert_eq!(transcript.acp_partial.len(), 0, "live tail must clear");
    let row = tool_row(&transcript);
    assert_eq!(row.record.terminals.len(), 0, "committed terminals restore");
    assert!(!row.output.contains("live progress"));

    transcript.sync_acp(Some(&live));
    assert_eq!(
        tool_row(&transcript).record.terminals[0].output,
        "live progress\n"
    );
    transcript.apply_live_delta(LiveDelta {
        turn: Some(id(1).to_string()),
        upsert: Vec::new(),
        append: Vec::new(),
        remove: vec!["t:1".into()],
    });
    assert_eq!(
        tool_row(&transcript).record.terminals.len(),
        0,
        "removing the live tool restores committed terminals"
    );
}

#[test]
fn prepending_committed_tool_preserves_live_overlay_base() {
    let mut transcript = Transcript::default();
    transcript.sync_acp(Some(&live_tool("live progress\n")));
    assert_eq!(transcript.acp_partial.len(), 1);

    let prompt = entry(
        1,
        EntryData::Prompt {
            prompt: Prompt::new("run"),
            cause: viz_protocol::PromptCause::User,
        },
    );
    let committed = Entry {
        full: Some(2_000),
        ..entry(
            2,
            EntryData::Transcript(tool("t:1", 1, "call-1", ToolCallStatus::InProgress, None)),
        )
    };
    transcript.prepend(&EntryPage {
        entries: vec![prompt, committed],
        before: None,
        after: None,
    });
    assert_eq!(transcript.acp_partial.len(), 0);
    assert_eq!(
        tool_row(&transcript).record.terminals[0].output,
        "live progress\n"
    );

    let mut stored = tool_call("call-1", ToolCallStatus::InProgress, None);
    stored.terminals.push(terminal("committed progress\n"));
    let data = EntryData::Transcript(TranscriptEntry {
        key: "t:1".into(),
        order: 1,
        body: Body::Tool(Box::new(stored)),
    });
    assert!(transcript.apply_hydration(id(2), 0, data));
    assert_eq!(
        tool_row(&transcript).record.terminals[0].output,
        "live progress\n",
        "hydration must not overwrite live terminal overlay created during prepend"
    );

    transcript.sync_acp(None);
    assert_eq!(
        tool_row(&transcript).record.terminals[0].output,
        "committed progress\n",
        "clearing live overlay must restore the committed terminal base"
    );
}

#[test]
fn prepending_committed_tool_clears_overlay_without_hydration() {
    let mut transcript = Transcript::default();
    transcript.sync_acp(Some(&live_tool("live progress\n")));

    let prompt = entry(
        1,
        EntryData::Prompt {
            prompt: Prompt::new("run"),
            cause: viz_protocol::PromptCause::User,
        },
    );
    let committed = entry(
        2,
        EntryData::Transcript(tool("t:1", 1, "call-1", ToolCallStatus::InProgress, None)),
    );
    transcript.prepend(&EntryPage {
        entries: vec![prompt, committed],
        before: None,
        after: None,
    });
    assert_eq!(
        tool_row(&transcript).record.terminals[0].output,
        "live progress\n"
    );

    transcript.sync_acp(None);
    assert_eq!(
        tool_row(&transcript).record.terminals.len(),
        0,
        "clearing live overlay immediately after prepend must restore the empty committed base"
    );
    assert!(!tool_row(&transcript).output.contains("live progress"));
}

#[test]
fn buffers_older_revision_by_commit_sequence_not_entry_id() {
    let newer = entry(
        2,
        EntryData::Transcript(tool(
            "t:1",
            1,
            "newer",
            ToolCallStatus::InProgress,
            Some("new"),
        )),
    );
    let mut transcript = Transcript::from_entries([&newer], Some(id(2)));
    let older = Entry {
        seq: 1,
        ..entry(
            3,
            EntryData::Transcript(tool(
                "t:0",
                0,
                "older",
                ToolCallStatus::InProgress,
                Some("before"),
            )),
        )
    };
    let revised = Entry {
        rev: 1,
        full: Some(100),
        data: EntryData::Transcript(tool(
            "t:0",
            0,
            "older",
            ToolCallStatus::Completed,
            Some("done"),
        )),
        ..older.clone()
    };
    transcript.append([&revised]);
    assert_eq!(
        transcript.items.len(),
        1,
        "an older revision must wait for its page even with a larger EntryId"
    );
    transcript.prepend(&EntryPage {
        entries: vec![older],
        before: None,
        after: None,
    });
    assert_eq!(transcript.items.len(), 2);
    let TimelineItem::Tool(old) = &transcript.items[0] else {
        panic!("expected older tool, got {:?}", transcript.items[0]);
    };
    assert_eq!(old.status, ToolBadge::Done);
    assert_eq!(old.output, "done");
    let TimelineItem::Tool(new) = &transcript.items[1] else {
        panic!("expected newer tool, got {:?}", transcript.items[1]);
    };
    assert_eq!(new.status, ToolBadge::Running);
}

#[test]
fn detached_history_uses_a_revision_received_before_its_page() {
    let mut window = Transcript::from_entries([&entry(1, EntryData::Continued)], None);
    let original = entry(
        2,
        EntryData::Transcript(tool(
            "t:0",
            0,
            "call-1",
            ToolCallStatus::InProgress,
            Some("running"),
        )),
    );
    let revised = Entry {
        rev: 1,
        full: Some(2_000),
        data: EntryData::Transcript(tool(
            "t:0",
            0,
            "call-1",
            ToolCallStatus::Completed,
            Some("done"),
        )),
        ..original.clone()
    };

    window.revise(&[revised]);
    assert_eq!(
        window.items.len(),
        1,
        "a detached window must not jump forward"
    );
    window.append([&original]);
    assert!(!window.apply_hydration(original.id, 0, original.data));
    assert!(
        matches!(&window.items[1], TimelineItem::Tool(_)),
        "expected the tool after its page loads"
    );
    let TimelineItem::Tool(tool) = &window.items[1] else {
        return;
    };
    assert_eq!(tool.status, ToolBadge::Done);
    assert_eq!(tool.output, "done");
}

#[test]
fn deduplicates_plan_revisions_and_ignores_stale_hydration() {
    let make_plan = |entry_n: u64, label: &str, full: Option<u64>| Entry {
        reactions: Vec::new(),
        rev: 0,
        id: id(u128::from(entry_n)),
        seq: entry_n,
        full,
        data: EntryData::Transcript(TranscriptEntry {
            key: format!("t:{entry_n}"),
            order: entry_n,
            body: Body::Plan(Plan {
                id: Some("main".into()),
                at: None,
                content: PlanContent::Items {
                    entries: vec![PlanEntry {
                        content: label.into(),
                        priority: PlanPriority::Medium,
                        status: PlanStatus::InProgress,
                    }],
                },
            }),
        }),
    };
    let mut transcript = Transcript::default();
    let rev1 = make_plan(1, "v1", Some(1_000));
    let rev2 = make_plan(2, "v2", Some(2_000));
    transcript.append([&rev1, &rev2]);
    assert_eq!(transcript.items.len(), 1);
    assert_eq!(transcript.items[0].partial_entry(), Some((id(2), 2_000)));

    // Stale hydration for rev1 must be ignored.
    assert!(!transcript.apply_loaded_entry(id(1), rev1.data.clone()));
    // Hydration for current rev2 succeeds and clears `full`.
    assert!(transcript.apply_loaded_entry(id(2), rev2.data.clone()));
    assert_eq!(transcript.items[0].partial_entry(), None);
}

#[test]
fn append_is_idempotent_and_preserves_hydrated_entries() {
    let mut trimmed = entry(
        1,
        EntryData::Transcript(tool(
            "t:0",
            0,
            "c1",
            ToolCallStatus::Completed,
            Some("prefix"),
        )),
    );
    trimmed.full = Some(2_000);
    let mut transcript = Transcript::default();
    transcript.append([&trimmed]);
    assert!(transcript.apply_loaded_entry(
        id(1),
        EntryData::Transcript(tool(
            "t:0",
            0,
            "c1",
            ToolCallStatus::Completed,
            Some("full output"),
        )),
    ));

    let second = entry(
        2,
        EntryData::Transcript(text_chunk("t:1", 1, "t:1", "next")),
    );
    transcript.append([&trimmed, &second]);
    assert_eq!(transcript.items.len(), 2);
    assert!(
        matches!(&transcript.items[0], TimelineItem::Tool(_)),
        "expected tool"
    );
    let TimelineItem::Tool(tool_row) = &transcript.items[0] else {
        return;
    };
    assert_eq!(tool_row.output, "full output");
    assert_eq!(transcript.items[0].partial_entry(), None);
}

#[test]
fn plan_removed_clears_matching_plan_and_preserves_other_indices() {
    let make_plan = |n: u128, plan_id: &str, content: PlanContent| {
        entry(
            n,
            EntryData::Transcript(TranscriptEntry {
                key: format!("t:{n}"),
                order: u64::try_from(n).expect("small test id"),
                body: Body::Plan(Plan {
                    id: Some(plan_id.into()),
                    at: None,
                    content,
                }),
            }),
        )
    };
    let mut transcript = Transcript::default();
    let plan_a = make_plan(
        1,
        "plan-a",
        PlanContent::Items {
            entries: vec![PlanEntry {
                content: "first".into(),
                priority: PlanPriority::High,
                status: PlanStatus::InProgress,
            }],
        },
    );
    let tool_entry = entry(
        2,
        EntryData::Transcript(tool("t:1", 1, "c1", ToolCallStatus::InProgress, None)),
    );
    let remove_unknown = make_plan(3, "missing", PlanContent::Removed);
    let remove_a = make_plan(4, "plan-a", PlanContent::Removed);
    let update_tool = Entry {
        rev: 1,
        ..entry(
            2,
            EntryData::Transcript(tool("t:1", 1, "c1", ToolCallStatus::Completed, Some("ok"))),
        )
    };

    transcript.append([&plan_a, &tool_entry, &remove_unknown]);
    assert_eq!(transcript.items.len(), 2);

    transcript.append([&remove_a, &update_tool]);
    assert_eq!(transcript.items.len(), 1);
    assert!(
        matches!(&transcript.items[0], TimelineItem::Tool(_)),
        "expected remaining tool after plan removal"
    );
    let TimelineItem::Tool(tool_row) = &transcript.items[0] else {
        return;
    };
    assert_eq!(tool_row.status, ToolBadge::Done);
    assert_eq!(tool_row.output, "ok");
}
