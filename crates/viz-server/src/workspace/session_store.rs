//! A thread's saved harness session: its current segment's binding and
//! report, the launch selection on `threads`, and child tables
//! for its options, commands, desired values, and pending configuration
//! batches.

use std::collections::HashMap;

use sqlx::SqliteConnection;
use uuid::Uuid;
use viz_protocol::{
    ConfigOption, ContextUsage, DependentChoice, DependentOption, OptionChange, OptionChoice,
    OptionControl, OptionValue, RunId, SetupFailure, SetupFailureReason, SlashCommand, StopReason,
    SubagentInfo, SubagentState, ThreadId, WorkItem,
};

use super::{
    StoredId,
    columns::{OptionValueColumns, count, integer},
    threads::{Configuration, SavedSession},
};
use crate::{
    acp::{Desired, Selection},
    error::Error,
};

/// The session columns of a `threads` row and its current segment.
#[derive(Debug)]
pub(super) struct SessionColumns {
    pub(super) session_id: Option<String>,
    pub(super) images: i64,
    pub(super) audio: i64,
    pub(super) can_fork: i64,
    pub(super) title: Option<String>,
    pub(super) context_used: Option<i64>,
    pub(super) context_size: Option<i64>,
    pub(super) selection_model: Option<String>,
    pub(super) selection_thinking: Option<String>,
}

impl SessionColumns {
    fn usage(&self) -> Result<Option<ContextUsage>, Error> {
        match (self.context_used, self.context_size) {
            (None, None) => Ok(None),
            (Some(used), Some(size)) => Ok(Some(ContextUsage {
                used: count(used)?,
                size: count(size)?,
            })),
            _ => Err(Error::corrupt("context usage lacks its size or use")),
        }
    }
}

/// Reads the session of `thread`, whose own row holds `columns`.
pub(super) async fn load(
    db: &mut SqliteConnection,
    thread: ThreadId,
    columns: SessionColumns,
) -> Result<SavedSession, Error> {
    Ok(SavedSession {
        usage: columns.usage()?,
        options: options(db, thread).await?,
        commands: commands(db, thread).await?,
        subagents: subagents(db, thread).await?,
        work: work(db, thread).await?,
        desired: desired(db, thread).await?,
        configurations: configurations(db, thread).await?,
        attachments: viz_protocol::AttachmentCapabilities {
            images: columns.images != 0,
            audio: columns.audio != 0,
        },
        can_fork: columns.can_fork != 0,
        selection: (columns.selection_model.is_some() || columns.selection_thinking.is_some())
            .then_some(Selection {
                model: columns.selection_model,
                thinking: columns.selection_thinking,
            }),
        title: columns.title,
        restorable: columns.session_id,
    })
}

/// Replaces the saved session of `thread` with `session`, recording what its
/// session reported on the current segment. The segment's binding is not
/// part of it: `segments` owns that.
pub(super) async fn save(
    db: &mut SqliteConnection,
    thread: ThreadId,
    session: &SavedSession,
) -> Result<(), Error> {
    let thread_key = thread.stored();
    let selection = session.selection.as_ref();
    let selection_model = selection.and_then(|selection| selection.model.as_deref());
    let selection_thinking = selection.and_then(|selection| selection.thinking.as_deref());
    sqlx::query!(
        "UPDATE threads SET selection_model = ?2, selection_thinking = ?3 WHERE id = ?1",
        thread_key,
        selection_model,
        selection_thinking,
    )
    .execute(&mut *db)
    .await?;
    let (context_used, context_size) = match session.usage {
        Some(usage) => (Some(integer(usage.used)?), Some(integer(usage.size)?)),
        None => (None, None),
    };
    sqlx::query!(
        "UPDATE segments SET images = ?2, audio = ?3, can_fork = ?4, title = ?5,
            context_used = ?6, context_size = ?7
         WHERE thread = ?1 AND closed_at IS NULL",
        thread_key,
        session.attachments.images,
        session.attachments.audio,
        session.can_fork,
        session.title,
        context_used,
        context_size,
    )
    .execute(&mut *db)
    .await?;
    save_options(db, thread, &session.options).await?;
    save_commands(db, thread, &session.commands).await?;
    save_subagents(db, thread, &session.subagents).await?;
    save_work(db, thread, &session.work).await?;
    save_desired(db, thread, &session.desired).await?;
    save_configurations(db, thread, &session.configurations).await
}

