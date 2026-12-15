//! What a bot's home session is told of the bot: its soul, its owner's
//! profile, its memory and the index of its skills.
//!
//! A segment's first run sends all of it. Each later run compares the bot's
//! revision, and the shared profile's digest, with what the last run the
//! harness took was sent, and sends again only the parts that changed,
//! saying so for a part that was removed. Then come the owner's reactions
//! it has not been told of, and the reference of the message the run
//! brings. The text a run sends is kept with it, so a retry sends the same
//! bytes.

use sqlx::SqliteConnection;
use tokio_util::sync::CancellationToken;
use viz_git::Repository;
use viz_protocol::{BlobDigest, BotHandle, EntryId, MessageRef, RunId};

use super::{
    super::{
        StoredId as _, Workspace,
        runs::{self, Origin},
    },
    reactions,
};
use crate::error::Error;

/// The most of one part a run sends; a longer part is cut, and the bot told
/// to read the rest from its file.
const PART_BYTES: usize = 16 * 1024;

/// What a home run owes its session of the bot, before it is sent.
pub(in crate::workspace) enum Owed {
    /// The run's thread is no bot's home.
    Nothing,
    /// Chosen when the run was first sent: the same text goes again.
    Chosen(Option<String>),
    /// Not chosen yet: the bot, and what its segment's session last took.
    Unchosen { bot: BotHandle, seen: Option<Seen> },
}

/// The bot as a run the harness took was told of it.
pub(in crate::workspace) struct Seen {
    revision: String,
    profile: String,
}

impl Owed {
    /// What `run` owes, as its segment stands.
    pub(in crate::workspace) async fn of(
        db: &mut SqliteConnection,
        run: RunId,
    ) -> Result<Self, Error> {
        let run_key = run.stored();
        let row = sqlx::query!(
            "SELECT t.bot, c.run IS NOT NULL AS \"chosen!: bool\", c.context
             FROM runs r JOIN threads t ON t.id = r.thread
             LEFT JOIN run_bot_context c ON c.run = r.id
             WHERE r.id = ?1",
            run_key
        )
        .fetch_one(&mut *db)
        .await?;
        if row.chosen {
            return Ok(Self::Chosen(row.context));
        }
        let Some(bot) = row.bot else {
            return Ok(Self::Nothing);
        };
        let seen = sqlx::query_as!(
            Seen,
            "SELECT c.revision, c.profile FROM runs_taken taken
             JOIN run_bot_context c ON c.run = taken.id
             WHERE taken.segment = (SELECT segment FROM runs WHERE id = ?1)
               AND taken.id <> ?1
             ORDER BY taken.seq DESC LIMIT 1",
            run_key
        )
        .fetch_optional(&mut *db)
        .await?;
        Ok(Self::Unchosen {
            bot: bot.parse().map_err(Error::corrupt)?,
            seen,
        })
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

    /// Its parts from its files.
    fn parts(&self) -> [Part<'_>; 3] {
        [
            Part::new("SOUL.md", self.soul.as_deref()),
            Part::new("MEMORY.md", self.memory.as_deref()),
            Part::new("Skills", self.skills.as_deref()),
        ]
    }

    /// Everything, for a session that has seen nothing of the bot.
    fn introduce(&self, bot: &BotHandle, profile: &Profile) -> String {
        let [soul, memory, skills] = self.parts();
        let mut sections = vec![format!(
            "You are the bot @{bot}. Your working directory is your own Git repository: edit \
             its files to change your soul, memory and skills, and viz commits them after each \
             run."
        )];
        sections.extend(
            [soul, profile.part(), memory, skills]
                .iter()
                .filter(|part| part.text.is_some())
                .map(Part::render),
        );
        sections.join("\n\n")
    }

    /// What changed since `then`, with the profile when it changed too.
    fn changes_since(&self, then: &Self, profile: Option<&Profile>) -> Option<String> {
        let changed: Vec<_> = self
            .parts()
            .into_iter()
            .zip(then.parts())
            .filter(|(now, then)| now.text != then.text)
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

/// One part of a bot a session is told: its heading and text, or `None`
/// once removed.
struct Part<'a> {
    heading: &'static str,
    text: Option<&'a str>,
}

impl<'a> Part<'a> {
    const fn new(heading: &'static str, text: Option<&'a str>) -> Self {
        Self { heading, text }
    }

    /// The part under its heading, cut to [`PART_BYTES`].
    fn render(&self) -> String {
        let heading = self.heading;
        let Some(text) = self.text.map(str::trim) else {
            return format!("## {heading}\n\n(removed)");
        };
        if text.len() <= PART_BYTES {
            return format!("## {heading}\n\n{text}");
        }
        let mut end = PART_BYTES;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        format!(
            "## {heading}\n\n{}\n\n(cut short; read the file for the rest)",
            &text[..end]
        )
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
        Part::new("Base instructions and owner profile", self.text.as_deref())
    }
}

impl Workspace {
    /// The text `run` of `bot`'s home sends ahead of its prompt, chosen now
    /// and kept with the run: everything when its session has seen nothing
    /// of the bot, else what changed since.
    pub(in crate::workspace) async fn choose_bot_context(
        &self,
        run: RunId,
        prompt: EntryId,
        bot: BotHandle,
        seen: Option<Seen>,
    ) -> Result<Option<String>, Error> {
        let cancel = CancellationToken::new();
        let revision = self.bots.head(bot.clone()).await?;
        let repository = Repository::discover(&self.bots.path(&bot), &cancel).await?;
        let now = Capsule::at(&repository, &revision, &cancel).await?;
        let profile = Profile::read(&self.bots, &bot).await?;
        let files = match &seen {
            None => Some(now.introduce(&bot, &profile)),
            Some(seen) => {
                let then = Capsule::at(&repository, &seen.revision, &cancel).await?;
                now.changes_since(&then, (profile.digest != seen.profile).then_some(&profile))
            }
        };
        self.db
            .write(async move |tx| {
                let reactions = reactions::tell(tx, run).await?;
                let message = introduce_message(tx, run, prompt).await?;
                let context = [files, reactions, message]
                    .into_iter()
                    .flatten()
                    .reduce(|before, part| format!("{before}\n\n{part}"));
                let run_key = run.stored();
                sqlx::query!(
                    "INSERT INTO run_bot_context (run, revision, profile, context)
                     VALUES (?1, ?2, ?3, ?4)",
                    run_key,
                    revision,
                    profile.digest,
                    context
                )
                .execute(&mut **tx)
                .await?;
                Ok(context)
            })
            .await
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
        Origin::Resume | Origin::Unprompted | Origin::Configure | Origin::Switch | Origin::Open => {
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
