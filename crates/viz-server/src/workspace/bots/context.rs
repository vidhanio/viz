//! What a bot's home session is told of the bot: its soul, its owner's
//! profile, its memory and the index of its skills.
//!
//! A segment's first run sends all of it. Each later run compares the bot's
//! revision, and the shared profile's digest, with what the last run the
//! harness took in the segment was told, and sends again only the parts
//! that changed, saying so for a part that was removed. Then come the
//! owner's reactions it has not been told of, and the reference of the
//! message the run brings. What a run tells is frozen in its delivery, so a
//! retry sends the same bytes.

use sqlx::SqliteConnection;
use tokio_util::sync::CancellationToken;
use viz_git::Repository;
use viz_protocol::{BlobDigest, BotHandle, EntryId, MessageRef, RunId, SegmentId, ThreadId};

use super::{
    super::{
        StoredId as _, Workspace,
        delivery::{Briefed, ToldReaction},
        runs::{self, Origin},
    },
    reactions,
};
use crate::error::Error;

/// The most of a general capsule part (the skills index or owner profile) a
/// run sends; a longer part is cut, and the bot told to read the rest from its
/// files.
const PART_BYTES: usize = 16 * 1024;

/// The hard UTF-8 byte cap on `SOUL.md` in a capsule.
const SOUL_BYTES: usize = 4 * 1024;

/// The default Unicode-scalar cap on `MEMORY.md` in a capsule.
pub(super) const DEFAULT_MEMORY_CHARS: usize = 2_200;

/// What a home run tells its session of the bot's files, read before the
/// transaction that binds the run and completes it.
#[derive(Debug)]
pub(in crate::workspace) struct Briefing {
    /// The files as it reads them.
    briefed: Briefed,
    /// The files' text: everything for a session that saw nothing of the
    /// bot, else what changed since, if anything did.
    files: Option<String>,
}

impl Briefing {
    /// The text `run`, whose prompt is entry `prompt`, tells of the bot: its
    /// files, then the owner's reactions it was not told of, then the message
    /// it brings. The reactions are returned as keys, marked told only when
    /// the message carrying them is actually delivered.
    pub(in crate::workspace) async fn render(
        self,
        db: &mut SqliteConnection,
        run: RunId,
        prompt: EntryId,
    ) -> Result<(Briefed, Option<String>, Vec<ToldReaction>), Error> {
        let (reactions, told_reactions) = reactions::read(db, run).await?;
        let message = introduce_message(db, run, prompt).await?;
        let told = [self.files, reactions, message]
            .into_iter()
            .flatten()
            .reduce(|before, part| format!("{before}\n\n{part}"));
        Ok((self.briefed, told, told_reactions))
    }
}

/// The parts of a bot a session is told, as of one revision.
struct Capsule {
    soul: Option<String>,
    memory: Option<String>,
    skills: Option<String>,
}

impl Capsule {
    /// The bot's parts at `revision`.
    async fn at(
        repository: &Repository,
        revision: &str,
        cancel: &CancellationToken,
    ) -> Result<Self, Error> {
        let file = async |path: &str| -> Result<Option<String>, Error> {
            Ok(repository
                .read_at(revision, path, cancel)
                .await?
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned()))
        };
        let mut skills = Vec::new();
        for name in repository.list_at(revision, "skills", cancel).await? {
            if let Some(skill) = file(&format!("skills/{name}/SKILL.md")).await? {
                skills.push(format!("- {name}: {}", summary(&skill)));
            }
        }
        Ok(Self {
            soul: file("SOUL.md").await?,
            memory: file("MEMORY.md").await?,
            skills: (!skills.is_empty()).then(|| {
                format!(
                    "Read skills/<name>/SKILL.md before using one.\n{}",
                    skills.join("\n")
                )
            }),
        })
    }

    /// Its parts from its files, rendered under `memory_chars`.
    fn parts(&self, memory_chars: usize) -> [Part<'_>; 3] {
        [
            Part::new(
                "SOUL.md",
                self.soul.as_deref(),
                Budget::Bytes {
                    max: SOUL_BYTES,
                    notice: "SOUL.md exceeds its 4 KiB budget; read SOUL.md for the rest",
                },
            ),
            Part::new(
                "MEMORY.md",
                self.memory.as_deref(),
                Budget::Memory {
                    chars: memory_chars,
                },
            ),
            Part::new(
                "Skills",
                self.skills.as_deref(),
                Budget::Bytes {
                    max: PART_BYTES,
                    notice: "cut short; read the files for the rest",
                },
            ),
        ]
    }

    /// Everything, for a session that has seen nothing of the bot.
    fn introduce(&self, bot: &BotHandle, profile: &Profile, memory_chars: usize) -> String {
        let [soul, memory, skills] = self.parts(memory_chars);
        let mut sections = vec![format!(
            "You are the bot @{bot}. Your working directory is your own Git repository: edit \
             its files to change your soul, memory and skills, and viz commits them after each \
             run. Keep durable facts in MEMORY.md within its budget and daily notes in \
             memory/YYYY-MM-DD.md. Reply NO_REPLY when no outbound message is needed."
        )];
        sections.extend(
            [soul, profile.part(), memory, skills]
                .iter()
                .filter(|part| part.text.is_some())
                .map(Part::render),
        );
        sections.join("\n\n")
    }

    /// What changed since `then`, with the profile when it changed too. Parts
    /// compare their rendered projections under the delivered
    /// `then_memory_chars` and current `memory_chars`, so a budget change
    /// re-renders `MEMORY.md`.
    fn changes_since(
        &self,
        then: &Self,
        then_memory_chars: usize,
        profile: Option<&Profile>,
        memory_chars: usize,
    ) -> Option<String> {
        let changed: Vec<_> = self
            .parts(memory_chars)
            .into_iter()
            .zip(then.parts(then_memory_chars))
            .filter(|(now, then)| now.render() != then.render())
            .map(|(now, _)| now)
            .chain(profile.map(Profile::part))
            .collect();
        if changed.is_empty() {
            return None;
        }
        let mut sections = vec!["Your files changed since you last read them.".to_owned()];
        sections.extend(changed.iter().map(Part::render));
        Some(sections.join("\n\n"))
    }
}

