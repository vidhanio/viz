//! Shared turn grouping for timeline rendering.

use std::collections::HashMap;

use viz_protocol::{Entry, TurnId, TurnOrigin, TurnStatus, TurnSummary};

/// One turn's entries paired with its summary, when available.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnGroup<'a> {
    pub turn_id: Option<&'a TurnId>,
    pub summary: Option<&'a TurnSummary>,
    pub entries: Vec<&'a Entry>,
}

impl TurnGroup<'_> {
    /// Origin label of this group's turn summary.
    #[must_use]
    pub fn origin_label(&self) -> Option<&'static str> {
        self.summary.map(|summary| origin_label(summary.origin))
    }

    /// Status label of this group's turn summary.
    #[must_use]
    pub fn status_label(&self) -> Option<&'static str> {
        self.summary.map(|summary| status_label(summary.status))
    }
}

const fn origin_label(origin: TurnOrigin) -> &'static str {
    match origin {
        TurnOrigin::User => "user",
        TurnOrigin::Agent => "agent",
        TurnOrigin::Discord => "discord",
        TurnOrigin::Timer => "timer",
    }
}

const fn status_label(status: TurnStatus) -> &'static str {
    match status {
        TurnStatus::Running => "running",
        TurnStatus::Completed => "completed",
        TurnStatus::Failed => "failed",
        TurnStatus::Cancelled => "cancelled",
        TurnStatus::Interrupted => "interrupted",
    }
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
    let mut ordered: Vec<&TurnSummary> = turns.iter().collect();
    ordered.sort_by_key(|summary| summary.seq);
    for summary in ordered {
        if summary.status.outcome().is_none() || contains_turn(&groups, &summary.id) {
            continue;
        }
        let position = groups
            .iter()
            .position(|group| group.summary.is_some_and(|known| known.seq > summary.seq))
            .unwrap_or(groups.len());
        groups.insert(
            position,
            TurnGroup {
                turn_id: Some(&summary.id),
                summary: Some(summary),
                entries: Vec::new(),
            },
        );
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
