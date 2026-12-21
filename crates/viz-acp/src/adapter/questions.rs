//! Permission and elicitation question handling for the ACP adapter.
use agent_client_protocol::{
    JsonRpcResponse,
    v1::{
        Responder,
        schema::{
            CreateElicitationRequest, CreateElicitationResponse, ElicitationAction, ElicitationMode,
        },
    },
};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use viz_protocol::NoticeLevel;

use super::{Adapter, HarnessEvent, Inbound, Stage, TurnState};
use crate::{PendingQuestion, question::Form, turn::WeakInbox};

impl Adapter {
    pub(super) fn elicitation(
        &mut self,
        request: CreateElicitationRequest,
        responder: Responder<CreateElicitationResponse>,
    ) {
        let ElicitationMode::Form(form) = request.mode else {
            let declined = CreateElicitationResponse::new(ElicitationAction::Decline);
            Self::respond(responder, declined);
            return;
        };
        let form = Form::new(form.requested_schema);
        let (pending, answer) = PendingQuestion::form(form, request.message);
        self.ask(pending, answer, responder, Form::cancelled);
    }

    /// Whether a turn is still active for tool tracking, even after its
    /// questions were withdrawn for a tool-safe cancellation.
    pub(super) const fn turn_active(&self) -> bool {
        matches!(self.turn, TurnState::Active { .. }) && !self.done
    }

    /// A cancellation token for the active turn's question eligibility.
    fn active_question(&self) -> Option<CancellationToken> {
        let TurnState::Active { questions } = &self.turn else {
            return None;
        };
        questions
            .as_ref()
            .filter(|token| !token.is_cancelled())
            .cloned()
    }

    fn ask<T: JsonRpcResponse + Send + 'static>(
        &mut self,
        pending: PendingQuestion,
        answer: oneshot::Receiver<T>,
        responder: Responder<T>,
        cancelled: fn() -> T,
    ) {
        let Some(questions) = self.active_question() else {
            let reason = if !matches!(self.stage, Stage::Ready(_)) {
                "before the session was open"
            } else if !matches!(self.turn, TurnState::Active { .. }) {
                "outside a running turn"
            } else {
                "after the turn was cancelled"
            };
            let message = format!(
                "the harness asked \"{}\" {reason}; the question was cancelled",
                pending.question().message()
            );
            self.emit(HarnessEvent::Notice {
                level: NoticeLevel::Warning,
                message,
            });
            Self::respond(responder, cancelled());
            return;
        };
        let id = pending.question().id().clone();
        self.emit(HarnessEvent::Question(pending));
        if self.done {
            Self::respond(responder, cancelled());
            return;
        }
        self.open_questions.push(id.clone());
        let inbox = WeakInbox {
            tx: self.inbox.clone(),
            overload: self.overload.clone(),
        };
        let harness = responder.cancellation();
        tokio::spawn(async move {
            let response = tokio::select! {
                biased;
                () = harness.cancelled() => {
                    inbox.send(Inbound::Withdrawn(id.clone()));
                    cancelled()
                }
                () = questions.cancelled() => cancelled(),
                answer = answer => {
                    inbox.send(Inbound::Resolved(id.clone()));
                    answer.unwrap_or_else(|_dropped| cancelled())
                }
            };
            Self::respond(responder, response);
        });
    }

    pub(super) fn respond<T: JsonRpcResponse>(responder: Responder<T>, response: T) {
        if let Err(error) = responder.respond(response) {
            tracing::debug!(%error, "could not answer the harness");
        }
    }
}