/// Additional workspace directories exposed to `thread`'s harness, in order.
pub(super) async fn additional_directories(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<Vec<String>, Error> {
    let thread_key = thread.stored();
    Ok(sqlx::query_scalar!(
        "SELECT path FROM thread_additional_directories WHERE thread = ?1 ORDER BY ord",
        thread_key,
    )
    .fetch_all(db)
    .await?)
}

/// Replaces `thread`'s additional workspace directories.
pub(super) async fn save_additional_directories(
    db: &mut SqliteConnection,
    thread: ThreadId,
    directories: &[String],
) -> Result<(), Error> {
    let thread_key = thread.stored();
    sqlx::query!(
        "DELETE FROM thread_additional_directories WHERE thread = ?1",
        thread_key,
    )
    .execute(&mut *db)
    .await?;
    for (index, path) in directories.iter().enumerate() {
        let ord = position(index)?;
        sqlx::query!(
            "INSERT INTO thread_additional_directories (thread, ord, path) VALUES (?1, ?2, ?3)",
            thread_key,
            ord,
            path,
        )
        .execute(&mut *db)
        .await?;
    }
    Ok(())
}

/// Every pending batch accepted with no earlier input to wait for, in
/// acceptance order: each waits for the `Configure` message that applies it.
pub(super) async fn pending_configurations(
    db: &mut SqliteConnection,
) -> Result<Vec<(ThreadId, Uuid)>, Error> {
    let rows = sqlx::query!(
        "SELECT thread, id FROM thread_configurations WHERE after_run IS NULL ORDER BY seq"
    )
    .fetch_all(db)
    .await?;
    rows.into_iter()
        .map(|row| Ok((ThreadId::from_stored(&row.thread)?, uuid(&row.id)?)))
        .collect()
}

fn uuid(bytes: &[u8]) -> Result<Uuid, Error> {
    Uuid::from_slice(bytes).map_err(Error::corrupt)
}

fn position(index: usize) -> Result<i64, Error> {
    i64::try_from(index).map_err(Error::corrupt)
}

/// The session's options as stored, each select option with its choices.
async fn options(db: &mut SqliteConnection, thread: ThreadId) -> Result<Vec<ConfigOption>, Error> {
    let thread_key = thread.stored();
    let option_rows = sqlx::query!(
        "SELECT position, id, name, description, category, value_select, value_boolean
         FROM thread_options WHERE thread = ?1 ORDER BY position",
        thread_key,
    )
    .fetch_all(&mut *db)
    .await?;
    if option_rows.is_empty() {
        return Ok(Vec::new());
    }
    let mut choices = option_choices(db, thread).await?;
    option_rows
        .into_iter()
        .map(|row| {
            let control = match OptionValueColumns::decode(row.value_select, row.value_boolean)? {
                OptionValue::Select(value) => OptionControl::Select {
                    value,
                    choices: choices.remove(&row.position).unwrap_or_default(),
                },
                OptionValue::Boolean(value) => OptionControl::Boolean { value },
            };
            Ok(ConfigOption {
                id: row.id,
                name: row.name,
                description: row.description,
                category: row.category,
                control,
            })
        })
        .collect()
}

/// Each select option's choices in order, by the option's stored position.
async fn option_choices(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<HashMap<i64, Vec<OptionChoice>>, Error> {
    let thread_key = thread.stored();
    let mut thinking = choice_thinking(db, thread).await?;
    let rows = sqlx::query!(
        "SELECT option_position, position, value, name, description, group_label
         FROM thread_option_choices WHERE thread = ?1 ORDER BY option_position, position",
        thread_key,
    )
    .fetch_all(db)
    .await?;
    let mut choices = HashMap::<_, Vec<_>>::new();
    for row in rows {
        choices
            .entry(row.option_position)
            .or_default()
            .push(OptionChoice {
                value: row.value,
                name: row.name,
                description: row.description,
                group: row.group_label,
                thinking: thinking.remove(&(row.option_position, row.position)),
            });
    }
    Ok(choices)
}

/// The thinking setting a choice carries, by the choice's stored
/// `(option, choice)` position, with its levels in order.
async fn choice_thinking(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<HashMap<(i64, i64), DependentOption>, Error> {
    let thread_key = thread.stored();
    let mut levels = HashMap::<_, Vec<_>>::new();
    for row in sqlx::query!(
        "SELECT option_position, choice_position, value, name, description
         FROM thread_option_thinking_choices WHERE thread = ?1
         ORDER BY option_position, choice_position, position",
        thread_key,
    )
    .fetch_all(&mut *db)
    .await?
    {
        levels
            .entry((row.option_position, row.choice_position))
            .or_default()
            .push(DependentChoice {
                value: row.value,
                name: row.name,
                description: row.description,
            });
    }
    let rows = sqlx::query!(
        "SELECT option_position, choice_position, id, name, description, value
         FROM thread_option_thinking WHERE thread = ?1",
        thread_key,
    )
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| {
            let key = (row.option_position, row.choice_position);
            let thinking = DependentOption {
                id: row.id,
                name: row.name,
                description: row.description,
                value: row.value,
                choices: levels.remove(&key).unwrap_or_default(),
            };
            (key, thinking)
        })
        .collect())
}

async fn save_options(
    db: &mut SqliteConnection,
    thread: ThreadId,
    options: &[ConfigOption],
) -> Result<(), Error> {
    let thread_key = thread.stored();
    sqlx::query!("DELETE FROM thread_options WHERE thread = ?1", thread_key)
        .execute(&mut *db)
        .await?;
    for (option_index, option) in options.iter().enumerate() {
        let option_position = position(option_index)?;
        let current = option.value();
        let value = OptionValueColumns::of(&current);
        sqlx::query!(
            "INSERT INTO thread_options (thread, position, id, name, description, category,
                value_select, value_boolean)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            thread_key,
            option_position,
            option.id,
            option.name,
            option.description,
            option.category,
            value.select,
            value.boolean,
        )
        .execute(&mut *db)
        .await?;
        for (choice_index, choice) in option.choices().iter().enumerate() {
            save_choice(db, thread, option_position, position(choice_index)?, choice).await?;
        }
    }
    Ok(())
}

