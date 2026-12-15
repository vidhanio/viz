//! Typed encodings of protocol values into SQLite columns and JSON payloads,
//! shared by the tables that store them.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use sqlx::SqliteConnection;
use viz_protocol::{
    AttachmentCapabilities, ConfigOption, ContextUsage, DraftId, Prompt, RunId, SetupFailure,
    SetupFailureReason, SlashCommand, ThreadId, TurnTokens, TurnUsage, UsageCost,
};

use super::{StoredId, db::Tx};
use crate::{
    acp::{Desired, Selection},
    error::Error,
};

/// The ACP session's last reported state, stored in `segments.observed_json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct ObservedSession {
    pub(super) options: Vec<ConfigOption>,
    pub(super) commands: Vec<SlashCommand>,
    pub(super) attachments: AttachmentCapabilities,
    pub(super) can_fork: bool,
    pub(super) title: Option<String>,
    pub(super) usage: Option<ContextUsage>,
}

impl ObservedSession {
    /// Reads the observed session of `thread`'s open segment.
    pub(super) async fn load(db: &mut SqliteConnection, thread: ThreadId) -> Result<Self, Error> {
        let thread_key = thread.stored();
        let json = sqlx::query_scalar!(
            "SELECT observed_json FROM segments WHERE thread = ?1 AND closed_at IS NULL",
            thread_key,
        )
        .fetch_one(&mut *db)
        .await?;
        Self::decode(&json)
    }

    /// Writes this observed session to `thread`'s open segment, which its
    /// state shows.
    pub(super) async fn save(&self, tx: &mut Tx, thread: ThreadId) -> Result<(), Error> {
        let json = self.encode()?;
        let thread_key = thread.stored();
        let changed = sqlx::query!(
            "UPDATE segments SET observed_json = ?2
             WHERE thread = ?1 AND closed_at IS NULL AND observed_json IS NOT ?2",
            thread_key,
            json,
        )
        .execute(&mut **tx)
        .await?
        .rows_affected();
        if changed != 0 {
            tx.dirty.thread_state(thread);
        }
        Ok(())
    }

    fn encode(&self) -> Result<String, Error> {
        serde_json::to_string(self).map_err(Error::from)
    }

    pub(super) fn decode(json: &str) -> Result<Self, Error> {
        serde_json::from_str(json).map_err(|error| {
            Error::corrupt(format_args!(
                "a segment's observed session is malformed: {error}"
            ))
        })
    }
}

/// A thread's desired session state, stored in `threads.desired_json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct DesiredSession {
    pub(super) options: Desired,
    pub(super) selection: Option<Selection>,
}

impl DesiredSession {
    /// Desired options and launch selection, with an empty selection held as
    /// none.
    pub(super) fn new(options: Desired, selection: Option<Selection>) -> Self {
        Self { options, selection }.normalized()
    }

    /// Writes this desired session to `thread`'s row, which its state
    /// shows as the options it asks for.
    pub(super) async fn save(&self, tx: &mut Tx, thread: ThreadId) -> Result<(), Error> {
        let json = self.encode()?;
        let thread_key = thread.stored();
        let changed = sqlx::query!(
            "UPDATE threads SET desired_json = ?2 WHERE id = ?1 AND desired_json IS NOT ?2",
            thread_key,
            json,
        )
        .execute(&mut **tx)
        .await?
        .rows_affected();
        if changed != 0 {
            tx.dirty.thread_state(thread);
        }
        Ok(())
    }

    fn encode(&self) -> Result<String, Error> {
        serde_json::to_string(self).map_err(Error::from)
    }

    pub(super) fn decode(json: &str) -> Result<Self, Error> {
        let desired: Self = serde_json::from_str(json).map_err(|error| {
            Error::corrupt(format_args!(
                "a thread's desired session is malformed: {error}"
            ))
        })?;
        Ok(desired.normalized())
    }

    fn normalized(mut self) -> Self {
        if self
            .selection
            .as_ref()
            .is_some_and(|selection| selection.model.is_none() && selection.thinking.is_none())
        {
            self.selection = None;
        }
        self
    }
}

