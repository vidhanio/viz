//! Prompts a bot's home gets on a schedule.
//!
//! A schedule lives only in its bot's `bot.toml`, read again whenever the
//! timer task looks. Its next occurrence counts from its latest firing, so an
//! edit takes effect at once. After downtime only the latest missed
//! occurrence fires. One transaction records the occurrence and queues its
//! run, and an occurrence fires at most once, so a repeated local time or a
//! retry never queues it twice.

use std::collections::{BTreeMap, HashSet};

use jiff::{Timestamp, ZonedDateTime, tz::TimeZone};
use serde::Deserialize;
use viz_protocol::{BotHandle, BotSchedule, Prompt, ScheduleTiming};

use super::super::{StoredId as _, Workspace, runs};
use crate::error::Error;

/// The longest schedule name.
const NAME_CHARS: usize = 64;

/// A `[[schedule]]` table as the bot's files spell it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ScheduleFile {
    name: String,
    cron: String,
    tz: Option<String>,
    prompt: String,
}

/// A bot's schedule, read from its `bot.toml`.
#[derive(Debug)]
pub(super) struct Schedule {
    file: ScheduleFile,
    timing: Timing,
}

/// When a schedule fires.
#[derive(Debug)]
enum Timing {
    Cron {
        cron: Box<croner::Cron>,
        zone: TimeZone,
    },
    Invalid {
        error: String,
    },
}

impl Schedule {
    /// The schedules of `files`, in order; a name used before is invalid.
    pub(super) fn read_all(files: Vec<ScheduleFile>) -> Vec<Self> {
        let mut names = HashSet::new();
        files
            .into_iter()
            .map(|file| {
                let timing = if names.insert(file.name.clone()) {
                    Timing::read(&file)
                } else {
                    Timing::Invalid {
                        error: format!("another schedule is named {:?}", file.name),
                    }
                };
                Self { file, timing }
            })
            .collect()
    }

    pub(super) fn wire(&self) -> BotSchedule {
        BotSchedule {
            name: self.file.name.clone(),
            prompt: self.file.prompt.clone(),
            timing: match &self.timing {
                Timing::Cron { .. } => ScheduleTiming::Cron {
                    cron: self.file.cron.clone(),
                    tz: self.file.tz.clone(),
                },
                Timing::Invalid { error } => ScheduleTiming::Invalid {
                    error: error.clone(),
                },
            },
        }
    }
}

impl Timing {
    fn read(file: &ScheduleFile) -> Self {
        let chars = file.name.chars().count();
        if chars == 0 || chars > NAME_CHARS {
            return Self::Invalid {
                error: format!("a schedule's name is 1 to {NAME_CHARS} characters"),
            };
        }
        if file.prompt.trim().is_empty() {
            return Self::Invalid {
                error: "a schedule's prompt is empty".to_owned(),
            };
        }
        let cron = match file.cron.parse::<croner::Cron>() {
            Ok(cron) => cron,
            Err(error) => {
                return Self::Invalid {
                    error: format!("cron {:?}: {error}", file.cron),
                };
            }
        };
        let zone = match &file.tz {
            None => TimeZone::system(),
            Some(name) => match TimeZone::get(name) {
                Ok(zone) => zone,
                Err(error) => {
                    return Self::Invalid {
                        error: format!("time zone {name:?}: {error}"),
                    };
                }
            },
        };
        Self::Cron {
            cron: Box::new(cron),
            zone,
        }
    }
}

/// One schedule's occurrences, from where it counts.
struct Occurrences<'a> {
    cron: &'a croner::Cron,
    zone: &'a TimeZone,
    /// Its latest firing, or when the timer task first saw it.
    since: Timestamp,
}

impl Occurrences<'_> {
    /// The latest occurrence after `since` and no later than `now`.
    fn due(&self, now: Timestamp) -> Option<Timestamp> {
        let latest = self
            .cron
            .find_previous_occurrence(&ZonedDateTime::new(now, self.zone.clone()), true)
            .ok()?
            .timestamp();
        (latest > self.since).then_some(latest)
    }

    /// The first occurrence after `now`.
    fn next(&self, now: Timestamp) -> Option<Timestamp> {
        self.cron
            .find_next_occurrence(&ZonedDateTime::new(now, self.zone.clone()), false)
            .ok()
            .map(|next| next.timestamp())
    }
}