async fn save_choice(
    db: &mut SqliteConnection,
    thread: ThreadId,
    option_position: i64,
    choice_position: i64,
    choice: &OptionChoice,
) -> Result<(), Error> {
    let thread_key = thread.stored();
    sqlx::query!(
        "INSERT INTO thread_option_choices (thread, option_position, position, value, name,
            description, group_label) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        thread_key,
        option_position,
        choice_position,
        choice.value,
        choice.name,
        choice.description,
        choice.group,
    )
    .execute(&mut *db)
    .await?;
    let Some(thinking) = &choice.thinking else {
        return Ok(());
    };
    sqlx::query!(
        "INSERT INTO thread_option_thinking (thread, option_position, choice_position, id,
            name, description, value) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        thread_key,
        option_position,
        choice_position,
        thinking.id,
        thinking.name,
        thinking.description,
        thinking.value,
    )
    .execute(&mut *db)
    .await?;
    for (index, level) in thinking.choices.iter().enumerate() {
        let level_position = position(index)?;
        sqlx::query!(
            "INSERT INTO thread_option_thinking_choices (thread, option_position,
                choice_position, position, value, name, description)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            thread_key,
            option_position,
            choice_position,
            level_position,
            level.value,
            level.name,
            level.description,
        )
        .execute(&mut *db)
        .await?;
    }
    Ok(())
}

async fn commands(db: &mut SqliteConnection, thread: ThreadId) -> Result<Vec<SlashCommand>, Error> {
    let thread_key = thread.stored();
    Ok(sqlx::query!(
        "SELECT name, description, hint FROM thread_commands
         WHERE thread = ?1 ORDER BY position",
        thread_key,
    )
    .fetch_all(db)
    .await?
    .into_iter()
    .map(|row| SlashCommand {
        name: row.name,
        description: row.description,
        hint: row.hint,
    })
    .collect())
}

async fn save_commands(
    db: &mut SqliteConnection,
    thread: ThreadId,
    commands: &[SlashCommand],
) -> Result<(), Error> {
    let thread_key = thread.stored();
    sqlx::query!("DELETE FROM thread_commands WHERE thread = ?1", thread_key)
        .execute(&mut *db)
        .await?;
    for (index, command) in commands.iter().enumerate() {
        let command_position = position(index)?;
        sqlx::query!(
            "INSERT INTO thread_commands (thread, position, name, description, hint)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            thread_key,
            command_position,
            command.name,
            command.description,
            command.hint,
        )
        .execute(&mut *db)
        .await?;
    }
    Ok(())
}

fn subagent_state(
    kind: Option<&str>,
    stop_reason: Option<&str>,
) -> Result<Option<SubagentState>, Error> {
    // The schema keeps a stop reason to idle states.
    let Some(kind) = kind else {
        return Ok(None);
    };
    let state = match kind {
        "running" => SubagentState::Running,
        "idle" => SubagentState::Idle {
            stop_reason: stop_reason.map(StopReason::from_wire),
        },
        "requires_action" => SubagentState::RequiresAction,
        "unknown" => SubagentState::Unknown,
        other => {
            return Err(Error::corrupt(format_args!(
                "unknown subagent state kind {other}"
            )));
        }
    };
    Ok(Some(state))
}