/// A setup failure as its two `threads` columns hold it.
pub(super) struct SetupFailureColumns {
    pub(super) reason: Option<String>,
    pub(super) detail: Option<String>,
}

impl SetupFailureColumns {
    /// The columns of `failure`.
    pub(super) fn of(failure: &SetupFailure) -> Self {
        let reason = match failure.reason {
            SetupFailureReason::Spawn => "spawn",
            SetupFailureReason::Timeout => "timeout",
            SetupFailureReason::Unsupported => "unsupported",
            SetupFailureReason::InvalidOption => "invalid_option",
            SetupFailureReason::Auth => "auth",
            SetupFailureReason::Unknown => "unknown",
        };
        Self {
            reason: Some(reason.to_owned()),
            detail: Some(failure.detail.clone()),
        }
    }

    /// The failure the columns hold, when any.
    pub(super) fn into_failure(self) -> Result<Option<SetupFailure>, Error> {
        let (reason, detail) = match (self.reason, self.detail) {
            (None, None) => return Ok(None),
            (Some(reason), Some(detail)) => (reason, detail),
            _ => return Err(Error::corrupt("a setup failure lacks its reason or detail")),
        };
        let reason = match reason.as_str() {
            "spawn" => SetupFailureReason::Spawn,
            "timeout" => SetupFailureReason::Timeout,
            "unsupported" => SetupFailureReason::Unsupported,
            "invalid_option" => SetupFailureReason::InvalidOption,
            "auth" => SetupFailureReason::Auth,
            "unknown" => SetupFailureReason::Unknown,
            other => {
                return Err(Error::corrupt(format_args!(
                    "unknown setup failure reason {other}"
                )));
            }
        };
        Ok(Some(SetupFailure { reason, detail }))
    }
}

/// A prompt prepared for its row's `prompt_json` column, owning the
/// validated encoding and the attachment digests its owner pins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct StoredPrompt {
    json: String,
    attachments: BTreeSet<String>,
}

impl StoredPrompt {
    /// Encodes `prompt` and records the attachments it references.
    pub(super) fn of(prompt: &Prompt) -> Result<Self, Error> {
        let json = serde_json::to_string(prompt).map_err(Error::from)?;
        let attachments = prompt
            .attachments()
            .map(|attachment| attachment.id.as_str().to_owned())
            .collect();
        Ok(Self { json, attachments })
    }

    /// Decodes a stored `prompt_json` column value.
    pub(super) fn decode(json: &str) -> Result<Prompt, Error> {
        serde_json::from_str(json)
            .map_err(|error| Error::corrupt(format_args!("a stored prompt is malformed: {error}")))
    }

    /// The JSON column value.
    pub(super) fn json(&self) -> &str {
        &self.json
    }

    /// Replaces the blobs `owner` references with this prompt's attachments.
    pub(super) async fn pin(
        &self,
        db: &mut SqliteConnection,
        owner: PromptOwner,
    ) -> Result<(), Error> {
        let kind = owner.kind();
        let id = owner.id();
        sqlx::query!(
            "DELETE FROM blob_refs WHERE owner_kind = ?1 AND owner_id = ?2",
            kind,
            id,
        )
        .execute(&mut *db)
        .await?;
        for digest in &self.attachments {
            sqlx::query!(
                "INSERT INTO blob_refs (owner_kind, owner_id, digest)
                 VALUES (?1, ?2, ?3)",
                kind,
                id,
                digest.as_str(),
            )
            .execute(&mut *db)
            .await?;
        }
        Ok(())
    }
}

/// The row whose `blob_refs` hold a stored prompt's attachments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PromptOwner {
    Run(RunId),
    Draft(DraftId),
}

impl PromptOwner {
    const fn kind(self) -> &'static str {
        match self {
            Self::Run(_) => "run_input",
            Self::Draft(_) => "draft",
        }
    }

    fn id(self) -> Vec<u8> {
        match self {
            Self::Run(run) => run.stored(),
            Self::Draft(draft) => draft.stored(),
        }
    }
}

