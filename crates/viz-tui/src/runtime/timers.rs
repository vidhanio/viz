//! Read-only bot timer loading through `bot.reminders`.

use ratatui::backend::Backend;
use viz_app::{EnvId, protocol::methods};

use super::{JobGuard, Runtime, jobs::Done};

impl<B: Backend<Error = std::io::Error> + Send + 'static> Runtime<B> {
    pub(super) fn load_bot_timers(&mut self, env: EnvId, bot: String) {
        let fleet = self.fleet.clone();
        self.spawn_job(
            Some(JobGuard::BotTimers {
                env: env.clone(),
                bot: bot.clone(),
            }),
            async move {
                let result = fleet
                    .call(
                        &env,
                        methods::BotReminders {
                            bot: Some(bot.clone()),
                        },
                    )
                    .await
                    .map_err(|error| error.to_string());
                Done::Msg(crate::Msg::BotTimersLoaded { env, bot, result })
            },
        );
    }
}
