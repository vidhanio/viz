//! Commands for sessions no process has open, through a short-lived harness
//! process: delete or archive one, list them, or load one's history.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use crate::{
    Error, HarnessConfig, Harnesses, ObservedUpdate, Output, SessionSetup, Transcript,
    client::with_agent,
    error::Result,
    schema::{ContentBlock, ListSessionsRequest, SessionNotification, SessionUpdate},
};

/// Bounds the disposable process.
const TIMEOUT: Duration = Duration::from_secs(30);

/// What to do with a saved session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Housekeeping {
    Delete,
    Archive,
    Unarchive,
}

/// Starts the harness in `cwd` and applies `command` to session `id`.
/// Returns whether the harness supports the command; one that does not is
/// left alone.
///
/// # Errors
/// When the harness fails to start, refuses the command, or times out.
pub async fn housekeep(
    harnesses: &Harnesses,
    config: &HarnessConfig,
    cwd: &Path,
    id: &str,
    command: Housekeeping,
) -> Result<bool> {
    with_agent(
        harnesses,
        config,
        cwd,
        TIMEOUT,
        Arc::new(|_, _, _| true),
        async |agent| {
            let capabilities = agent.capabilities();
            match command {
                Housekeeping::Delete if capabilities.delete => {
                    agent.delete_session(id).await.map(drop)
                }
                Housekeeping::Archive if capabilities.archive => {
                    agent.archive_session(id).await.map(drop)
                }
                Housekeeping::Unarchive if capabilities.archive => {
                    agent.unarchive_session(id).await.map(drop)
                }
                Housekeeping::Delete | Housekeeping::Archive | Housekeeping::Unarchive => {
                    return Ok(false);
                }
            }?;
            Ok(true)
        },
    )
    .await
}

/// A session the harness saved, as `session/list` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedSession {
    pub id: String,
    pub cwd: PathBuf,
    pub title: Option<String>,
    /// The harness's timestamp, as it wrote it.
    pub updated_at: Option<String>,
}

/// Reads up to eight saved-session pages on one harness, returning the cursor
/// for any remaining pages. `None` means the harness cannot list sessions.
///
/// # Errors
/// When the harness fails to start, refuses the request, or times out.
pub async fn saved_sessions(
    harnesses: &Harnesses,
    config: &HarnessConfig,
    cwd: &Path,
    cursor: Option<String>,
) -> Result<Option<(Vec<SavedSession>, Option<String>)>> {
    with_agent(
        harnesses,
        config,
        cwd,
        TIMEOUT,
        Arc::new(|_, _, _| true),
        async |agent| {
            if !agent.capabilities().list {
                return Ok(None);
            }
            let mut sessions = Vec::new();
            let mut cursor = cursor;
            let mut seen = HashSet::new();
            for _ in 0..8 {
                if !seen.insert(cursor.clone()) {
                    return Err(Error::Unavailable(
                        "ACP session list returned a repeated cursor".to_owned(),
                    ));
                }
                let response = agent
                    .list_sessions(
                        ListSessionsRequest::new()
                            .cwd(cwd.to_owned())
                            .cursor(cursor),
                    )
                    .await?;
                sessions.extend(response.sessions.into_iter().map(|session| SavedSession {
                    id: session.session_id.0.to_string(),
                    cwd: session.cwd,
                    title: session.title,
                    updated_at: session.updated_at,
                }));
                cursor = response.next_cursor;
                if cursor.is_none() {
                    break;
                }
            }
            Ok(Some((sessions, cursor)))
        },
    )
    .await
}

/// One turn of a loaded session: what the user said, and the agent's output
/// folded as a live turn would be.
#[derive(Debug)]
pub struct LoadedTurn {
    pub prompt: String,
    pub entries: Vec<Output>,
    pub answer: String,
}

/// Loads session `id` in a disposable process and folds the history it
/// replays into turns, keyed from `turn_key` with the turn's index. `None`
/// when the harness cannot load sessions.
///
/// # Errors
/// When the harness fails to start, refuses to load, or times out.
///
/// # Panics
/// Panics if the replay buffer lock is poisoned.
pub async fn load_history(
    harnesses: &Harnesses,
    config: &HarnessConfig,
    cwd: &Path,
    id: &str,
    turn_key: &str,
) -> Result<Option<Vec<LoadedTurn>>> {
    let replay = Arc::new(Mutex::new((0usize, Vec::new())));
    let buffer = Arc::clone(&replay);
    let session = id.to_owned();
    let sink = Arc::new(
        move |notification: SessionNotification, observed_at, bytes| {
            if notification.session_id.0.as_ref() == session {
                let mut replay = buffer.lock().expect("ACP replay buffer poisoned");
                replay.0 += bytes;
                if replay.0 > 32 * 1024 * 1024 {
                    return false;
                }
                replay.1.push(ObservedUpdate {
                    update: notification.update,
                    observed_at,
                });
            }
            true
        },
    );
    let loaded = with_agent(harnesses, config, cwd, TIMEOUT, sink, async |agent| {
        if !agent.capabilities().load {
            return Ok(false);
        }
        agent.load_session(id, &SessionSetup::new(cwd)).await?;
        Ok(true)
    })
    .await?;
    let updates = std::mem::take(&mut replay.lock().expect("ACP replay buffer poisoned").1);
    Ok(loaded.then(|| fold_history(updates, turn_key)))
}

/// Splits a replay into turns at each user message after agent output.
fn fold_history(updates: Vec<ObservedUpdate>, turn_key: &str) -> Vec<LoadedTurn> {
    let mut turns = Vec::new();
    let mut prompt = String::new();
    let mut agent = Vec::new();
    for update in updates {
        if let SessionUpdate::UserMessageChunk(chunk) = &update.update {
            if !agent.is_empty() {
                finish_turn(&mut prompt, &mut agent, &mut turns, turn_key);
            }
            if let ContentBlock::Text(text) = &chunk.content {
                prompt.push_str(&text.text);
            }
        } else {
            agent.push(update);
        }
    }
    finish_turn(&mut prompt, &mut agent, &mut turns, turn_key);
    turns
}

fn finish_turn(
    prompt: &mut String,
    agent: &mut Vec<ObservedUpdate>,
    turns: &mut Vec<LoadedTurn>,
    turn_key: &str,
) {
    if prompt.is_empty() && agent.is_empty() {
        return;
    }
    let mut transcript = Transcript::new(format!("{turn_key}:{}", turns.len()), Arc::default());
    let mut entries = transcript.apply(std::mem::take(agent));
    entries.extend(transcript.finish());
    turns.push(LoadedTurn {
        prompt: std::mem::take(prompt),
        entries,
        answer: transcript.answer().to_owned(),
    });
}
