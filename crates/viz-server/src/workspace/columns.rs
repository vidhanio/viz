//! Typed encodings of protocol values into flat SQLite columns, shared by the
//! tables that store them.

use std::collections::BTreeSet;

use sqlx::SqliteConnection;
use viz_protocol::{
    ContextUsage, DraftId, OptionValue, Prompt, RunId, TurnTokens, TurnUsage, UsageCost,
};

use super::StoredId;
use crate::error::Error;

/// An option value as two columns: a choice or a boolean, never both.
pub(super) struct OptionValueColumns {
    pub(super) select: Option<String>,
    pub(super) boolean: Option<bool>,
}

impl OptionValueColumns {
    pub(super) fn of(value: &OptionValue) -> Self {
        match value {
            OptionValue::Select(value) => Self {
                select: Some(value.clone()),
                boolean: None,
            },
            OptionValue::Boolean(value) => Self {
                select: None,
                boolean: Some(*value),
            },
        }
    }

    /// The value the two columns hold.
    pub(super) fn decode(
        select: Option<String>,
        boolean: Option<i64>,
    ) -> Result<OptionValue, Error> {
        match (select, boolean) {
            (Some(value), None) => Ok(OptionValue::Select(value)),
            (None, Some(value)) => Ok(OptionValue::Boolean(value != 0)),
            _ => Err(Error::corrupt(
                "an option value is not one choice or boolean",
            )),
        }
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
pub(super) fn integer(count: u64) -> Result<i64, Error> {
    i64::try_from(count)
        .map_err(|error| Error::invalid(format!("{count} does not fit SQLite: {error}")))
}

/// A stored integer as a count.
pub(super) fn count(value: i64) -> Result<u64, Error> {
    u64::try_from(value).map_err(Error::corrupt)
}
