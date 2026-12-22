//! Runtime recovery helpers: authoritative pending-steer watchers and
//! failed `/new` draft preservation.

use anyhow::Result;
use ratatui::backend::Backend;
use viz_app::{
    EnvId, ThreadKey,
    protocol::{EntryCursor, TurnId, TurnOutcome, WaitOutcome, methods},
};
use viz_client::FleetClient;

use super::{Runtime, SteerResolution, jobs::Done};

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
            let resolution = match outcome {
                Ok(WaitOutcome::Completed { status, .. }) => match status {
                    TurnOutcome::Completed | TurnOutcome::Interrupted => {
                        SteerResolution::Materialized
                    }
                    TurnOutcome::Cancelled | TurnOutcome::Failed => {
                        let observed = fleet
                            .state()
                            .thread(&key)
                            .is_some_and(|view| super::steer_turn_observed(view, &turn_id));
                        if observed {
                            SteerResolution::Materialized
                        } else {
                            match steer_has_prompt_entry(&fleet, &key, &turn_id).await {
                                Ok(true) => SteerResolution::Materialized,
                                Ok(false) => SteerResolution::Discarded,
                                Err(_) => SteerResolution::Undecided,
                            }
                        }
                    }
                },
                Ok(WaitOutcome::WaitingQuestion { .. } | WaitOutcome::Timeout) | Err(_) => {
                    SteerResolution::Undecided
                }
            };
            Done::Steer {
                key,
                turn_id,
                resolution,
            }
        });
    }

    pub(super) fn recover_new_thread_draft(&mut self, env: &EnvId, text: &str) {
        let existing = self.drafts.new_text(env).to_owned();
        let merged = merge_new_thread_draft(&existing, text);
        if merged == existing {
            return;
        }
        let _revision = self.drafts.set_new_text(env, merged);
        self.persist_now();
    }
}

async fn steer_has_prompt_entry(
    fleet: &FleetClient,
    key: &ThreadKey,
    turn_id: &TurnId,
) -> Result<bool, String> {
    let mut cursor = EntryCursor::Latest;
    for _ in 0..20 {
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
            .map_err(|error| error.to_string())?;
        if page
            .entries
            .iter()
            .any(|entry| entry.turn_id.as_ref() == Some(turn_id))
        {
            return Ok(true);
        }
        let Some(first) = page.entries.first() else {
            return Ok(false);
        };
        if !page.has_more {
            return Ok(false);
        }
        cursor = EntryCursor::Before { seq: first.seq };
    }
    Ok(false)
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
    use super::merge_new_thread_draft;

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
}
