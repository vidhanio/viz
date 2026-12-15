//! Prompts a bot's home or an isolated schedule thread gets on a schedule.
//!
//! Config schedules come from the bot's declaration; repo schedules are read
//! strictly read-only from `schedules.toml` at the checkout's `HEAD`. Each
//! `(bot, source, name)` is anchored durably when first seen, and after
//! downtime only its latest missed occurrence fires, and only within its
//! Hermes grace window.

use std::{
    collections::{BTreeMap, HashSet},
    fmt::Write as _,
    path::PathBuf,
};

use jiff::{Timestamp, ZonedDateTime, tz::TimeZone};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;
use viz_git::Repository;
use viz_protocol::{
    BotHandle, BotSchedule, Prompt, ScheduleSource, ScheduleTarget, ScheduleTiming, ThreadId,
};

use super::{
    super::{StoredId as _, Workspace, runs, threads},
    Bots, Runner,
};
use crate::error::Error;

/// The longest schedule name.
const NAME_CHARS: usize = 64;

/// The bot repository file carrying schedules maintained by the bot.
const REPO_SCHEDULES: &str = "schedules.toml";

/// The smallest Hermes grace window: two minutes.
const MIN_GRACE_MS: i64 = 2 * 60 * 1000;

/// The largest Hermes grace window: two hours.
const MAX_GRACE_MS: i64 = 2 * 60 * 60 * 1000;

/// A `[[schedule]]` table in a bot declaration or `schedules.toml`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ScheduleFile {
    name: String,
    cron: String,
    tz: Option<String>,
    prompt: String,
    target: Option<String>,
    skill: Option<String>,
}

/// A skill directory name validated as one safe path component.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SkillName(String);

impl SkillName {
    /// Parses `text` as a safe single path component.
    fn parse(text: &str) -> Result<Self, String> {
        let safe = !text.is_empty()
            && text != "."
            && !text.contains("..")
            && !text.contains('/')
            && !text.contains('\\')
            && !text.contains('\0');
        if safe {
            Ok(Self(text.to_owned()))
        } else {
            Err(format!("skill {text:?} must be one safe path component"))
        }
    }

    fn as_str(&self) -> &str {
        &self.0
    }

    fn path(&self) -> String {
        format!("skills/{}/SKILL.md", self.0)
    }
}

/// Whether a schedule's name was already used in its source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NameUse {
    First,
    Duplicate,
}

/// A bot's schedule, read from its declaration or repository.
#[derive(Debug)]
pub(super) struct Schedule {
    source: ScheduleSource,
    file: ScheduleFile,
    target: ScheduleTarget,
    skill: Option<SkillName>,
    timing: Timing,
}

/// When a schedule, or a bot's dreaming, fires.
#[derive(Debug)]
pub(super) enum Timing {
    Cron {
        cron: Box<croner::Cron>,
        zone: TimeZone,
    },
    Invalid {
        error: String,
    },
}

/// A bot repository resolved to one immutable `HEAD` commit.
struct RepoHead {
    repository: Repository,
    revision: String,
}

impl RepoHead {
    async fn read(&self, path: &str) -> Result<Option<Vec<u8>>, Error> {
        let cancel = CancellationToken::new();
        Ok(self
            .repository
            .read_at(&self.revision, path, &cancel)
            .await?)
    }
}

/// One schedule pass over a bot's repository, pinned to a single `HEAD`.
struct RepoSchedules {
    head: Option<RepoHead>,
    schedules: Vec<Schedule>,
}

impl RepoSchedules {
    /// Reads `skills/<skill>/SKILL.md` from the pass's pinned revision.
    async fn skill(&self, skill: &SkillName) -> Result<Option<Vec<u8>>, Error> {
        match &self.head {
            Some(head) => head.read(&skill.path()).await,
            None => Ok(None),
        }
    }
}

/// The isolated thread and directory a scheduled run gets outside the home
/// repository.
struct IsolatedRun {
    runner: Runner,
    thread: ThreadId,
    path: PathBuf,
}

