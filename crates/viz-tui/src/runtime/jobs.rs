//! Side-effect execution and async job completion dispatch.

use std::collections::BTreeSet;

use anyhow::Result;
use ratatui::backend::Backend;
use viz_app::{
    DraftTarget, EnvId, ThreadKey,
    protocol::{AttachmentInput, FileEntry, SendOutcome, ThreadId, TurnId, WaitOutcome, methods},
};
use viz_client::Error as ClientError;

use super::{
    PendingSteerCapture, Runtime,
    startup::{is_connected, launch_target},
};
use crate::{
    Effect, LaunchOrigin, Msg,
    dialog::SearchHitRow,
    images::{AttachmentAsset, AttachmentKey},
};

type ThreadSyncResult = Result<Vec<(ThreadId, ClientError)>, String>;

pub(super) enum Done {
    Msg(Msg),
    ThreadsSynced {
        env: EnvId,
        result: ThreadSyncResult,
    },
    Sent {
        key: ThreadKey,
        revision: u64,
        outcome: Result<SendOutcome, String>,
        prompt: String,
        attachments: Vec<AttachmentInput>,
    },
    Launched {
        env: EnvId,
        origin: LaunchOrigin,
        key: Result<ThreadKey, String>,
        revision: Option<u64>,
    },
    AttachmentLoaded {
        key: AttachmentKey,
        token: u64,
        result: Result<AttachmentAsset, String>,
    },
    Attached {
        target: DraftTarget,
        result: Result<AttachmentInput, String>,
    },
    MentionFiles {
        request_id: u64,
        env: EnvId,
        root: String,
        query: String,
        result: Result<Vec<FileEntry>, String>,
    },
    SearchResults {
        request_id: u64,
        result: Result<Vec<SearchHitRow>, String>,
        warning: Option<String>,
    },
    Steer {
        key: ThreadKey,
        turn_id: TurnId,
        outcome: Result<WaitOutcome, ClientError>,
    },
}

/// Where a new thread launch resolves its working directory.
pub(super) enum LaunchCwd {
    /// Resolve from the active thread or environment default.
    Auto,
    /// Explicit directory with fallback harness from the active thread.
    Explicit(String),
}

/// Inputs to one `thread.launch` request.
pub(super) struct LaunchSpec {
    pub env: EnvId,
    pub origin: LaunchOrigin,
    pub cwd: LaunchCwd,
    pub title: Option<String>,
    pub worktree_branch: Option<String>,
    pub prompt: Option<String>,
    pub submission: Option<SubmissionCapture>,
}

/// Draft submission fields captured for a launch retry.
pub(super) struct SubmissionCapture {
    pub thread_id: ThreadId,
    pub turn_id: TurnId,
    pub prompt: String,
    pub attachments: Vec<AttachmentInput>,
    pub revision: u64,
}

impl LaunchSpec {
    pub(super) const fn new(env: EnvId, origin: LaunchOrigin) -> Self {
        Self {
            env,
            origin,
            cwd: LaunchCwd::Auto,
            title: None,
            worktree_branch: None,
            prompt: None,
            submission: None,
        }
    }
}