/// One part of a bot a session is told: its heading, text, and budget.
#[derive(Debug, Clone, Copy)]
struct Part<'a> {
    heading: &'static str,
    text: Option<&'a str>,
    budget: Budget,
}

/// How much of one part a run shows.
#[derive(Debug, Clone, Copy)]
enum Budget {
    /// A UTF-8 byte cap, cut at a character boundary with `notice` after it.
    Bytes { max: usize, notice: &'static str },
    /// A Unicode-scalar cap on `MEMORY.md`, with its Hermes usage header and
    /// an over-budget note.
    Memory { chars: usize },
}

impl<'a> Part<'a> {
    const fn new(heading: &'static str, text: Option<&'a str>, budget: Budget) -> Self {
        Self {
            heading,
            text,
            budget,
        }
    }

    /// The part under its heading, within its budget.
    fn render(&self) -> String {
        let heading = self.heading;
        let Some(raw) = self.text else {
            return format!("## {heading}\n\n(removed)");
        };
        let text = raw.trim();
        match self.budget {
            Budget::Bytes { max, notice } => {
                if text.len() <= max {
                    return format!("## {heading}\n\n{text}");
                }
                let end = Self::cut_bytes(text, max);
                format!("## {heading}\n\n{}\n\n({notice})", &text[..end])
            }
            Budget::Memory { chars } => {
                let usage = MemoryUsage::new(text.chars().count(), chars);
                let header = usage.header();
                if usage.count <= chars {
                    return format!("## {heading}\n\n{header}\n\n{text}");
                }
                let body: String = text.chars().take(chars).collect();
                format!(
                    "## {heading}\n\n{header}\n\n{body}\n\n(cut short: MEMORY.md is over \
                     its {chars}-char budget; prune MEMORY.md and move daily logs to \
                     memory/YYYY-MM-DD.md)"
                )
            }
        }
    }

    /// The largest character boundary of `text` at or below `max`.
    fn cut_bytes(text: &str, max: usize) -> usize {
        let mut end = max.min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        end
    }
}

/// `MEMORY.md`'s usage against its character cap, as the capsule header shows
/// it.
#[derive(Debug, Clone, Copy)]
struct MemoryUsage {
    count: usize,
    cap: usize,
}

impl MemoryUsage {
    const fn new(count: usize, cap: usize) -> Self {
        Self { count, cap }
    }

    /// Whole percent of the cap used, rounded down.
    const fn percent(self) -> usize {
        match self.count.saturating_mul(100).checked_div(self.cap) {
            Some(percent) => percent,
            None => 0,
        }
    }

    /// The Hermes-style header, such as `[MEMORY 61% — 1,342/2,200 chars]`.
    fn header(self) -> String {
        format!(
            "[MEMORY {}% — {}/{} chars]",
            self.percent(),
            Self::separated(self.count),
            Self::separated(self.cap)
        )
    }

    /// `value` in decimal with thousands separators.
    fn separated(value: usize) -> String {
        let digits = value.to_string();
        let mut separated = String::with_capacity(digits.len() + digits.len() / 3);
        for (index, digit) in digits.chars().enumerate() {
            if index > 0 && (digits.len() - index).is_multiple_of(3) {
                separated.push(',');
            }
            separated.push(digit);
        }
        separated
    }
}

/// The owner’s base instructions and shared profile for this run.
struct Profile {
    text: Option<String>,
    digest: String,
}

impl Profile {
    async fn read(bots: &super::Bots, bot: &BotHandle) -> Result<Self, Error> {
        let root = bots.root.clone();
        let owner = tokio::task::spawn_blocking(move || root.profile())
            .await
            .map_err(Error::worker("reading USER.md"))??;
        let instructions = bots
            .declarations
            .settings
            .get(bot)
            .and_then(|settings| settings.instructions.as_deref());
        let text = match (instructions, owner) {
            (Some(base), Some(owner)) => Some(format!(
                "{base}\n\n## USER.md, your owner's profile\n\n{owner}"
            )),
            (Some(base), None) => Some(base.to_owned()),
            (None, owner) => owner,
        };
        Ok(Self {
            digest: BlobDigest::of_bytes(text.as_deref().unwrap_or_default().as_bytes())
                .to_string(),
            text,
        })
    }