impl Schedule {
    /// The config schedules of `files`, in order; a name used before is
    /// invalid.
    pub(super) fn read_all(files: Vec<ScheduleFile>) -> Vec<Self> {
        Self::read_files(ScheduleSource::Config, files)
    }

    /// The schedules of `files` under `source`, in order; a duplicate name is
    /// invalid.
    fn read_files(source: ScheduleSource, files: Vec<ScheduleFile>) -> Vec<Self> {
        let mut names = HashSet::new();
        files
            .into_iter()
            .map(|file| {
                let name_use = if names.insert(file.name.clone()) {
                    NameUse::First
                } else {
                    NameUse::Duplicate
                };
                Self::read(source, file, name_use)
            })
            .collect()
    }

    fn read(source: ScheduleSource, file: ScheduleFile, name_use: NameUse) -> Self {
        let mut error = match name_use {
            NameUse::First => None,
            NameUse::Duplicate => Some(format!("another schedule is named {:?}", file.name)),
        };
        let target = file.target.as_deref().map_or(ScheduleTarget::Home, |text| {
            ScheduleTarget::parse(text).unwrap_or_else(|| {
                error.get_or_insert_with(|| {
                    format!("target {text:?} is not \"home\" or \"isolated\"")
                });
                ScheduleTarget::Home
            })
        });
        let skill = file.skill.as_deref().and_then(|text| {
            SkillName::parse(text)
                .map_err(|message| {
                    error.get_or_insert(message);
                })
                .ok()
        });
        let timing = error.map_or_else(|| Timing::read(&file), |error| Timing::Invalid { error });
        Self {
            source,
            file,
            target,
            skill,
            timing,
        }
    }

    /// The schedules of a repository's `schedules.toml`. Whole-file and
    /// per-entry errors become invalid schedules beside the readable ones.
    fn read_repo(text: &str) -> Vec<Self> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct RepoFile {
            #[serde(default)]
            schedule: Vec<toml::Value>,
        }
        let file: RepoFile = match toml::from_str(text) {
            Ok(file) => file,
            Err(error) => {
                return vec![Self::invalid_repo(
                    REPO_SCHEDULES.to_owned(),
                    format!("{REPO_SCHEDULES}: {error}"),
                )];
            }
        };
        let mut names = HashSet::new();
        file.schedule
            .into_iter()
            .enumerate()
            .map(|(index, value)| {
                let name_hint = value
                    .get("name")
                    .and_then(toml::Value::as_str)
                    .map(str::to_owned);
                match value.try_into::<ScheduleFile>() {
                    Ok(file) => {
                        let name_use = if names.insert(file.name.clone()) {
                            NameUse::First
                        } else {
                            NameUse::Duplicate
                        };
                        Self::read(ScheduleSource::Repo, file, name_use)
                    }
                    Err(error) => {
                        let name = name_hint.filter(|name| !name.is_empty()).map_or_else(
                            || format!("schedules.toml[{}]", index + 1),
                            |name| name.chars().take(NAME_CHARS).collect(),
                        );
                        Self::invalid_repo(
                            name,
                            format!("{REPO_SCHEDULES} entry {}: {error}", index + 1),
                        )
                    }
                }
            })
            .collect()
    }

    /// An invalid repo schedule, surfaced beside valid ones.
    const fn invalid_repo(name: String, error: String) -> Self {
        Self {
            source: ScheduleSource::Repo,
            file: ScheduleFile {
                name,
                cron: String::new(),
                tz: None,
                prompt: String::new(),
                target: None,
                skill: None,
            },
            target: ScheduleTarget::Home,
            skill: None,
            timing: Timing::Invalid { error },
        }
    }

    pub(super) fn wire(&self) -> BotSchedule {
        BotSchedule {
            name: self.file.name.clone(),
            prompt: self.file.prompt.clone(),
            timing: self.timing.wire(&self.file.cron, self.file.tz.as_deref()),
            source: self.source,
            target: self.target,
            skill: self.file.skill.clone(),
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
        Self::parse(&file.cron, file.tz.as_deref())
    }

    /// The occurrences of `cron` in time zone `tz`, the server's own when
    /// unset.
    pub(super) fn parse(cron: &str, tz: Option<&str>) -> Self {
        let cron_text = cron;
        let cron = match cron_text.parse::<croner::Cron>() {
            Ok(cron) => cron,
            Err(error) => {
                return Self::Invalid {
                    error: format!("cron {cron_text:?}: {error}"),
                };
            }
        };
        let zone = match tz {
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

    /// The timing as clients see it, read from `cron` and `tz`.
    pub(super) fn wire(&self, cron: &str, tz: Option<&str>) -> ScheduleTiming {
        match self {
            Self::Cron { .. } => ScheduleTiming::Cron {
                cron: cron.to_owned(),
                tz: tz.map(str::to_owned),
            },
            Self::Invalid { error } => ScheduleTiming::Invalid {
                error: error.clone(),
            },
        }
    }

    /// Its occurrences after `since`, unless it never fires.
    pub(super) fn after(&self, since: Timestamp) -> Option<Occurrences<'_>> {
        match self {
            Self::Cron { cron, zone } => Some(Occurrences { cron, zone, since }),
            Self::Invalid { .. } => None,
        }
    }
}

/// What a timing's occurrences owe by `now`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Due {
    /// The latest missed occurrence within its grace window fires at this
    /// instant.
    Fire(Timestamp),
    /// The latest missed occurrence is older than its grace window; advance
    /// past it without firing.
    Stale,
    /// Nothing has come due since the last firing or anchor.
    Nothing,
}

