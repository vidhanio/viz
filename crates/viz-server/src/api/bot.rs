//! Bot reminder RPC handlers.

use viz_protocol::{Response, RpcError, Timer, TimerId, methods};

use super::Rpc;

impl Rpc {
    pub(super) async fn bot_remind(
        &self,
        params: methods::BotRemind,
    ) -> Result<Response, RpcError> {
        self.bots
            .validate_reminder(
                &params.bot,
                params.recurrence.as_deref(),
                params.reply_to.as_deref(),
            )
            .map_err(|error| RpcError::invalid_input(error.to_string()))?;
        let timer = self
            .store
            .upsert_timer(Timer {
                id: TimerId::new(),
                bot: params.bot,
                due_at: params.due_at,
                recurrence: params.recurrence,
                prompt: params.prompt,
                reply_to: params.reply_to,
            })
            .await?;
        Ok(Response::Timer(timer))
    }

    pub(super) async fn bot_reminders(
        &self,
        params: methods::BotReminders,
    ) -> Result<Response, RpcError> {
        Ok(Response::Timers {
            timers: self.store.list_timers(params.bot.as_deref()).await?,
        })
    }

    pub(super) async fn bot_cancel_reminder(
        &self,
        params: methods::BotCancelReminder,
    ) -> Result<Response, RpcError> {
        if self
            .bots
            .cancel_reminder(params.id.clone())
            .await
            .map_err(|error| RpcError::invalid_input(error.to_string()))?
        {
            Ok(Response::Ok)
        } else {
            Err(RpcError::not_found(format!("no timer {}", params.id)))
        }
    }
}
