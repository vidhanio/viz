//! Integration tests for shared turn grouping.

#[path = "../../viz-client/tests/support/mod.rs"]
mod support;

use support::{sample_entry, sample_turn};
use viz_app::{
    protocol::{EntryData, EntryId, ThreadId, ThreadRef, TurnId, TurnOrigin, TurnOutcome},
    timeline::group_turns,
};

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one fixture covers multiple turns and entries without a turn"
)]
fn groups_entries_by_turn_and_attaches_summaries() {
    let thread_id = ThreadId::new();
    let first_turn = TurnId::new();
    let second_turn = TurnId::new();
    let first = sample_turn(
        &thread_id,
        first_turn.clone(),
        1,
        viz_app::protocol::TurnStatus::Completed,
        "one",
    );
    let second = sample_turn(
        &thread_id,
        second_turn.clone(),
        2,
        viz_app::protocol::TurnStatus::Running,
        "two",
    );
    let entries = vec![
        sample_entry(
            1,
            EntryId::new(),
            thread_id.clone(),
            Some(first_turn.clone()),
            EntryData::Prompt {
                text: "one".into(),
                attachments: Vec::new(),
                origin: TurnOrigin::User,
            },
        ),
        sample_entry(
            2,
            EntryId::new(),
            thread_id.clone(),
            Some(first_turn.clone()),
            EntryData::Text {
                text: "answer".into(),
            },
        ),
        sample_entry(
            3,
            EntryId::new(),
            thread_id.clone(),
            None,
            EntryData::Compaction {
                summary: "compacted".into(),
            },
        ),
        sample_entry(
            4,
            EntryId::new(),
            thread_id,
            Some(second_turn.clone()),
            EntryData::Text {
                text: "working".into(),
            },
        ),
    ];
    let turns = [first, second];
    let groups = group_turns(&entries, &turns);
    assert_eq!(groups.len(), 3);
    assert_eq!(groups[0].turn_id, Some(&first_turn));
    assert_eq!(
        groups[0].summary.map(|summary| &summary.id),
        Some(&first_turn)
    );
    assert_eq!(groups[0].entries.len(), 2);
    assert_eq!(groups[1].turn_id, None);
    assert!(groups[1].summary.is_none());
    assert_eq!(groups[1].entries.len(), 1);
    assert_eq!(groups[2].turn_id, Some(&second_turn));
    assert_eq!(
        groups[2].summary.map(|summary| &summary.id),
        Some(&second_turn)
    );
    assert_eq!(groups[2].entries.len(), 1);
    assert_eq!(groups[0].summary.map(|summary| summary.seq), Some(1));
    assert_eq!(groups[2].summary.map(|summary| summary.seq), Some(2));
}

#[test]
fn entryless_terminal_turns_get_their_own_group_in_sequence_order() {
    let thread_id = ThreadId::new();
    let first_turn = TurnId::new();
    let failed_turn = TurnId::new();
    let last_turn = TurnId::new();
    let first = sample_turn(
        &thread_id,
        first_turn.clone(),
        1,
        viz_app::protocol::TurnStatus::Completed,
        "one",
    );
    let failed = sample_turn(
        &thread_id,
        failed_turn.clone(),
        2,
        viz_app::protocol::TurnStatus::Failed,
        "failed without entries",
    );
    let last = sample_turn(
        &thread_id,
        last_turn.clone(),
        3,
        viz_app::protocol::TurnStatus::Completed,
        "three",
    );
    let entries = vec![
        sample_entry(
            1,
            EntryId::new(),
            thread_id.clone(),
            Some(first_turn.clone()),
            EntryData::Text {
                text: "answer one".into(),
            },
        ),
        sample_entry(
            2,
            EntryId::new(),
            thread_id,
            Some(last_turn.clone()),
            EntryData::Text {
                text: "answer three".into(),
            },
        ),
    ];
    let turns = [last, first, failed];
    let groups = group_turns(&entries, &turns);
    assert_eq!(groups.len(), 3);
    assert_eq!(groups[0].turn_id, Some(&first_turn));
    assert_eq!(groups[0].entries.len(), 1);
    assert_eq!(groups[1].turn_id, Some(&failed_turn));
    assert_eq!(
        groups[1].summary.map(|summary| &summary.id),
        Some(&failed_turn)
    );
    assert_eq!(groups[1].entries.len(), 0);
    assert_eq!(groups[2].turn_id, Some(&last_turn));
    assert_eq!(groups[2].entries.len(), 1);
}