/// When the timer task first saw each schedule that has never fired, by bot
/// and name: such a schedule starts at its next occurrence from then.
pub(super) type FirstSeen = BTreeMap<(BotHandle, String), Timestamp>;

impl Workspace {
    /// Fires each bot's schedule whose occurrence is due by `now`, and
    /// returns when to look next: the soonest next occurrence, or `retry`
    /// when one could not fire.
    pub(super) async fn fire_schedules(
        &self,
        now: Timestamp,
        retry: Timestamp,
        first_seen: &mut FirstSeen,
    ) -> Result<Option<Timestamp>, Error> {
        let mut next: Option<Timestamp> = None;
        for (bot, schedules) in self.bots.schedules().await? {
            for schedule in schedules {
                let Timing::Cron { cron, zone } = &schedule.timing else {
                    continue;
                };
                let name = &schedule.file.name;
                let since = self.last_firing(&bot, name).await?.unwrap_or_else(|| {
                    *first_seen.entry((bot.clone(), name.clone())).or_insert(now)
                });
                let occurrences = Occurrences { cron, zone, since };
                let fired = match occurrences.due(now) {
                    Some(due) => self.fire_schedule(&bot, &schedule, due).await,
                    None => Ok(()),
                };
                let soonest = match fired {
                    Ok(()) => occurrences.next(now),
                    Err(error) => {
                        tracing::warn!(%error, %bot, schedule = name, "firing a schedule");
                        Some(retry)
                    }
                };
                next = next.into_iter().chain(soonest).min();
            }
        }
        Ok(next)
    }

    async fn last_firing(&self, bot: &BotHandle, name: &str) -> Result<Option<Timestamp>, Error> {
        let bot = bot.to_string();
        let name = name.to_owned();
        let last = self
            .db
            .read(async move |db| {
                Ok(sqlx::query_scalar!(
                    "SELECT max(scheduled) AS \"scheduled: i64\" FROM schedule_firings
                     WHERE bot = ?1 AND name = ?2",
                    bot,
                    name
                )
                .fetch_one(&mut *db)
                .await?)
            })
            .await?;
        last.map(Timestamp::from_millisecond)
            .transpose()
            .map_err(Error::corrupt)
    }

    /// Records `schedule`'s occurrence `due` and queues its run in `bot`'s
    /// home, unless it already fired.
    async fn fire_schedule(
        &self,
        bot: &BotHandle,
        schedule: &Schedule,
        due: Timestamp,
    ) -> Result<(), Error> {
        let home = self.bot_home(bot.clone()).await?;
        let prompt = Prompt::new(format!(
            "Your schedule {} is due ({due}):\n\n{}",
            schedule.file.name,
            schedule.file.prompt.trim()
        ));
        let bot = bot.to_string();
        let name = schedule.file.name.clone();
        let scheduled = due.as_millisecond();
        self.db
            .write(async move |tx| {
                let fired = sqlx::query_scalar!(
                    "SELECT 1 AS \"fired: i64\" FROM schedule_firings
                     WHERE bot = ?1 AND name = ?2 AND scheduled = ?3",
                    bot,
                    name,
                    scheduled
                )
                .fetch_optional(&mut **tx)
                .await?;
                if fired.is_some() {
                    return Ok(());
                }
                let run = runs::enqueue_schedule(tx, home, &prompt).await?;
                let run_key = run.stored();
                sqlx::query!(
                    "INSERT INTO schedule_firings (bot, name, scheduled, run)
                     VALUES (?1, ?2, ?3, ?4)",
                    bot,
                    name,
                    scheduled,
                    run_key
                )
                .execute(&mut **tx)
                .await?;
                Ok(())
            })
            .await
    }
}
