//! Async projection feeds derived from the pure reducer: visible image
//! attachments and read-only bot timer requests.

use viz_app::{
    EnvId, FleetState, ThreadKey,
    protocol::{EntryData, Timer},
};

use super::App;
use crate::{Effect, images::AttachmentKey};

impl App {
    pub(super) fn clear_failed_attachments_for(&mut self, key: &ThreadKey) {
        self.attachments_failed
            .retain(|attachment| !attachment.belongs_to(key));
    }

    pub(super) fn release_attachment_bookkeeping(&mut self, key: &ThreadKey) {
        self.attachments_in_flight
            .retain(|attachment| !attachment.belongs_to(key));
        self.clear_failed_attachments_for(key);
    }

    pub(super) fn request_attachments(&mut self, fleet: &FleetState, effects: &mut Vec<Effect>) {
        if !self.inline_images {
            return;
        }
        let Some(key) = self.active().cloned() else {
            return;
        };
        let Some(view) = fleet.thread(&key) else {
            return;
        };
        for entry in view.entries() {
            let EntryData::Prompt { attachments, .. } = &entry.data else {
                continue;
            };
            for attachment in attachments {
                if !attachment.mime.starts_with("image/") {
                    continue;
                }
                let attachment_key = AttachmentKey::new(&key, attachment.digest.clone());
                if self.attachments_in_flight.contains(&attachment_key)
                    || self.attachments_failed.contains(&attachment_key)
                {
                    continue;
                }
                let _inserted = self.attachments_in_flight.insert(attachment_key);
                effects.push(Effect::FetchAttachment {
                    key: key.clone(),
                    digest: attachment.digest.clone(),
                    name: attachment.name.clone(),
                });
            }
        }
    }

    pub(super) fn request_bot_timers(&mut self, fleet: &FleetState, effects: &mut Vec<Effect>) {
        let Some(key) = self.active().cloned() else {
            return;
        };
        let Some(bot) = bot_handle(fleet, &key) else {
            return;
        };
        let timer_key = (key.env, bot);
        if self.bot_timers.contains_key(&timer_key)
            || self.bot_timers_pending.contains(&timer_key)
            || self.bot_timers_failed.contains(&timer_key)
        {
            return;
        }
        let _inserted = self.bot_timers_pending.insert(timer_key.clone());
        effects.push(Effect::LoadBotTimers {
            env: timer_key.0,
            bot: timer_key.1,
        });
    }

    pub(crate) fn bot_timers<'a>(&'a self, env: &EnvId, bot: &str) -> &'a [Timer] {
        self.bot_timers
            .get(&(env.clone(), bot.to_owned()))
            .map_or(&[], Vec::as_slice)
    }
}

pub fn bot_handle(fleet: &FleetState, key: &ThreadKey) -> Option<String> {
    fleet
        .thread(key)
        .map(|view| view.detail().summary.bot.clone())
        .unwrap_or_default()
        .or_else(|| fleet.summary(key).and_then(|summary| summary.bot.clone()))
}
