//! Pending-turn drain and deferred child wakeup.

use viz_protocol::TurnOrigin;

use super::{Actor, ThreadResult, ThreadsError};
use crate::store::{NewTurn, StartedTurn, TurnCompletion};

impl Actor {
    pub(super) async fn maybe_start_child_wakeup(&mut self) {
        if self.pending_child.is_none() || !self.execution.is_idle() {
            return;
        }
        let Some(prompts) = self.pending_child.take() else {
            return;
        };
        let text = if prompts.is_empty() {
            "Subagent finished.".to_owned()
        } else {
            prompts.join("\n\n")
        };
        if let Err(error) = self
            .submit_turn(NewTurn {
                text,
                attachments: Vec::new(),
                origin: TurnOrigin::Agent,
                reply_to: None,
                turn_id: None,
            })
            .await
        {
            tracing::warn!(%error, thread = %self.thread_id, "starting child completion turn");
            if self.execution.is_idle() && self.pending_child.is_none() {
                self.settle_idle().await;
            }
        }
    }

    pub(super) async fn on_drain(&mut self) -> ThreadResult<()> {
        if !self.execution.is_idle() {
            return Ok(());
        }
        let started = self.store.running_turn(self.thread_id.clone()).await?;
        let Some(started) = started else {
            return Ok(());
        };
        let stored = self.thread().await?;
        let resolved = match self
            .resolve_settings(stored.summary.harness.as_deref(), &stored.summary.settings)
            .await
        {
            Ok(resolved) => resolved,
            Err(error) => {
                self.fail_claimed(started, error.to_string()).await;
                return Ok(());
            }
        };
        self.start_claimed(started, resolved).await;
        if let Some(reason) = &self.exit_reason {
            return Err(ThreadsError::Execution(reason.clone()));
        }
        Ok(())
    }

    async fn fail_claimed(&mut self, started: StartedTurn, message: String) {
        let finished = self
            .store
            .finish_turn(
                started.summary.id,
                TurnCompletion::Failed { error: message },
                None,
            )
            .await;
        match finished {
            Ok(summary) => {
                let outcome = self.publish_turn_ended(&summary, None, started.reply_to);
                self.publish_child_finished(outcome, None, summary.error.clone());
                self.settle_idle().await;
                Box::pin(self.maybe_start_child_wakeup()).await;
            }
            Err(error) => {
                self.terminal_failure(format!("could not finish turn: {error}"));
            }
        }
    }
}