/// One timing's occurrences, from where it counts.
pub(super) struct Occurrences<'a> {
    cron: &'a croner::Cron,
    zone: &'a TimeZone,
    /// Its latest firing or anchor, or when it was first seen.
    since: Timestamp,
}

impl Occurrences<'_> {
    /// The latest occurrence after `since` and no later than `now`.
    fn latest_due(&self, now: Timestamp) -> Option<Timestamp> {
        let latest = self
            .cron
            .find_previous_occurrence(&ZonedDateTime::new(now, self.zone.clone()), true)
            .ok()?
            .timestamp();
        (latest > self.since).then_some(latest)
    }

    /// The Hermes grace window around `latest`: half the schedule's period
    /// between adjacent occurrences, clamped to two minutes through two
    /// hours.
    fn grace_ms(&self, latest: Timestamp) -> i64 {
        let next = self
            .cron
            .find_next_occurrence(&ZonedDateTime::new(latest, self.zone.clone()), false)
            .ok()
            .map(|next| next.timestamp());
        let period = next.map_or(MAX_GRACE_MS.saturating_mul(2), |next| {
            next.as_millisecond()
                .saturating_sub(latest.as_millisecond())
                .max(0)
        });
        (period / 2).clamp(MIN_GRACE_MS, MAX_GRACE_MS)
    }

    /// The latest occurrence after `since` and no later than `now`, with the
    /// Hermes grace window.
    pub(super) fn due(&self, now: Timestamp) -> Due {
        let Some(latest) = self.latest_due(now) else {
            return Due::Nothing;
        };
        let age = now.as_millisecond().saturating_sub(latest.as_millisecond());
        if age <= self.grace_ms(latest) {
            Due::Fire(latest)
        } else {
            Due::Stale
        }
    }

    /// The first occurrence after `now`.
    pub(super) fn next(&self, now: Timestamp) -> Option<Timestamp> {
        self.cron
            .find_next_occurrence(&ZonedDateTime::new(now, self.zone.clone()), false)
            .ok()
            .map(|next| next.timestamp())
    }
}

