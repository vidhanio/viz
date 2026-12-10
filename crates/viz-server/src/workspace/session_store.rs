//! A thread's saved harness session: its current segment's binding and
//! report, the launch selection and handoff on `threads`, and child tables
//! for its options, commands, desired values, and pending configuration
//! batches.

use sqlx::SqliteConnection;
use uuid::Uuid;
use viz_protocol::{
    CommandSource, ConfigOption, ContextUsage, DependentChoice, DependentOption, OptionChange,
    OptionChoice, OptionKind, RunId, SetupFailure, SetupFailureReason, SlashCommand, StopReason,
    SubagentInfo, SubagentState, ThreadId, WorkItem,
};

use super::{
    StoredId,
    columns::{OptionValueColumns, count, integer},
    threads::{Configuration, Handoff, SavedSession},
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
    pub(super) handoff: Option<String>,
    pub(super) handoff_from: Option<String>,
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

    fn handoff(&self) -> Result<Option<Handoff>, Error> {
        match (self.handoff.as_deref(), &self.handoff_from) {
            (None, None) => Ok(None),
            (Some("moved"), Some(from)) => Ok(Some(Handoff::Moved { from: from.clone() })),
            (Some("reopened"), None) => Ok(Some(Handoff::Reopened)),
            _ => Err(Error::corrupt("a stored handoff is malformed")),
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
        handoff: columns.handoff()?,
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
        session_id: columns.session_id,
    })
}