fn subagent_state_columns(state: Option<&SubagentState>) -> (Option<&'static str>, Option<&str>) {
    match state {
        None => (None, None),
        Some(SubagentState::Running) => (Some("running"), None),
        Some(SubagentState::Idle { stop_reason }) => {
            (Some("idle"), stop_reason.as_ref().map(StopReason::as_str))
        }
        Some(SubagentState::RequiresAction) => (Some("requires_action"), None),
        Some(SubagentState::Unknown) => (Some("unknown"), None),
    }
}

/// The live work the harness last reported for `thread`'s session.
async fn work(db: &mut SqliteConnection, thread: ThreadId) -> Result<viz_acp::Work, Error> {
    let thread_key = thread.stored();
    let rows = sqlx::query!(
        "SELECT role, kind, id FROM thread_work WHERE thread = ?1 ORDER BY role, ord",
        thread_key,
    )
    .fetch_all(db)
    .await?;
    let mut work = viz_acp::Work::default();
    for row in rows {
        let item = match row.kind.as_str() {
            "terminal" => WorkItem::Terminal { id: row.id },
            "tool_call" => WorkItem::ToolCall { id: row.id },
            "subagent" => WorkItem::Subagent { session_id: row.id },
            other => return Err(Error::corrupt(format!("unknown work kind {other}"))),
        };
        match row.role.as_str() {
            "background" => work.background.push(item),
            "cancellable" => work.cancellable.push(item),
            other => return Err(Error::corrupt(format!("unknown work role {other}"))),
        }
    }
    Ok(work)
}

async fn save_work(
    db: &mut SqliteConnection,
    thread: ThreadId,
    work: &viz_acp::Work,
) -> Result<(), Error> {
    let thread_key = thread.stored();
    sqlx::query!("DELETE FROM thread_work WHERE thread = ?1", thread_key)
        .execute(&mut *db)
        .await?;
    let roles = [
        ("background", &work.background),
        ("cancellable", &work.cancellable),
    ];
    for (role, items) in roles {
        for (index, item) in items.iter().enumerate() {
            let ord =
                i64::try_from(index).map_err(|_error| Error::invalid("too much live work"))?;
            let (kind, id) = match item {
                WorkItem::Terminal { id } => ("terminal", id),
                WorkItem::ToolCall { id } => ("tool_call", id),
                WorkItem::Subagent { session_id } => ("subagent", session_id),
            };
            sqlx::query!(
                "INSERT INTO thread_work (thread, role, ord, kind, id) VALUES (?1, ?2, ?3, ?4, ?5)",
                thread_key,
                role,
                ord,
                kind,
                id,
            )
            .execute(&mut *db)
            .await?;
        }
    }
    Ok(())
}

async fn subagents(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<Vec<SubagentInfo>, Error> {
    let thread_key = thread.stored();
    sqlx::query!(
        "SELECT session_id, title, description, state_kind, stop_reason, can_cancel, cwd
         FROM thread_subagents WHERE thread = ?1 ORDER BY ord",
        thread_key,
    )
    .fetch_all(db)
    .await?
    .into_iter()
    .map(|row| {
        Ok(SubagentInfo {
            session_id: row.session_id,
            title: row.title,
            description: row.description,
            state: subagent_state(row.state_kind.as_deref(), row.stop_reason.as_deref())?,
            can_cancel: row.can_cancel != 0,
            cwd: row.cwd,
        })
    })
    .collect()
}

async fn save_subagents(
    db: &mut SqliteConnection,
    thread: ThreadId,
    subagents: &[SubagentInfo],
) -> Result<(), Error> {
    let thread_key = thread.stored();
    sqlx::query!("DELETE FROM thread_subagents WHERE thread = ?1", thread_key)
        .execute(&mut *db)
        .await?;
    for (index, subagent) in subagents.iter().enumerate() {
        let ord = position(index)?;
        let (state_kind, stop_reason) = subagent_state_columns(subagent.state.as_ref());
        let can_cancel = i64::from(subagent.can_cancel);
        sqlx::query!(
            "INSERT INTO thread_subagents (thread, ord, session_id, title, description,
                state_kind, stop_reason, can_cancel, cwd)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            thread_key,
            ord,
            subagent.session_id,
            subagent.title,
            subagent.description,
            state_kind,
            stop_reason,
            can_cancel,
            subagent.cwd,
        )
        .execute(&mut *db)
        .await?;
    }
    Ok(())
}