/// A turn's usage as columns. A usage that reports nothing is stored as no
/// usage.
#[derive(Default)]
pub(super) struct UsageColumns {
    pub(super) context_used: Option<i64>,
    pub(super) context_size: Option<i64>,
    pub(super) cost_currency: Option<String>,
    pub(super) cost_amount: Option<f64>,
    pub(super) total_tokens: Option<i64>,
    pub(super) input_tokens: Option<i64>,
    pub(super) output_tokens: Option<i64>,
    pub(super) thought_tokens: Option<i64>,
    pub(super) cached_read_tokens: Option<i64>,
    pub(super) cached_write_tokens: Option<i64>,
}

impl UsageColumns {
    pub(super) fn of(usage: Option<&TurnUsage>) -> Result<Self, Error> {
        let Some(usage) = usage else {
            return Ok(Self::default());
        };
        let mut columns = Self::default();
        if let Some(context) = usage.context {
            columns.context_used = Some(integer(context.used)?);
            columns.context_size = Some(integer(context.size)?);
        }
        if let Some(cost) = &usage.cost {
            let amount = cost
                .amount
                .as_f64()
                .ok_or_else(|| Error::invalid("a usage cost is not a finite number"))?;
            columns.cost_currency = Some(cost.currency.clone());
            columns.cost_amount = Some(amount);
        }
        if let Some(tokens) = &usage.tokens {
            columns.total_tokens = Some(integer(tokens.total_tokens)?);
            columns.input_tokens = Some(integer(tokens.input_tokens)?);
            columns.output_tokens = Some(integer(tokens.output_tokens)?);
            columns.thought_tokens = tokens.thought_tokens.map(integer).transpose()?;
            columns.cached_read_tokens = tokens.cached_read_tokens.map(integer).transpose()?;
            columns.cached_write_tokens = tokens.cached_write_tokens.map(integer).transpose()?;
        }
        Ok(columns)
    }

    pub(super) fn into_usage(self) -> Result<Option<TurnUsage>, Error> {
        let context = match (self.context_used, self.context_size) {
            (None, None) => None,
            (Some(used), Some(size)) => Some(ContextUsage {
                used: count(used)?,
                size: count(size)?,
            }),
            _ => return Err(Error::corrupt("context usage lacks its size or use")),
        };
        let cost = match (self.cost_currency, self.cost_amount) {
            (None, None) => None,
            (Some(currency), Some(amount)) => Some(UsageCost {
                currency,
                amount: serde_json::Number::from_f64(amount)
                    .ok_or_else(|| Error::corrupt("a usage cost is not a finite number"))?
                    .into(),
            }),
            _ => return Err(Error::corrupt("a usage cost lacks its currency or amount")),
        };
        let tokens = match (self.total_tokens, self.input_tokens, self.output_tokens) {
            (None, None, None) => None,
            (Some(total), Some(input), Some(output)) => Some(TurnTokens {
                total_tokens: count(total)?,
                input_tokens: count(input)?,
                output_tokens: count(output)?,
                thought_tokens: self.thought_tokens.map(count).transpose()?,
                cached_read_tokens: self.cached_read_tokens.map(count).transpose()?,
                cached_write_tokens: self.cached_write_tokens.map(count).transpose()?,
            }),
            _ => return Err(Error::corrupt("token usage lacks a total")),
        };
        if context.is_none() && cost.is_none() && tokens.is_none() {
            return Ok(None);
        }
        Ok(Some(TurnUsage {
            context,
            cost,
            tokens,
        }))
    }
}

/// A count as a SQLite integer.
fn integer(count: u64) -> Result<i64, Error> {
    i64::try_from(count)
        .map_err(|error| Error::invalid(format!("{count} does not fit SQLite: {error}")))
}

/// A stored integer as a count.
fn count(value: i64) -> Result<u64, Error> {
    u64::try_from(value).map_err(Error::corrupt)
}