#[test]
fn entryless_summaries_order_around_turnless_entries() {
    let thread_id = ThreadId::new();
    let earlier_turn = TurnId::new();
    let later_turn = TurnId::new();
    let earlier = sample_turn(
        &thread_id,
        earlier_turn.clone(),
        1,
        viz_app::protocol::TurnStatus::Completed,
        "earlier",
    );
    let missing = sample_turn(
        &thread_id,
        TurnId::new(),
        3,
        viz_app::protocol::TurnStatus::Failed,
        "missing",
    );
    let later = sample_turn(
        &thread_id,
        later_turn.clone(),
        4,
        viz_app::protocol::TurnStatus::Completed,
        "later",
    );
    let entries = vec![
        sample_entry(
            1,
            EntryId::new(),
            thread_id.clone(),
            Some(earlier_turn),
            EntryData::Text { text: "one".into() },
        ),
        sample_entry(
            2,
            EntryId::new(),
            thread_id.clone(),
            None,
            EntryData::Compaction {
                summary: "between".into(),
            },
        ),
        sample_entry(
            5,
            EntryId::new(),
            thread_id,
            Some(later_turn),
            EntryData::Text {
                text: "five".into(),
            },
        ),
    ];
    let turns = [later, earlier, missing];
    let groups = group_turns(&entries, &turns);
    assert_eq!(groups.len(), 4);
    assert_eq!(groups[0].summary.map(|summary| summary.seq), Some(1));
    assert_eq!(groups[1].turn_id, None);
    assert_eq!(groups[2].summary.map(|summary| summary.seq), Some(3));
    assert_eq!(groups[2].entries.len(), 0);
    assert_eq!(groups[3].summary.map(|summary| summary.seq), Some(4));
}

#[test]
fn entryless_summary_ignores_turnless_entry_sequences() {
    let thread_id = ThreadId::new();
    let missing = sample_turn(
        &thread_id,
        TurnId::new(),
        0,
        viz_app::protocol::TurnStatus::Failed,
        "earliest",
    );
    let entries = vec![sample_entry(
        100,
        EntryId::new(),
        thread_id,
        None,
        EntryData::Compaction {
            summary: "earlier entry".into(),
        },
    )];
    let turns = [missing];
    let groups = group_turns(&entries, &turns);
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0].turn_id, None);
    assert_eq!(groups[1].summary.map(|summary| summary.seq), Some(0));
    assert_eq!(groups[1].entries.len(), 0);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one fixture builds distinct entry and turn sequence spaces with a turnless entry"
)]
fn entryless_turns_order_against_summaries_not_entry_sequences() {
    let thread_id = ThreadId::new();
    let first_turn = TurnId::new();
    let failed_turn = TurnId::new();
    let last_turn = TurnId::new();
    let first = sample_turn(
        &thread_id,
        first_turn.clone(),
        1,
        viz_app::protocol::TurnStatus::Completed,
        "first",
    );
    let failed = sample_turn(
        &thread_id,
        failed_turn,
        2,
        viz_app::protocol::TurnStatus::Failed,
        "failed without entries",
    );
    let last = sample_turn(
        &thread_id,
        last_turn.clone(),
        3,
        viz_app::protocol::TurnStatus::Completed,
        "last",
    );
    let entries = vec![
        sample_entry(
            100,
            EntryId::new(),
            thread_id.clone(),
            Some(first_turn),
            EntryData::Text {
                text: "first".into(),
            },
        ),
        sample_entry(
            105,
            EntryId::new(),
            thread_id.clone(),
            None,
            EntryData::TaskResult {
                child: ThreadRef {
                    env: "local".into(),
                    thread_id: ThreadId::new(),
                },
                title: "turnless".into(),
                status: TurnOutcome::Completed,
                summary: "done".into(),
            },
        ),
        sample_entry(
            110,
            EntryId::new(),
            thread_id,
            Some(last_turn),
            EntryData::Text {
                text: "last".into(),
            },
        ),
    ];
    let turns = [last, first, failed];
    let groups = group_turns(&entries, &turns);
    assert_eq!(groups.len(), 4);
    assert_eq!(groups[0].summary.map(|summary| summary.seq), Some(1));
    assert_eq!(groups[0].entries.len(), 1);
    assert_eq!(groups[1].turn_id, None);
    assert_eq!(groups[1].entries.len(), 1);
    assert_eq!(groups[2].summary.map(|summary| summary.seq), Some(2));
    assert_eq!(groups[2].entries.len(), 0);
    assert_eq!(groups[3].summary.map(|summary| summary.seq), Some(3));
    assert_eq!(groups[3].entries.len(), 1);
}