/// Replaces the saved session of `thread` with `session`. A session that
/// replaces the one the current segment is bound to opens a new segment.
pub(super) async fn save(
    db: &mut SqliteConnection,
    thread: ThreadId,
    session: &SavedSession,
) -> Result<(), Error> {
    let thread_key = thread.stored();
    let (handoff, handoff_from) = match &session.handoff {
        None => (None, None),
        Some(Handoff::Moved { from }) => (Some("moved"), Some(from.as_str())),
        Some(Handoff::Reopened) => (Some("reopened"), None),
    };
    let selection = session.selection.as_ref();
    let selection_model = selection.and_then(|selection| selection.model.as_deref());
    let selection_thinking = selection.and_then(|selection| selection.thinking.as_deref());
    sqlx::query!(
        "UPDATE threads SET selection_model = ?2, selection_thinking = ?3, handoff = ?4,
            handoff_from = ?5
         WHERE id = ?1",
        thread_key,
        selection_model,
        selection_thinking,
        handoff,
        handoff_from,
    )
    .execute(&mut *db)
    .await?;
    let segment = bound_segment(db, thread, session.session_id.as_deref()).await?;
    let (context_used, context_size) = match session.usage {
        Some(usage) => (Some(integer(usage.used)?), Some(integer(usage.size)?)),
        None => (None, None),
    };
    sqlx::query!(
        "UPDATE segments SET session_id = ?2, images = ?3, audio = ?4, can_fork = ?5,
            title = ?6, context_used = ?7, context_size = ?8
         WHERE id = ?1",
        segment,
        session.session_id,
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

/// The segment `thread`'s session `session_id` belongs to: its current one,
/// unless that is bound to another session, which a new segment replaces.
async fn bound_segment(
    db: &mut SqliteConnection,
    thread: ThreadId,
    session_id: Option<&str>,
) -> Result<Vec<u8>, Error> {
    let thread_key = thread.stored();
    let current = sqlx::query!(
        "SELECT id, session_id FROM segments WHERE thread = ?1 AND closed_at IS NULL",
        thread_key
    )
    .fetch_one(&mut *db)
    .await?;
    match current.session_id.as_deref() {
        Some(bound) if Some(bound) != session_id => {}
        Some(_) | None => return Ok(current.id),
    }
    let now = super::now();
    sqlx::query!(
        "UPDATE segments SET closed_at = ?2 WHERE id = ?1",
        current.id,
        now
    )
    .execute(&mut *db)
    .await?;
    let next = Uuid::now_v7().as_bytes().to_vec();
    sqlx::query!(
        "INSERT INTO segments (id, thread, harness, opened_at)
         SELECT ?1, id, harness, ?3 FROM threads WHERE id = ?2",
        next,
        thread_key,
        now
    )
    .execute(&mut *db)
    .await?;
    Ok(next)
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

/// The element at stored `position` of `items`.
fn at<T>(items: &mut [T], position: i64) -> Result<&mut T, Error> {
    usize::try_from(position)
        .ok()
        .and_then(|index| items.get_mut(index))
        .ok_or_else(|| Error::corrupt("a session row names a missing parent"))
}

fn option_kind(kind: &str) -> Result<OptionKind, Error> {
    match kind {
        "select" => Ok(OptionKind::Select),
        "boolean" => Ok(OptionKind::Boolean),
        other => Err(Error::corrupt(format_args!("unknown option kind {other}"))),
    }
}

const fn option_kind_name(kind: OptionKind) -> &'static str {
    match kind {
        OptionKind::Select => "select",
        OptionKind::Boolean => "boolean",
    }
}

async fn options(db: &mut SqliteConnection, thread: ThreadId) -> Result<Vec<ConfigOption>, Error> {
    let thread_key = thread.stored();
    let mut options = sqlx::query!(
        "SELECT id, name, description, category, kind, value_select, value_boolean
         FROM thread_options WHERE thread = ?1 ORDER BY position",
        thread_key,
    )
    .fetch_all(&mut *db)
    .await?
    .into_iter()
    .map(|row| {
        Ok(ConfigOption {
            id: row.id,
            name: row.name,
            description: row.description,
            category: row.category,
            kind: option_kind(&row.kind)?,
            value: OptionValueColumns::decode(row.value_select, row.value_boolean)?,
            choices: Vec::new(),
        })
    })
    .collect::<Result<Vec<_>, Error>>()?;
    attach_choices(db, thread, &mut options).await?;
    attach_thinking_levels(db, thread, &mut options).await?;
    Ok(options)
}

/// Adds each stored choice of `thread`'s options to the option it belongs to.
async fn attach_choices(
    db: &mut SqliteConnection,
    thread: ThreadId,
    options: &mut [ConfigOption],
) -> Result<(), Error> {
    let thread_key = thread.stored();
    let choices = sqlx::query!(
        "SELECT option_position, value, name, description, group_label, thinking_id,
                thinking_name, thinking_description, thinking_value_select,
                thinking_value_boolean
         FROM thread_option_choices WHERE thread = ?1 ORDER BY option_position, position",
        thread_key,
    )
    .fetch_all(&mut *db)
    .await?;
    for row in choices {
        let thinking = match (row.thinking_id, row.thinking_name) {
            (None, None) => None,
            (Some(id), Some(name)) => Some(DependentOption {
                id,
                name,
                description: row.thinking_description,
                value: OptionValueColumns::decode(
                    row.thinking_value_select,
                    row.thinking_value_boolean,
                )?,
                choices: Vec::new(),
            }),
            _ => return Err(Error::corrupt("a choice's thinking setting lacks its name")),
        };
        at(options, row.option_position)?
            .choices
            .push(OptionChoice {
                value: row.value,
                name: row.name,
                description: row.description,
                group: row.group_label,
                thinking,
            });
    }
    Ok(())
}

/// Adds each stored thinking level of `thread`'s choices to the choice's
/// thinking setting.
async fn attach_thinking_levels(
    db: &mut SqliteConnection,
    thread: ThreadId,
    options: &mut [ConfigOption],
) -> Result<(), Error> {
    let thread_key = thread.stored();
    let levels = sqlx::query!(
        "SELECT option_position, choice_position, value, name, description
         FROM thread_option_thinking_choices WHERE thread = ?1
         ORDER BY option_position, choice_position, position",
        thread_key,
    )
    .fetch_all(&mut *db)
    .await?;
    for row in levels {
        let option = at(options, row.option_position)?;
        let choice = at(&mut option.choices, row.choice_position)?;
        let thinking = choice
            .thinking
            .as_mut()
            .ok_or_else(|| Error::corrupt("a thinking level belongs to no thinking setting"))?;
        thinking.choices.push(DependentChoice {
            value: row.value,
            name: row.name,
            description: row.description,
        });
    }
    Ok(())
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
        let kind = option_kind_name(option.kind);
        let value = OptionValueColumns::of(&option.value);
        sqlx::query!(
            "INSERT INTO thread_options (thread, position, id, name, description, category, kind,
                value_select, value_boolean)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            thread_key,
            option_position,
            option.id,
            option.name,
            option.description,
            option.category,
            kind,
            value.select,
            value.boolean,
        )
        .execute(&mut *db)
        .await?;
        for (choice_index, choice) in option.choices.iter().enumerate() {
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
    let thinking = choice.thinking.as_ref();
    let thinking_value = thinking.map(|thinking| OptionValueColumns::of(&thinking.value));
    let thinking_id = thinking.map(|thinking| thinking.id.as_str());
    let thinking_name = thinking.map(|thinking| thinking.name.as_str());
    let thinking_description = thinking.and_then(|thinking| thinking.description.as_deref());
    let thinking_select = thinking_value
        .as_ref()
        .and_then(|value| value.select.as_deref());
    let thinking_boolean = thinking_value.as_ref().and_then(|value| value.boolean);
    sqlx::query!(
        "INSERT INTO thread_option_choices (thread, option_position, position, value, name,
            description, group_label, thinking_id, thinking_name, thinking_description,
            thinking_value_select, thinking_value_boolean)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        thread_key,
        option_position,
        choice_position,
        choice.value,
        choice.name,
        choice.description,
        choice.group,
        thinking_id,
        thinking_name,
        thinking_description,
        thinking_select,
        thinking_boolean,
    )
    .execute(&mut *db)
    .await?;
    for (index, level) in thinking
        .into_iter()
        .flat_map(|thinking| &thinking.choices)
        .enumerate()
    {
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

fn command_source(source: &str) -> Result<CommandSource, Error> {
    match source {
        "command" => Ok(CommandSource::Command),
        "mcp" => Ok(CommandSource::Mcp),
        other => Err(Error::corrupt(format_args!(
            "unknown command source {other}"
        ))),
    }
}

const fn command_source_name(source: CommandSource) -> &'static str {
    match source {
        CommandSource::Command => "command",
        CommandSource::Mcp => "mcp",
    }
}

async fn commands(db: &mut SqliteConnection, thread: ThreadId) -> Result<Vec<SlashCommand>, Error> {
    let thread_key = thread.stored();
    sqlx::query!(
        "SELECT name, description, hint, source FROM thread_commands
         WHERE thread = ?1 ORDER BY position",
        thread_key,
    )
    .fetch_all(db)
    .await?
    .into_iter()
    .map(|row| {
        Ok(SlashCommand {
            name: row.name,
            description: row.description,
            hint: row.hint,
            source: command_source(&row.source)?,
        })
    })
    .collect()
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
        let source = command_source_name(command.source);
        sqlx::query!(
            "INSERT INTO thread_commands (thread, position, name, description, hint, source)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            thread_key,
            command_position,
            command.name,
            command.description,
            command.hint,
            source,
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
    let Some(kind) = kind else {
        if stop_reason.is_some() {
            return Err(Error::corrupt(
                "a stored subagent stop_reason lacks its state_kind",
            ));
        }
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
        "SELECT id, after_run FROM thread_configurations WHERE thread = ?1 ORDER BY seq",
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
            "INSERT INTO thread_configurations (id, thread, after_run) VALUES (?1, ?2, ?3)",
            id,
            thread_key,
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