/// Evaluates a schedule's Hermes grace verdict, for tests.
#[cfg(feature = "test-util")]
pub(in crate::workspace) fn schedule_due(
    cron: &str,
    tz: Option<&str>,
    since: Timestamp,
    now: Timestamp,
) -> Result<crate::workspace::test_util::ScheduleDue, Error> {
    let timing = Timing::parse(cron, tz);
    let Some(occurrences) = timing.after(since) else {
        return Err(Error::invalid(format!(
            "invalid schedule cron {cron:?} in time zone {tz:?}"
        )));
    };
    Ok(match occurrences.due(now) {
        Due::Fire(at) => crate::workspace::test_util::ScheduleDue::Fire(at),
        Due::Stale => crate::workspace::test_util::ScheduleDue::Stale,
        Due::Nothing => crate::workspace::test_util::ScheduleDue::Nothing,
    })
}

/// When the timer task first saw each bot's dream cron, by bot: a dream cron
/// starts at its next occurrence from then.
pub(super) type FirstSeen = BTreeMap<BotHandle, Timestamp>;

impl Bots {
    async fn pinned_head(&self, handle: &BotHandle) -> Result<Option<RepoHead>, Error> {
        let cancel = CancellationToken::new();
        let repository = self.repository(handle, &cancel).await?;
        let Some(revision) = repository.head(&cancel).await? else {
            return Ok(None);
        };
        Ok(Some(RepoHead {
            repository,
            revision,
        }))
    }

    /// One schedule pass over `handle`'s repository: `schedules.toml` and
    /// any skill files all read from the same pinned `HEAD` revision.
    async fn pinned_schedules(&self, handle: &BotHandle) -> RepoSchedules {
        let head = match self.pinned_head(handle).await {
            Ok(head) => head,
            Err(error) => {
                tracing::warn!(%error, %handle, "reading bot schedules.toml");
                return RepoSchedules {
                    head: None,
                    schedules: vec![Schedule::invalid_repo(
                        REPO_SCHEDULES.to_owned(),
                        format!("{REPO_SCHEDULES}: {error}"),
                    )],
                };
            }
        };
        let Some(head) = head else {
            return RepoSchedules {
                head: None,
                schedules: Vec::new(),
            };
        };
        let schedules = match head.read(REPO_SCHEDULES).await {
            Ok(Some(bytes)) => match String::from_utf8(bytes) {
                Ok(text) => Schedule::read_repo(&text),
                Err(error) => {
                    let message = format!("{REPO_SCHEDULES} is not UTF-8: {error}");
                    tracing::warn!(%handle, error = %message, "reading bot schedules.toml");
                    vec![Schedule::invalid_repo(REPO_SCHEDULES.to_owned(), message)]
                }
            },
            Ok(None) => Vec::new(),
            Err(error) => {
                tracing::warn!(%error, %handle, "reading bot schedules.toml");
                vec![Schedule::invalid_repo(
                    REPO_SCHEDULES.to_owned(),
                    format!("{REPO_SCHEDULES}: {error}"),
                )]
            }
        };
        RepoSchedules {
            head: Some(head),
            schedules,
        }
    }

    /// The repository schedules at the bot's current `HEAD`, for `bot.show`.
    pub(super) async fn repo_schedules(&self, handle: &BotHandle) -> Vec<Schedule> {
        self.pinned_schedules(handle).await.schedules
    }
}

impl Workspace {
    /// Fires each bot's schedule whose occurrence is due by `now`, and
    /// returns when to look next: the soonest next occurrence, or `retry`
    /// when one could not fire.
    pub(super) async fn fire_schedules(
        &self,
        now: Timestamp,
        retry: Timestamp,
    ) -> Result<Option<Timestamp>, Error> {
        let mut next: Option<Timestamp> = None;
        for (bot, settings) in &self.bots.declarations.settings {
            let repo = self.bots.pinned_schedules(bot).await;
            for schedule in settings.schedules.iter().chain(repo.schedules.iter()) {
                let later = self
                    .fire_schedule_at(bot, schedule, &repo, now, retry)
                    .await?;
                next = next.into_iter().chain(later).min();
            }
        }
        Ok(next)
    }

