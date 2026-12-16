//! Shared turn grouping for timeline rendering.

use std::collections::HashMap;

use viz_protocol::{Entry, TurnId, TurnSummary};

/// One turn's entries paired with its summary, when available.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnGroup<'a> {
    pub turn_id: Option<&'a TurnId>,
    pub summary: Option<&'a TurnSummary>,
    pub entries: Vec<&'a Entry>,
}

/// Groups ordered `entries` by turn and pairs each group with its summary.
#[must_use]
pub fn group_turns<'a>(entries: &'a [Entry], turns: &'a [TurnSummary]) -> Vec<TurnGroup<'a>> {
    let summaries: HashMap<&TurnId, &TurnSummary> =
        turns.iter().map(|summary| (&summary.id, summary)).collect();
    let mut groups: Vec<TurnGroup<'a>> = Vec::new();
    for entry in entries {
        let turn_id = entry.turn_id.as_ref();
        let extends_last = groups.last().is_some_and(|group| group.turn_id == turn_id);
        if !extends_last {
            groups.push(TurnGroup {
                turn_id,
                summary: turn_id.and_then(|id| summaries.get(id).copied()),
                entries: Vec::new(),
            });
        }
        if let Some(group) = groups.last_mut() {
            group.entries.push(entry);
        }
    }
    groups
}

/// Returns whether `groups` already represents `turn`, either by id or by an
/// entry that references it.
pub(crate) fn contains_turn(groups: &[TurnGroup<'_>], turn: &TurnId) -> bool {
    groups.iter().any(|group| {
        group.turn_id == Some(turn) || group.summary.is_some_and(|summary| &summary.id == turn)
    })
}

/// Looks up a summary by id in an ordered turn list.
pub(crate) fn find_turn<'a>(turns: &'a [TurnSummary], id: &TurnId) -> Option<&'a TurnSummary> {
    turns.iter().find(|summary| &summary.id == id)
}