impl<B: Backend<Error = std::io::Error> + Send + 'static> Runtime<B> {
    pub(super) fn dispatch(&mut self, msg: Msg) -> Result<bool> {
        let effects = self.app.reduce(msg, &self.fleet.state());
        self.apply_effects(effects)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one effect dispatcher routes every synchronous side effect and async job"
    )]
    pub(super) fn apply_effects(&mut self, effects: Vec<Effect>) -> Result<bool> {
        for effect in effects {
            match effect {
                Effect::Quit => {
                    self.flush_drafts_if_dirty();
                    return Ok(true);
                }
                Effect::Save(text) => self.save(text),
                Effect::Restore => {
                    self.flush_drafts_if_dirty();
                    self.restore();
                }
                Effect::Editor(text) => {
                    self.pending_editor = Some(text);
                }
                Effect::Send(key) => {
                    self.flush_drafts_if_dirty();
                    self.send(key)?;
                }
                Effect::Open(key) => self.open(&key),
                Effect::Close(key) => {
                    self.flush_drafts_if_dirty();
                    self.close(&key);
                }
                Effect::LaunchDraft { env, origin } => {
                    self.flush_drafts_if_dirty();
                    let Some(submission) =
                        self.drafts.begin_submission(&DraftTarget::New(env.clone()))
                    else {
                        let _quit = self.dispatch(Msg::Launched {
                            env,
                            origin,
                            result: Err("empty draft".into()),
                        })?;
                        continue;
                    };
                    let revision = submission.revision;
                    let thread_id = self.launch_ids.entry(env.clone()).or_default().clone();
                    let mut spec = LaunchSpec::new(env, origin);
                    spec.submission = Some(SubmissionCapture {
                        thread_id,
                        turn_id: submission.turn_id,
                        prompt: submission.text,
                        attachments: submission.attachments,
                        revision,
                    });
                    self.launch(spec)?;
                }
                Effect::Answer(key, request_id, answer) => {
                    self.answer(key, request_id, answer);
                }
                Effect::LoadBotTimers { env, bot } => {
                    self.load_bot_timers(env, bot);
                }
                Effect::Stop(key) => self.stop(key),
                Effect::Older(key) => self.older(key),
                Effect::BrowseFiles {
                    env,
                    root,
                    query,
                    request_id,
                } => self.browse_files(env, root, query, request_id),
                Effect::AttachFile { target, path } => self.attach_file(target, &path),
                Effect::DetachAttachment { target, index } => {
                    self.detach_attachment(&target, index);
                }
                Effect::UpdateThread {
                    key,
                    harness,
                    settings,
                } => self.update_thread(key, harness, settings),
                Effect::RefreshHarnesses { env } => self.refresh_harnesses(env),
                Effect::DiscoverThinking {
                    env,
                    harness,
                    model,
                } => self.discover_thinking(env, harness, model),
                Effect::Search {
                    request_id,
                    query,
                    envs,
                } => self.search(request_id, query, envs),
                Effect::RefreshUsage { request_id, envs } => self.refresh_usage(request_id, envs),
                Effect::UpdateMetadata { key, change } => self.update_metadata(key, change),
                Effect::DeleteThread { key } => self.delete_thread(key),
                Effect::ForkThread {
                    source,
                    title,
                    worktree_branch,
                } => self.fork_thread(source, title, worktree_branch),
                Effect::LaunchThreadIn {
                    env,
                    cwd,
                    worktree_branch,
                    title,
                } => {
                    let mut spec = LaunchSpec::new(env, LaunchOrigin::NewThread);
                    spec.cwd = LaunchCwd::Explicit(cwd);
                    spec.worktree_branch = worktree_branch;
                    spec.title = title;
                    self.launch(spec)?;
                }
                Effect::ClearDraft { key } => self.clear_draft(&key),
                Effect::RecoverNewThreadDraft { env, text } => {
                    self.recover_new_thread_draft(&env, &text);
                }
                Effect::LoadWorktrees {
                    request_id,
                    env,
                    path,
                } => self.load_worktrees(request_id, env, path),
                Effect::LoadBranches {
                    request_id,
                    env,
                    path,
                } => self.load_branches(request_id, env, path),
                Effect::LoadHistory {
                    key,
                    target,
                    entry_seq,
                } => self.load_history(key, target, entry_seq),
                Effect::LaunchNew { env, prompt } => {
                    self.flush_drafts_if_dirty();
                    let mut spec = LaunchSpec::new(env, LaunchOrigin::NewThread);
                    spec.prompt = Some(prompt);
                    self.launch(spec)?;
                }
            }
        }
        Ok(false)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one completion dispatcher joins runtime drafts, subscriptions, and app messages"
    )]
    pub(super) fn completed(&mut self, done: Done) -> Result<()> {
        match done {
            Done::Msg(msg) => {
                let _quit = self.dispatch(msg)?;
            }
            Done::ThreadsSynced { env, result } => match result {
                Ok(failures) => {
                    for (id, error) in failures {
                        let key = ThreadKey::new(env.clone(), id);
                        if !self.app.tabs.contains(&key) {
                            continue;
                        }
                        if error.is_not_found() {
                            let _quit = self.dispatch(Msg::OpenFailed {
                                key,
                                not_found: true,
                            })?;
                        }
                        if !matches!(&error, ClientError::ThreadNotOpen(_)) {
                            self.app.notice = format!("Couldn't open thread: {error}");
                        }
                    }
                }
                Err(error) => {
                    self.app.notice = format!("Couldn't open thread: {error}");
                }
            },
            Done::Sent {
                key,
                revision,
                outcome,
                prompt,
                attachments,
            } => {
                let steering = match &outcome {
                    Ok(SendOutcome::Steering { turn_id }) => Some(turn_id.clone()),
                    _ => None,
                };
                if outcome.is_ok()
                    && self
                        .drafts
                        .ack_submission(&DraftTarget::Thread(key.clone()), revision)
                {
                    if self.app.active() == Some(&key) {
                        self.restore();
                    }
                    self.flush_drafts();
                }
                self.flush_drafts_if_dirty();
                if let Some(turn_id) = steering {
                    let _previous = self.pending_steers.insert(
                        key.clone(),
                        PendingSteerCapture {
                            turn_id: turn_id.clone(),
                            text: prompt,
                            attachments,
                        },
                    );
                    self.spawn_steer_watcher(key.clone(), turn_id);
                }
                let _quit = self.dispatch(Msg::Sent {
                    key,
                    revision,
                    outcome,
                })?;
            }
            Done::Launched {
                env,
                origin,
                key,
                revision,
            } => {
                let result = match key {
                    Ok(thread_key) => {
                        if let Some(revision) = revision
                            && self
                                .drafts
                                .ack_submission(&DraftTarget::New(env.clone()), revision)
                        {
                            self.flush_drafts();
                        }
                        if revision.is_some() {
                            let _removed = self.launch_ids.remove(&env);
                        }
                        Ok(thread_key)
                    }
                    Err(error) => Err(error),
                };
                let _quit = self.dispatch(Msg::Launched {
                    env,
                    origin,
                    result,
                })?;
            }
            Done::AttachmentLoaded { key, token, result } => {
                self.complete_attachment(key, token, result);
            }
            Done::Attached { target, result } => {
                self.complete_attached(&target, result);
            }
            Done::MentionFiles {
                request_id,
                env,
                root,
                query,
                result,
            } => {
                self.complete_mention_files(request_id, env, root, query, result);
            }
            Done::SearchResults {
                request_id,
                result,
                warning,
            } => {
                self.complete_search(request_id, result, warning)?;
            }
            Done::Steer {
                key,
                turn_id,
                outcome,
            } => self.complete_steer(&key, &turn_id, outcome),
        }
        Ok(())
    }

    fn save(&mut self, text: String) {
        let target = self.app.current_target();
        if self.drafts.text(&target) == text {
            return;
        }
        let _revision = self.drafts.set_text(&target, text);
        if let DraftTarget::New(env) = target {
            let _launch = self.launch_ids.remove(&env);
        }
        self.schedule_draft_save();
    }

    fn send(&mut self, key: ThreadKey) -> Result<()> {
        if !is_connected(&self.fleet, &key.env) {
            let _quit = self.dispatch(Msg::Sent {
                key: key.clone(),
                revision: 0,
                outcome: Err(format!("@{} is offline", key.env)),
            })?;
            return Ok(());
        }
        let Some(submission) = self
            .drafts
            .begin_submission(&DraftTarget::Thread(key.clone()))
        else {
            let _quit = self.dispatch(Msg::Sent {
                key,
                revision: 0,
                outcome: Err("empty draft".into()),
            })?;
            return Ok(());
        };
        let revision = submission.revision;
        let submission = submission.into_prompt_submission(key.id.clone());
        let captured_prompt = submission.text.clone();
        let captured_attachments = submission.attachments.clone();
        let fleet = self.fleet.clone();
        let env = key.env.clone();
        self.spawn(async move {
            let outcome = fleet
                .send(&env, submission)
                .await
                .map_err(|error| error.to_string());
            Done::Sent {
                key,
                revision,
                outcome,
                prompt: captured_prompt,
                attachments: captured_attachments,
            }
        });
        Ok(())
    }

    fn open(&mut self, key: &ThreadKey) {
        self.clear_attachment_failures(key);
        self.sync_open_threads(&key.env);
    }

    fn close(&mut self, key: &ThreadKey) {
        self.cancel_attachment_thread(key);
        self.sync_open_threads(&key.env);
    }

    fn sync_open_threads(&mut self, env: &EnvId) {
        let desired: BTreeSet<ThreadId> = self
            .app
            .tabs
            .open()
            .iter()
            .filter(|key| &key.env == env)
            .map(|key| key.id.clone())
            .collect();
        let env = env.clone();
        match self.fleet.sync_open_threads(&env, desired) {
            Ok(sync) => {
                self.spawn(async move {
                    let result = sync.wait().await.map_err(|error| error.to_string());
                    Done::ThreadsSynced { env, result }
                });
            }
            Err(error) => self.app.notice = format!("Couldn't open thread: {error}"),
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one launch resolves cwd, settings, wait-for-connect, and the async request"
    )]
    pub(super) fn launch(&mut self, spec: LaunchSpec) -> Result<()> {
        let LaunchSpec {
            env,
            origin,
            cwd,
            title,
            worktree_branch,
            prompt,
            submission,
        } = spec;
        let state = self.fleet.state();
        let resolved = match &cwd {
            LaunchCwd::Auto => launch_target(&self.app, &state, &env),
            LaunchCwd::Explicit(cwd) => {
                let fallback = self
                    .app
                    .active()
                    .and_then(|key| state.summary(key))
                    .and_then(|summary| summary.harness.clone());
                Ok((cwd.clone(), fallback))
            }
        };
        let (cwd, fallback_harness) = match resolved {
            Ok(target) => target,
            Err(error) => {
                let _quit = self.dispatch(Msg::Launched {
                    env,
                    origin,
                    result: Err(error),
                })?;
                return Ok(());
            }
        };
        let (harness, settings) = self.app.launch_settings(&env, fallback_harness);
        let (thread_id, turn_id, prompt, attachments, revision) = match submission {
            Some(capture) => (
                Some(capture.thread_id),
                Some(capture.turn_id),
                Some(capture.prompt),
                capture.attachments,
                Some(capture.revision),
            ),
            None => (None, None, prompt, Vec::new(), None),
        };
        let wait = origin == LaunchOrigin::Startup;
        let fleet = self.fleet.clone();
        self.spawn(async move {
            if wait && let Err(error) = fleet.wait_connected(&env).await {
                return Done::Launched {
                    env,
                    origin,
                    key: Err(error.to_string()),
                    revision,
                };
            }
            let request = methods::ThreadLaunch {
                cwd,
                parent: None,
                thread_id,
                turn_id,
                title,
                worktree_branch,
                harness,
                settings,
                prompt,
                attachments,
            };
            let key = fleet
                .call(&env, request)
                .await
                .map(|detail| ThreadKey::new(env.clone(), detail.summary.id))
                .map_err(|error| error.to_string());
            Done::Launched {
                env,
                origin,
                key,
                revision,
            }
        });
        Ok(())
    }

    fn answer(
        &mut self,
        key: ThreadKey,
        request_id: viz_app::protocol::RequestId,
        answer: viz_app::protocol::QuestionAnswer,
    ) {
        let fleet = self.fleet.clone();
        let request_id_string = request_id.to_string();
        self.spawn(async move {
            let outcome = fleet
                .call(
                    &key.env,
                    methods::QuestionAnswer {
                        thread_id: key.id.clone(),
                        request_id,
                        answer,
                    },
                )
                .await
                .map_err(|error| error.to_string());
            Done::Msg(Msg::Answered {
                key,
                request_id: request_id_string,
                outcome,
            })
        });
    }

    fn stop(&mut self, key: ThreadKey) {
        let fleet = self.fleet.clone();
        self.spawn(async move {
            match fleet
                .call(&key.env, methods::ThreadStop { id: key.id.clone() })
                .await
            {
                Ok(()) => Done::Msg(Msg::Refresh),
                Err(error) => Done::Msg(Msg::Notice(format!("Couldn't interrupt: {error}"))),
            }
        });
    }

    fn older(&mut self, key: ThreadKey) {
        let fleet = self.fleet.clone();
        self.spawn(async move {
            match fleet.load_older(&key).await {
                Ok(_has_more) => Done::Msg(Msg::Refresh),
                Err(error) => Done::Msg(Msg::Notice(format!("Couldn't load history: {error}"))),
            }
        });
    }
}