    /// Fires or anchors one schedule at `now`, returning when to look at it
    /// next, or `retry` when it could not be updated.
    #[expect(
        clippy::too_many_arguments,
        reason = "one schedule pass carries its pinned repository alongside the bot, timing, and retry"
    )]
    async fn fire_schedule_at(
        &self,
        bot: &BotHandle,
        schedule: &Schedule,
        repo: &RepoSchedules,
        now: Timestamp,
        retry: Timestamp,
    ) -> Result<Option<Timestamp>, Error> {
        let name = &schedule.file.name;
        if let Timing::Invalid { error } = &schedule.timing {
            tracing::warn!(
                %bot,
                schedule = name,
                source = schedule.source.as_str(),
                %error,
                "skipping invalid bot schedule"
            );
            return Ok(None);
        }
        let since = if let Some(since) = self.last_firing(bot, schedule.source, name).await? {
            since
        } else {
            if let Err(error) = self.anchor_schedule(bot, schedule.source, name, now).await {
                tracing::warn!(%error, %bot, schedule = name, "anchoring a new schedule");
                return Ok(Some(retry));
            }
            now
        };
        let Some(occurrences) = schedule.timing.after(since) else {
            return Ok(None);
        };
        let acted = match occurrences.due(now) {
            Due::Fire(due) => self.fire_schedule(bot, schedule, repo, due).await,
            Due::Stale => self.anchor_schedule(bot, schedule.source, name, now).await,
            Due::Nothing => Ok(()),
        };
        match acted {
            Ok(()) => Ok(occurrences.next(now)),
            Err(error) => {
                tracing::warn!(%error, %bot, schedule = name, "firing a schedule");
                Ok(Some(retry))
            }
        }
    }

    /// The latest firing or anchor of `(bot, source, name)`.
    async fn last_firing(
        &self,
        bot: &BotHandle,
        source: ScheduleSource,
        name: &str,
    ) -> Result<Option<Timestamp>, Error> {
        let bot = bot.to_string();
        let source = source.as_str();
        let name = name.to_owned();
        let last = self
            .db
            .read(async move |db| {
                Ok(sqlx::query_scalar!(
                    "SELECT max(scheduled) AS \"scheduled: i64\" FROM schedule_firings
                     WHERE bot = ?1 AND source = ?2 AND name = ?3",
                    bot,
                    source,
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

    /// Durably anchors `(bot, source, name)` at `at`, without a run.
    async fn anchor_schedule(
        &self,
        bot: &BotHandle,
        source: ScheduleSource,
        name: &str,
        at: Timestamp,
    ) -> Result<(), Error> {
        let bot = bot.to_string();
        let source = source.as_str();
        let name = name.to_owned();
        let scheduled = at.as_millisecond();
        self.db
            .write(move |mut tx| async move {
                sqlx::query!(
                    "INSERT INTO schedule_firings (bot, source, name, scheduled, kind, run)
                     VALUES (?1, ?2, ?3, ?4, 'anchored', NULL)
                     ON CONFLICT (bot, source, name, scheduled) DO NOTHING",
                    bot,
                    source,
                    name,
                    scheduled
                )
                .execute(&mut *tx)
                .await?;
                tx.commit(())
            })
            .await
    }

    /// Records `schedule`'s occurrence `due` and queues its run in the bot's
    /// home or an isolated schedule thread, unless it already fired.
    #[expect(
        clippy::too_many_lines,
        reason = "one transaction records the firing and creates either the home run or the isolated thread and its run"
    )]
    async fn fire_schedule(
        &self,
        bot: &BotHandle,
        schedule: &Schedule,
        repo: &RepoSchedules,
        due: Timestamp,
    ) -> Result<(), Error> {
        let home = self.bot_home(bot.clone()).await?;
        let prompt = self.schedule_prompt(bot, schedule, repo, due).await?;
        let isolated = if schedule.target == ScheduleTarget::Isolated {
            let runner = self.bot_runner(bot)?;
            let thread = ThreadId::new();
            let path = self.bots.schedule_path(bot, thread);
            tokio::fs::create_dir_all(&path).await?;
            Some(IsolatedRun {
                runner,
                thread,
                path,
            })
        } else {
            None
        };
        let cleanup = isolated.as_ref().map(|run| run.path.clone());
        let source = schedule.source;
        let target = schedule.target;
        let name = schedule.file.name.clone();
        let scheduled = due.as_millisecond();
        let bot_text = bot.to_string();
        let written = self
            .db
            .write(move |mut tx| async move {
                let fired = sqlx::query_scalar!(
                    "SELECT 1 AS \"fired: i64\" FROM schedule_firings
                     WHERE bot = ?1 AND source = ?2 AND name = ?3 AND scheduled = ?4",
                    bot_text,
                    source.as_str(),
                    name,
                    scheduled
                )
                .fetch_optional(&mut *tx)
                .await?;
                if fired.is_some() {
                    return tx.commit(false);
                }
                let run = match target {
                    ScheduleTarget::Home => runs::enqueue_schedule(&mut tx, home, &prompt).await?,
                    ScheduleTarget::Isolated => {
                        let isolated = isolated
                            .as_ref()
                            .ok_or_else(|| Error::corrupt("an isolated schedule has no runner"))?;
                        let title = format!("Schedule: {name}");
                        let checkout = threads::Checkout {
                            cwd: isolated.path.display().to_string(),
                            worktree: None,
                        };
                        threads::create_thread_record(
                            &mut tx,
                            &isolated.runner.isolated_thread(
                                isolated.thread,
                                &checkout,
                                home,
                                &title,
                            ),
                        )
                        .await?;
                        runs::enqueue_schedule(&mut tx, isolated.thread, &prompt).await?
                    }
                };
                sqlx::query!(
                    "INSERT INTO schedule_firings (bot, source, name, scheduled, kind, run)
                     VALUES (?1, ?2, ?3, ?4, 'fired', ?5)",
                    bot_text,
                    source.as_str(),
                    name,
                    scheduled,
                    run.stored()
                )
                .execute(&mut *tx)
                .await?;
                tx.commit(true)
            })
            .await;
        let keep = matches!(written, Ok(true));
        if !keep
            && let Some(path) = &cleanup
            && let Err(error) = tokio::fs::remove_dir_all(path).await
        {
            tracing::debug!(%error, path = %path.display(), "removing an isolated schedule directory");
        }
        written.map(|_created| ())
    }

    /// The prompt a schedule's run receives, with its skill at the pass's
    /// pinned `HEAD` when it names one.
    async fn schedule_prompt(
        &self,
        bot: &BotHandle,
        schedule: &Schedule,
        repo: &RepoSchedules,
        due: Timestamp,
    ) -> Result<Prompt, Error> {
        let mut text = String::new();
        if schedule.target == ScheduleTarget::Isolated {
            write!(
                text,
                "You are running an isolated schedule for the bot @{bot}. This thread is separate \
                 from the bot's home thread and has its own working directory outside the bot's \
                 repository; changes you make there are not committed to the bot's \
                 repository.\n\n"
            )
            .map_err(Error::corrupt)?;
        }
        write!(
            text,
            "Your schedule {} is due ({due}):\n\n{}",
            schedule.file.name,
            schedule.file.prompt.trim()
        )
        .map_err(Error::corrupt)?;
        if let Some(skill) = &schedule.skill {
            let path = skill.path();
            text.push_str("\n\n");
            match repo.skill(skill).await? {
                Some(bytes) => {
                    write!(
                        text,
                        "## Skill: {}\n\n{}",
                        skill.as_str(),
                        String::from_utf8_lossy(&bytes).trim()
                    )
                    .map_err(Error::corrupt)?;
                }
                None => {
                    write!(
                        text,
                        "(Your skill `{}` is missing: {path} was not found at HEAD.)",
                        skill.as_str()
                    )
                    .map_err(Error::corrupt)?;
                }
            }
        }
        Ok(Prompt::new(text))
    }
}
