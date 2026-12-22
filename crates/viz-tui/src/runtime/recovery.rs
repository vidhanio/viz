//! Runtime recovery helpers: authoritative pending-steer watchers and
//! failed `/new` draft preservation.

use ratatui::backend::Backend;
use viz_app::{
    EnvId, EnvState, ThreadKey,
    protocol::{EntryCursor, EntryPage, TurnId, TurnOutcome, WaitOutcome, methods},
};
use viz_client::FleetClient;

use super::{Runtime, SteerResolution, jobs::Done};

const MAX_SCAN_PAGES: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SteerScan {
    Found,
    Absent,
    Undecided(bool),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScanOutcome {
    NeedPage(EntryCursor),
    Finished(SteerScan),
}

struct EntryScan {
    turn_id: TurnId,
    pages: usize,
}

impl EntryScan {
    const fn new(turn_id: TurnId) -> Self {
        Self { turn_id, pages: 0 }
    }

    fn step(&mut self, page: Result<EntryPage, bool>) -> ScanOutcome {
        let page = match page {
            Ok(page) => page,
            Err(rewatch) => return ScanOutcome::Finished(SteerScan::Undecided(rewatch)),
        };
        if page.turns.iter().any(|turn| turn.id == self.turn_id)
            || page
                .entries
                .iter()
                .any(|entry| entry.turn_id.as_ref() == Some(&self.turn_id))
        {
            return ScanOutcome::Finished(SteerScan::Found);
        }
        let Some(first) = page.entries.first() else {
            return ScanOutcome::Finished(if page.has_more {
                SteerScan::Undecided(false)
            } else {
                SteerScan::Absent
            });
        };
        if !page.has_more {
            return ScanOutcome::Finished(SteerScan::Absent);
        }
        self.pages = self.pages.saturating_add(1);
        if self.pages >= MAX_SCAN_PAGES {
            return ScanOutcome::Finished(SteerScan::Undecided(false));
        }
        ScanOutcome::NeedPage(EntryCursor::Before { seq: first.seq })
    }
}

impl<B: Backend<Error = std::io::Error> + Send + 'static> Runtime<B> {
    pub(super) fn spawn_steer_watcher(&mut self, key: ThreadKey, turn_id: TurnId) {
        let fleet = self.fleet.clone();
        self.spawn_job(None, async move {
            let outcome = fleet
                .call(
                    &key.env,
                    methods::ThreadWaitTurn {
                        id: key.id.clone(),
                        turn_id: turn_id.clone(),
                        timeout_ms: None,
                    },
                )
                .await;
            let (resolution, rewatch) = match outcome {
                Ok(WaitOutcome::Completed { status, .. }) => match status {
                    TurnOutcome::Completed | TurnOutcome::Interrupted => {
                        (SteerResolution::Materialized, false)
                    }
                    TurnOutcome::Cancelled | TurnOutcome::Failed => {
                        classify_terminal_steer(&fleet, &key, &turn_id).await
                    }
                },
                Ok(WaitOutcome::WaitingQuestion { .. } | WaitOutcome::Timeout) => {
                    (SteerResolution::Undecided, false)
                }
                Ok(WaitOutcome::Discarded { .. }) => (SteerResolution::Discarded, false),
                Err(error) => (
                    SteerResolution::Undecided,
                    steer_error_rewatch(&fleet, &key, &error),
                ),
            };
            Done::Steer {
                key,
                turn_id,
                resolution,
                rewatch,
            }
        });
    }

    pub(super) fn complete_steer(
        &mut self,
        key: &ThreadKey,
        turn_id: &TurnId,
        resolution: SteerResolution,
        rewatch: bool,
    ) {
        let matches = self
            .pending_steers
            .get(key)
            .is_some_and(|capture| &capture.turn_id == turn_id);
        match (matches, resolution) {
            (true, SteerResolution::Materialized) => {
                let _removed = self.pending_steers.remove(key);
            }
            (true, SteerResolution::Discarded) => {
                if let Some(capture) = self.pending_steers.remove(key) {
                    self.recover_steer(key, capture);
                }
            }
            (true, SteerResolution::Undecided) => {
                if let Some(capture) = self.pending_steers.get_mut(key) {
                    capture.watcher_active = false;
                    capture.rewatch_on_reconnect |= rewatch;
                }
            }
            (false, _) => {}
        }
    }

    pub(super) fn recover_new_thread_draft(&mut self, env: &EnvId, text: &str) {
        let existing = self.drafts.new_text(env).to_owned();
        let merged = merge_new_thread_draft(&existing, text);
        if merged != existing {
            let _revision = self.drafts.set_new_text(env, merged.clone());
            self.persist_now();
        }
        if self.app.active().is_none() && &self.app.env == env {
            if self.app.composing_local_command() {
                self.app.persisted_text.clone_from(&merged);
                self.app.command_base = Some(merged);
                self.app.command_restore_on_esc = true;
            } else {
                self.restore();
            }
        }
    }
}

