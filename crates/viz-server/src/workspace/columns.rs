//! Typed encodings of protocol values into flat SQLite columns, shared by the
//! tables that store them.

use viz_protocol::{
    ContextUsage, OptionValue, Placement, TurnTokens, TurnUsage, UsageCost, WorktreeTarget,
};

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

/// A launch placement as columns: `placement` names how the child is
/// admitted and whether `project` applies, and the worktree target's mode
/// names which of its fields apply.
#[derive(Default)]
pub(super) struct PlacementColumns {
    pub(super) placement: Option<String>,
    pub(super) project: Option<String>,
    pub(super) worktree: Option<String>,
    pub(super) worktree_base: Option<String>,
    pub(super) worktree_branch: Option<String>,
    pub(super) worktree_path: Option<String>,
    pub(super) harness: Option<String>,
    pub(super) model: Option<String>,
    pub(super) thinking: Option<String>,
}

/// The launch choices a `delegated_runs` row kept while pending.
pub(super) struct PlacementFields {
    pub(super) placement: Placement,
    pub(super) worktree: Option<WorktreeTarget>,
    pub(super) harness: Option<String>,
    pub(super) model: Option<String>,
    pub(super) thinking: Option<String>,
}

impl PlacementColumns {
    pub(super) fn of(
        placement: &Placement,
        worktree: Option<&WorktreeTarget>,
        harness: Option<&str>,
        model: Option<&str>,
        thinking: Option<&str>,
    ) -> Self {
        let (kind, project) = match placement {
            Placement::Existing(project) => ("existing", Some(project.clone())),
            Placement::Register(project) => ("register", Some(project.clone())),
            Placement::Unattached => ("unattached", None),
        };
        let mut columns = Self {
            placement: Some(kind.to_owned()),
            project,
            harness: harness.map(str::to_owned),
            model: model.map(str::to_owned),
            thinking: thinking.map(str::to_owned),
            ..Self::default()
        };
        match worktree {
            None => {}
            Some(WorktreeTarget::Local) => columns.worktree = Some("local".to_owned()),
            Some(WorktreeTarget::New { base, branch }) => {
                columns.worktree = Some("new".to_owned());
                columns.worktree_base.clone_from(base);
                columns.worktree_branch.clone_from(branch);
            }
            Some(WorktreeTarget::Existing { path }) => {
                columns.worktree = Some("existing".to_owned());
                columns.worktree_path = Some(path.clone());
            }
        }
        columns
    }

    pub(super) fn into_placement(self) -> Result<PlacementFields, Error> {
        let worktree = match (self.worktree.as_deref(), self.worktree_path) {
            (None, None) => None,
            (Some("local"), None) => Some(WorktreeTarget::Local),
            (Some("new"), None) => Some(WorktreeTarget::New {
                base: self.worktree_base,
                branch: self.worktree_branch,
            }),
            (Some("existing"), Some(path)) => Some(WorktreeTarget::Existing { path }),
            _ => return Err(Error::corrupt("a stored worktree target is malformed")),
        };
        let placement = match (self.placement.as_deref(), self.project) {
            (Some("existing"), Some(project)) => Placement::Existing(project),
            (Some("register"), Some(project)) => Placement::Register(project),
            (Some("unattached"), None) => Placement::Unattached,
            _ => return Err(Error::corrupt("a stored placement is malformed")),
        };
        Ok(PlacementFields {
            placement,
            worktree,
            harness: self.harness,
            model: self.model,
            thinking: self.thinking,
        })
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
