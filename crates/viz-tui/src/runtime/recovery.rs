//! Runtime recovery helpers: pending-steer waiters and failed `/new` draft
//! preservation.

use ratatui::backend::Backend;
use viz_app::{
    DraftTarget, EnvId, ThreadKey,
    protocol::{TurnId, WaitOutcome, methods},
};
use viz_client::{Error as ClientError, FleetClient};

use super::{Runtime, jobs::Done};

impl<B: Backend<Error = std::io::Error> + Send + 'static> Runtime<B> {
    pub(super) fn spawn_steer_watcher(&mut self, key: ThreadKey, turn_id: TurnId) {
        let fleet = self.fleet.clone();
        self.spawn(async move {
            let outcome = wait_turn(&fleet, &key, &turn_id).await;
            Done::Steer {
                key,
                turn_id,
                outcome,
            }
        });
    }

    pub(super) fn complete_steer(
        &mut self,
        key: &ThreadKey,
        turn_id: &TurnId,
        outcome: Result<WaitOutcome, ClientError>,
    ) {
        let matches = self
            .pending_steers
            .get(key)
            .is_some_and(|capture| &capture.turn_id == turn_id);
        if !matches {
            return;
        }
        match outcome {
            Ok(WaitOutcome::Discarded { error }) => {
                if let Some(capture) = self.pending_steers.remove(key) {
                    self.recover_steer(key, capture, error.as_deref());
                }
            }
            Ok(
                WaitOutcome::Completed { .. }
                | WaitOutcome::WaitingQuestion { .. }
                | WaitOutcome::Timeout,
            ) => {
                let _removed = self.pending_steers.remove(key);
            }
            Err(error) => {
                let _removed = self.pending_steers.remove(key);
                self.app.notice = format!("Steer may not have gone through: {error}");
            }
        }
    }

    pub(super) fn recover_new_thread_draft(&mut self, env: &EnvId, text: &str) {
        let target = DraftTarget::New(env.clone());
        let existing = self.drafts.text(&target).to_owned();
        let merged = merge_new_thread_draft(&existing, text);
        if merged != existing {
            let _revision = self.drafts.set_text(&target, merged.clone());
            self.flush_drafts();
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

async fn wait_turn(
    fleet: &FleetClient,
    key: &ThreadKey,
    turn_id: &TurnId,
) -> Result<WaitOutcome, ClientError> {
    loop {
        let result = fleet
            .call(
                &key.env,
                methods::ThreadWaitTurn {
                    id: key.id.clone(),
                    turn_id: turn_id.clone(),
                    timeout_ms: None,
                },
            )
            .await;
        match result {
            Err(error) if error.is_disconnected() => {
                let _hello = fleet.wait_connected(&key.env).await?;
            }
            Err(error) if error.is_not_found() => {
                return Ok(WaitOutcome::Discarded { error: None });
            }
            other => return other,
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