async fn desired(db: &mut SqliteConnection, thread: ThreadId) -> Result<Desired, Error> {
    let thread_key = thread.stored();
    sqlx::query!(
        "SELECT option, value_select, value_boolean FROM thread_desired_options
         WHERE thread = ?1",
        thread_key,
    )
    .fetch_all(db)
    .await?
    .into_iter()
    .map(|row| {
        Ok((
            row.option,
            OptionValueColumns::decode(row.value_select, row.value_boolean)?,
        ))
    })
    .collect()
}

async fn save_desired(
    db: &mut SqliteConnection,
    thread: ThreadId,
    desired: &Desired,
) -> Result<(), Error> {
    let thread_key = thread.stored();
    sqlx::query!(
        "DELETE FROM thread_desired_options WHERE thread = ?1",
        thread_key
    )
    .execute(&mut *db)
    .await?;
    for (option, value) in desired {
        let value = OptionValueColumns::of(value);
        sqlx::query!(
            "INSERT INTO thread_desired_options (thread, option, value_select, value_boolean)
             VALUES (?1, ?2, ?3, ?4)",
            thread_key,
            option,
            value.select,
            value.boolean,
        )
        .execute(&mut *db)
        .await?;
    }
    Ok(())
}

async fn configurations(
    db: &mut SqliteConnection,
    thread: ThreadId,
) -> Result<Vec<Configuration>, Error> {
    let thread_key = thread.stored();
    let rows = sqlx::query!(
        "SELECT id, harness, after_run FROM thread_configurations WHERE thread = ?1
         ORDER BY seq",
        thread_key,
    )
    .fetch_all(&mut *db)
    .await?;
    let mut batches = Vec::with_capacity(rows.len());
    for row in rows {
        let id = row.id;
        let changes = sqlx::query!(
            "SELECT option, value_select, value_boolean FROM thread_configuration_changes
             WHERE configuration = ?1 ORDER BY position",
            id,
        )
        .fetch_all(&mut *db)
        .await?
        .into_iter()
        .map(|row| {
            Ok(OptionChange {
                option: row.option,
                value: OptionValueColumns::decode(row.value_select, row.value_boolean)?,
            })
        })
        .collect::<Result<_, Error>>()?;
        batches.push(Configuration {
            id: uuid(&id)?,
            harness: row.harness,
            changes,
            after: row
                .after_run
                .as_deref()
                .map(RunId::from_stored)
                .transpose()?,
        });
    }
    Ok(batches)
}

async fn save_configurations(
    db: &mut SqliteConnection,
    thread: ThreadId,
    batches: &[Configuration],
) -> Result<(), Error> {
    let thread_key = thread.stored();
    sqlx::query!(
        "DELETE FROM thread_configurations WHERE thread = ?1",
        thread_key
    )
    .execute(&mut *db)
    .await?;
    for batch in batches {
        let id = batch.id.as_bytes().as_slice();
        let after = batch.after.map(StoredId::stored);
        sqlx::query!(
            "INSERT INTO thread_configurations (id, thread, harness, after_run)
             VALUES (?1, ?2, ?3, ?4)",
            id,
            thread_key,
            batch.harness,
            after,
        )
        .execute(&mut *db)
        .await?;
        for (index, change) in batch.changes.iter().enumerate() {
            let change_position = position(index)?;
            let value = OptionValueColumns::of(&change.value);
            sqlx::query!(
                "INSERT INTO thread_configuration_changes (configuration, position, option,
                    value_select, value_boolean)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                id,
                change_position,
                change.option,
                value.select,
                value.boolean,
            )
            .execute(&mut *db)
            .await?;
        }
    }
    Ok(())
}

/// The setup failure two columns hold.
pub(super) fn setup_failure(
    reason: Option<String>,
    detail: Option<String>,
) -> Result<Option<SetupFailure>, Error> {
    let (reason, detail) = match (reason, detail) {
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

/// The `threads.setup_failure_reason` of `reason`.
pub(super) const fn setup_failure_name(reason: SetupFailureReason) -> &'static str {
    match reason {
        SetupFailureReason::Spawn => "spawn",
        SetupFailureReason::Timeout => "timeout",
        SetupFailureReason::Unsupported => "unsupported",
        SetupFailureReason::InvalidOption => "invalid_option",
        SetupFailureReason::Auth => "auth",
        SetupFailureReason::Unknown => "unknown",
    }
}