fn steer_error_rewatch(fleet: &FleetClient, key: &ThreadKey, error: &viz_client::Error) -> bool {
    let text = error.to_string();
    if matches!(error, viz_client::Error::NotConnected) || text.starts_with("connection closed:") {
        return true;
    }
    let connected = fleet
        .state()
        .env(&key.env)
        .is_some_and(EnvState::is_connected);
    !connected && !text.starts_with("not_found:")
}

async fn classify_terminal_steer(
    fleet: &FleetClient,
    key: &ThreadKey,
    turn_id: &TurnId,
) -> (SteerResolution, bool) {
    let observed = fleet
        .state()
        .thread(key)
        .is_some_and(|view| super::steer_turn_observed(view, turn_id));
    if observed {
        return (SteerResolution::Materialized, false);
    }
    match steer_prompt_entry_scan(fleet, key, turn_id).await {
        SteerScan::Found => (SteerResolution::Materialized, false),
        SteerScan::Absent => (SteerResolution::Discarded, false),
        SteerScan::Undecided(rewatch) => (SteerResolution::Undecided, rewatch),
    }
}

async fn steer_prompt_entry_scan(
    fleet: &FleetClient,
    key: &ThreadKey,
    turn_id: &TurnId,
) -> SteerScan {
    let mut scan = EntryScan::new(turn_id.clone());
    let mut cursor = EntryCursor::Latest;
    loop {
        let page = fleet
            .call(
                &key.env,
                methods::ThreadEntries {
                    id: key.id.clone(),
                    cursor,
                    limit: Some(200),
                },
            )
            .await
            .map_err(|error| steer_error_rewatch(fleet, key, &error));
        match scan.step(page) {
            ScanOutcome::NeedPage(next) => cursor = next,
            ScanOutcome::Finished(result) => return result,
        }
    }
}

fn merge_new_thread_draft(existing: &str, recovered: &str) -> String {
    if existing.is_empty() {
        return recovered.to_owned();
    }
    if existing == recovered || existing.starts_with(&format!("{recovered}\n")) {
        return existing.to_owned();
    }
    format!("{recovered}\n{existing}")
}

#[cfg(test)]
mod tests {
    use viz_app::protocol::{
        Entry, EntryData, EntryId, EntryPage, Prompt, ThreadId, TurnId, TurnOrigin, TurnStatus,
        TurnSummary,
    };

    use super::{EntryScan, ScanOutcome, SteerScan, merge_new_thread_draft};

    fn summary(turn_id: TurnId) -> TurnSummary {
        TurnSummary {
            id: turn_id,
            thread_id: ThreadId::new(),
            seq: 1,
            status: TurnStatus::Completed,
            prompt: Prompt {
                text: "prompt".into(),
                attachments: Vec::new(),
            },
            origin: TurnOrigin::User,
            error: None,
            usage: None,
            created_at: 0,
            ended_at: None,
        }
    }

    fn entry(seq: i64, turn_id: TurnId) -> Entry {
        Entry {
            seq,
            id: EntryId::new(),
            thread_id: ThreadId::new(),
            turn_id: Some(turn_id),
            data: EntryData::Text {
                text: "text".into(),
            },
            created_at: 0,
        }
    }

    #[test]
    fn new_thread_draft_recovery_merges_without_clobbering() {
        assert_eq!(merge_new_thread_draft("", "/new fix"), "/new fix");
        assert_eq!(
            merge_new_thread_draft("newer work", "/new fix"),
            "/new fix\nnewer work"
        );
        assert_eq!(
            merge_new_thread_draft("/new fix\nnewer work", "/new fix"),
            "/new fix\nnewer work"
        );
    }

    #[test]
    fn entryless_turn_summary_matches_during_scan() {
        let turn_id = TurnId::new();
        let mut scan = EntryScan::new(turn_id.clone());
        let page = EntryPage {
            entries: Vec::new(),
            turns: vec![summary(turn_id)],
            has_more: false,
        };
        assert_eq!(scan.step(Ok(page)), ScanOutcome::Finished(SteerScan::Found));
    }

    #[test]
    fn scan_limit_returns_undecided() {
        let turn_id = TurnId::new();
        let other = TurnId::new();
        let mut scan = EntryScan::new(turn_id);
        for index in 0..super::MAX_SCAN_PAGES {
            let page = EntryPage {
                entries: vec![entry(
                    i64::try_from(index).expect("index fits i64"),
                    other.clone(),
                )],
                turns: Vec::new(),
                has_more: true,
            };
            let outcome = scan.step(Ok(page));
            if index + 1 == super::MAX_SCAN_PAGES {
                assert_eq!(
                    outcome,
                    ScanOutcome::Finished(SteerScan::Undecided(false)),
                    "exhausting the scan limit must stay undecided"
                );
            } else {
                assert!(
                    matches!(outcome, ScanOutcome::NeedPage(_)),
                    "page {index} should require the next page"
                );
            }
        }
    }
}