    fn part(&self) -> Part<'_> {
        Part::new(
            "Base instructions and owner profile",
            self.text.as_deref(),
            Budget::Bytes {
                max: PART_BYTES,
                notice: "cut short; read the files for the rest",
            },
        )
    }
}

impl Workspace {
    /// What a run of `thread` going to `segment` tells of the bot when the
    /// thread is a bot's home: everything when the segment's session has
    /// seen nothing of the bot, else what changed since the last run the
    /// harness took there.
    #[expect(
        clippy::too_many_lines,
        reason = "reading the bot, its last delivered briefing, and its file delta forms one delta step"
    )]
    pub(in crate::workspace) async fn brief_bot(
        &self,
        thread: ThreadId,
        segment: SegmentId,
    ) -> Result<Option<Briefing>, Error> {
        let thread_key = thread.stored();
        let segment_key = segment.stored();
        let (bot, seen) = self
            .db
            .read(async move |db| {
                let bot = sqlx::query_scalar!("SELECT bot FROM threads WHERE id = ?1", thread_key)
                    .fetch_one(&mut *db)
                    .await?;
                let rows = sqlx::query!(
                    "SELECT r.delivered_message AS delivered,
                        json_extract(r.delivery, '$.message.bot') AS \"message_bot?: String\",
                        json_extract(r.delivery, '$.replay.bot') AS \"replay_bot?: String\"
                     FROM runs_taken taken JOIN runs r ON r.id = taken.id
                     WHERE taken.segment = ?1 AND r.delivery IS NOT NULL
                       AND r.delivered_message IS NOT NULL
                       AND (json_extract(r.delivery, '$.message.bot') IS NOT NULL
                            OR json_extract(r.delivery, '$.replay.bot') IS NOT NULL)
                     ORDER BY taken.seq DESC",
                    segment_key
                )
                .fetch_all(&mut *db)
                .await?;
                let mut seen = None;
                for row in rows {
                    seen = Briefed::delivered(
                        row.delivered.as_deref(),
                        row.message_bot.as_deref(),
                        row.replay_bot.as_deref(),
                    )?;
                    if seen.is_some() {
                        break;
                    }
                }
                Ok((bot, seen))
            })
            .await?;
        let Some(bot) = bot else {
            return Ok(None);
        };
        let bot: BotHandle = bot.parse().map_err(Error::corrupt)?;
        let memory_chars = self.bots.declared(&bot)?.memory_chars;
        let cancel = CancellationToken::new();
        let revision = self.bots.head(bot.clone()).await?;
        let repository = Repository::discover(&self.bots.path(&bot), &cancel).await?;
        let now = Capsule::at(&repository, &revision, &cancel).await?;
        let profile = Profile::read(&self.bots, &bot).await?;
        let files = match &seen {
            None => Some(now.introduce(&bot, &profile, memory_chars)),
            Some(seen) => {
                let then = Capsule::at(&repository, &seen.revision, &cancel).await?;
                now.changes_since(
                    &then,
                    seen.memory_chars,
                    (profile.digest != seen.profile).then_some(&profile),
                    memory_chars,
                )
            }
        };
        Ok(Some(Briefing {
            briefed: Briefed {
                revision,
                profile: profile.digest,
                memory_chars,
            },
            files,
        }))
    }
}

/// How `run`'s message is introduced: its reference, by which the bot's
/// tools name it, and where it came from. A run continuing earlier work
/// brings no message.
async fn introduce_message(
    db: &mut SqliteConnection,
    run: RunId,
    prompt: EntryId,
) -> Result<Option<String>, Error> {
    let source = match runs::origin(db, run).await? {
        Origin::Prompt => "from your owner in viz",
        Origin::Message => "from your owner on Discord",
        Origin::Reminder => "a reminder you set",
        Origin::Schedule => "from one of your schedules",
        Origin::Flush => "a request to save your memory before compaction",
        Origin::Resume
        | Origin::Unprompted
        | Origin::Configure
        | Origin::Switch
        | Origin::Open
        | Origin::Repo
        | Origin::Compact => {
            return Ok(None);
        }
    };
    let prompt_key = prompt.stored();
    let seq = sqlx::query_scalar!("SELECT seq FROM entries WHERE id = ?1", prompt_key)
        .fetch_one(&mut *db)
        .await?;
    Ok(Some(format!(
        "The message below is {}, {source}.",
        MessageRef::new(u64::try_from(seq).map_err(Error::corrupt)?)
    )))
}

/// A skill's one-line summary: its front matter's `description`, else its
/// first line of prose.
fn summary(skill: &str) -> &str {
    let described = skill
        .lines()
        .find_map(|line| line.strip_prefix("description:"))
        .map(|text| text.trim().trim_matches('"'));
    described
        .or_else(|| {
            skill
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty() && *line != "---" && !line.starts_with('#'))
        })
        .unwrap_or_default()
}
