//! Side-effect execution and async job completion dispatch.

use anyhow::Result;
use ratatui::backend::Backend;
use viz_app::{
    EnvId, ThreadKey,
    protocol::{AttachmentInput, FileEntry, SendOutcome, TurnId, methods},
};

use super::{
    JobGuard, OpenFailure, PendingSteerCapture, Runtime, SteerResolution,
    startup::{is_connected, launch_target},
};
use crate::{
    Effect, LaunchOrigin, Msg,
    dialog::SearchHitRow,
    images::{AttachmentAsset, AttachmentKey},
    pickers::DraftTarget,
};

pub(super) enum Done {
    Msg(Msg),
    Opened {
        key: ThreadKey,
        result: Result<(), OpenFailure>,
    },
    Closed {
        key: ThreadKey,
        result: Result<(), String>,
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
        resolution: SteerResolution,
    },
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
                Effect::CreateEmptyThread(env) => self.launch_empty(env)?,
                Effect::LaunchDraft { env, origin } => {
                    self.flush_drafts_if_dirty();
                    self.launch_draft(env, origin)?;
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
                } => self.launch_thread_in(env, cwd, worktree_branch, title),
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
                    self.launch_new(env, prompt)?;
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
            Done::Opened { key, result } => {
                self.opening.remove(&key);
                match result {
                    Ok(()) => {
                        let _inserted = self.opened.insert(key.clone());
                        self.kick_thread_sync(&key);
                    }
                    Err(failure) => {
                        let was_desired = self.desired.remove(&key);
                        if failure.not_found {
                            let _quit = self.dispatch(Msg::OpenFailed {
                                key: key.clone(),
                                not_found: true,
                            })?;
                        }
                        if was_desired || failure.not_found {
                            self.app.notice = format!("open thread: {}", failure.message);
                        }
                    }
                }
            }
            Done::Closed { key, result } => {
                self.closing.remove(&key);
                let _removed = self.opened.remove(&key);
                if let Err(error) = result {
                    self.app.notice = format!("close thread: {error}");
                }
                self.kick_thread_sync(&key);
            }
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
                if outcome.is_ok() && self.drafts.ack_submission(&key, revision) {
                    if self.app.active() == Some(&key) {
                        self.restore();
                    }
                    self.persist_now();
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
                            && self.drafts.ack_new_submission(&env, revision)
                        {
                            self.persist_now();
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
                resolution,
            } => {
                let matches = self
                    .pending_steers
                    .get(&key)
                    .is_some_and(|capture| capture.turn_id == turn_id);
                match (matches, resolution) {
                    (true, SteerResolution::Materialized) => {
                        let _removed = self.pending_steers.remove(&key);
                    }
                    (true, SteerResolution::Discarded) => {
                        if let Some(capture) = self.pending_steers.remove(&key) {
                            self.recover_steer(&key, capture);
                        }
                    }
                    (true, SteerResolution::Undecided) | (false, _) => {}
                }
            }
        }
        Ok(())
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one error dispatcher releases every runtime in-flight guard"
    )]
    pub(super) fn handle_job_error(
        &mut self,
        guard: Option<JobGuard>,
        error: &tokio::task::JoinError,
    ) -> Result<()> {
        let message = format!("background task failed: {error}");
        match guard {
            None => self.app.notice = message,
            Some(JobGuard::Browse) => {
                self.mention_inflight = None;
                self.pump_browse();
                self.app.notice = message;
            }
            Some(JobGuard::Search(request_id)) => {
                self.search_inflight = None;
                self.pump_search();
                let _quit = self.dispatch(Msg::SearchResults {
                    request_id,
                    result: Err(message),
                    warning: None,
                })?;
            }
            Some(JobGuard::Attachment(key, token)) => {
                self.attachment_active = self.attachment_active.saturating_sub(1);
                if self.attachment_pending.get(&key) == Some(&token) {
                    let _removed = self.attachment_pending.remove(&key);
                }
                self.pump_attachments();
                self.app.notice = message;
            }
            Some(JobGuard::Send(key)) => {
                let _quit = self.dispatch(Msg::Sent {
                    key,
                    revision: 0,
                    outcome: Err(message),
                })?;
            }
            Some(JobGuard::Launch { env, origin }) => {
                let _quit = self.dispatch(Msg::Launched {
                    env,
                    origin,
                    result: Err(message),
                })?;
            }
            Some(JobGuard::Open(key)) => {
                self.opening.remove(&key);
                self.app.notice = format!("open thread: {message}");
            }
            Some(JobGuard::Close(key)) => {
                self.closing.remove(&key);
                self.app.notice = format!("close thread: {message}");
            }
            Some(JobGuard::ThreadUpdate(key)) => {
                let _quit = self.dispatch(Msg::ThreadUpdated {
                    key,
                    result: Err(message),
                })?;
            }
            Some(JobGuard::BotTimers { env, bot }) => {
                let _quit = self.dispatch(Msg::BotTimersLoaded {
                    env,
                    bot,
                    result: Err(message),
                })?;
            }
            Some(JobGuard::Answer { key, request_id }) => {
                let _quit = self.dispatch(Msg::Answered {
                    key,
                    request_id,
                    outcome: Err(message),
                })?;
            }
            Some(JobGuard::Usage(request_id)) => {
                let _quit = self.dispatch(Msg::UsageRefreshed {
                    request_id,
                    result: Err(message),
                })?;
            }
            Some(JobGuard::Worktrees(request_id)) => {
                let _quit = self.dispatch(Msg::WorktreesLoaded {
                    request_id,
                    result: Err(message),
                })?;
            }
            Some(JobGuard::Branches(request_id)) => {
                let _quit = self.dispatch(Msg::BranchesLoaded {
                    request_id,
                    result: Err(message),
                })?;
            }
            Some(JobGuard::History { key, target }) => {
                let _quit = self.dispatch(Msg::HistoryLoaded {
                    key,
                    target,
                    outcome: Err(message),
                })?;
            }
            Some(JobGuard::Metadata { key, change }) => {
                let _quit = self.dispatch(Msg::MetadataUpdated {
                    key,
                    change,
                    result: Err(message),
                })?;
            }
        }
        Ok(())
    }

    fn save(&mut self, text: String) {
        if let Some(key) = self.app.active().cloned() {
            if self.drafts.text(&key) == text {
                return;
            }
            let _revision = self.drafts.set_text(&key, text);
        } else {
            let env = self.app.env.clone();
            if self.drafts.new_text(&env) == text {
                return;
            }
            let _launch = self.launch_ids.remove(&env);
            let _revision = self.drafts.set_new_text(&env, text);
        }
        self.schedule_draft_save();
    }

    fn send(&mut self, key: ThreadKey) -> Result<()> {
        if !is_connected(&self.fleet, &key.env) {
            let _quit = self.dispatch(Msg::Sent {
                key: key.clone(),
                revision: 0,
                outcome: Err(format!("@{} is disconnected", key.env)),
            })?;
            return Ok(());
        }
        let Some(submission) = self.drafts.begin_submission(&key) else {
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
        self.spawn_job(Some(JobGuard::Send(key.clone())), async move {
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
        let _inserted = self.desired.insert(key.clone());
        self.clear_attachment_failures(key);
        self.kick_thread_sync(key);
    }

    fn close(&mut self, key: &ThreadKey) {
        let _removed = self.desired.remove(key);
        self.cancel_attachment_thread(key);
        self.kick_thread_sync(key);
    }

    fn kick_thread_sync(&mut self, key: &ThreadKey) {
        if self.opening.contains(key) || self.closing.contains(key) {
            return;
        }
        let want_open = self.desired.contains(key);
        let is_open = self.opened.contains(key);
        if want_open && !is_open {
            self.start_open(key.clone());
        } else if !want_open && is_open {
            self.start_close(key.clone());
        }
    }

    fn start_open(&mut self, key: ThreadKey) {
        let _inserted = self.opening.insert(key.clone());
        let fleet = self.fleet.clone();
        let wait = self.handoff && !is_connected(&self.fleet, &key.env);
        self.spawn_job(Some(JobGuard::Open(key.clone())), async move {
            if wait && let Err(error) = fleet.wait_connected(&key.env).await {
                return Done::Opened {
                    key,
                    result: Err(OpenFailure {
                        message: error.to_string(),
                        not_found: false,
                    }),
                };
            }
            let result = match fleet.open_thread(&key).await {
                Ok(()) => Ok(()),
                Err(error) => {
                    let message = error.to_string();
                    Err(OpenFailure {
                        not_found: message.starts_with("not_found: no thread"),
                        message,
                    })
                }
            };
            Done::Opened { key, result }
        });
    }

    fn start_close(&mut self, key: ThreadKey) {
        let _inserted = self.closing.insert(key.clone());
        let fleet = self.fleet.clone();
        self.spawn_job(Some(JobGuard::Close(key.clone())), async move {
            let result = fleet
                .close_thread(&key)
                .await
                .map_err(|error| error.to_string());
            Done::Closed { key, result }
        });
    }

    fn launch_empty(&mut self, env: EnvId) -> Result<()> {
        let state = self.fleet.state();
        let (cwd, active_harness) = match launch_target(&self.app, &state, &env) {
            Ok(target) => target,
            Err(error) => {
                let _quit = self.dispatch(Msg::Launched {
                    env,
                    origin: LaunchOrigin::NewThread,
                    result: Err(error),
                })?;
                return Ok(());
            }
        };
        let (harness, settings) = self.app.launch_settings(&env, active_harness);
        let fleet = self.fleet.clone();
        self.spawn_job(
            Some(JobGuard::Launch {
                env: env.clone(),
                origin: LaunchOrigin::NewThread,
            }),
            async move {
                let request = methods::ThreadLaunch {
                    cwd,
                    parent: None,
                    thread_id: None,
                    turn_id: None,
                    title: None,
                    worktree_branch: None,
                    harness,
                    settings,
                    prompt: None,
                    attachments: Vec::new(),
                };
                let key = fleet
                    .call(&env, request)
                    .await
                    .map(|detail| ThreadKey::new(env.clone(), detail.summary.id))
                    .map_err(|error| error.to_string());
                Done::Launched {
                    env,
                    origin: LaunchOrigin::NewThread,
                    key,
                    revision: None,
                }
            },
        );
        Ok(())
    }

    #[expect(
        clippy::too_many_lines,
        reason = "draft launch resolves cwd, settings, identity, and async retry capture together"
    )]
    fn launch_draft(&mut self, env: EnvId, origin: LaunchOrigin) -> Result<()> {
        let Some(submission) = self.drafts.begin_new_submission(&env) else {
            let _quit = self.dispatch(Msg::Launched {
                env,
                origin,
                result: Err("empty draft".into()),
            })?;
            return Ok(());
        };
        let revision = submission.revision;
        let thread_id = Some(self.launch_ids.entry(env.clone()).or_default().clone());
        let turn_id = submission.turn_id;
        let prompt = submission.text;
        let attachments = submission.attachments;
        let state = self.fleet.state();
        let (cwd, active_harness) = match launch_target(&self.app, &state, &env) {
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
        let (harness, settings) = self.app.launch_settings(&env, active_harness);
        let fleet = self.fleet.clone();
        let wait = origin == LaunchOrigin::Startup;
        self.spawn_job(
            Some(JobGuard::Launch {
                env: env.clone(),
                origin,
            }),
            async move {
                if wait && let Err(error) = fleet.wait_connected(&env).await {
                    return Done::Launched {
                        env,
                        origin,
                        key: Err(error.to_string()),
                        revision: Some(revision),
                    };
                }
                let request = methods::ThreadLaunch {
                    cwd,
                    parent: None,
                    thread_id,
                    turn_id: Some(turn_id),
                    title: None,
                    worktree_branch: None,
                    harness,
                    settings,
                    prompt: Some(prompt),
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
                    revision: Some(revision),
                }
            },
        );
        Ok(())
    }

    fn launch_new(&mut self, env: EnvId, prompt: String) -> Result<()> {
        let state = self.fleet.state();
        let (cwd, active_harness) = match launch_target(&self.app, &state, &env) {
            Ok(target) => target,
            Err(error) => {
                let _quit = self.dispatch(Msg::Launched {
                    env,
                    origin: LaunchOrigin::NewThread,
                    result: Err(error),
                })?;
                return Ok(());
            }
        };
        let (harness, settings) = self.app.launch_settings(&env, active_harness);
        let fleet = self.fleet.clone();
        self.spawn_job(
            Some(JobGuard::Launch {
                env: env.clone(),
                origin: LaunchOrigin::NewThread,
            }),
            async move {
                let request = methods::ThreadLaunch {
                    cwd,
                    parent: None,
                    thread_id: None,
                    turn_id: None,
                    title: None,
                    worktree_branch: None,
                    harness,
                    settings,
                    prompt: Some(prompt),
                    attachments: Vec::new(),
                };
                let key = fleet
                    .call(&env, request)
                    .await
                    .map(|detail| ThreadKey::new(env.clone(), detail.summary.id))
                    .map_err(|error| error.to_string());
                Done::Launched {
                    env,
                    origin: LaunchOrigin::NewThread,
                    key,
                    revision: None,
                }
            },
        );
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
        let guard_id = request_id_string.clone();
        self.spawn_job(
            Some(JobGuard::Answer {
                key: key.clone(),
                request_id: guard_id,
            }),
            async move {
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
            },
        );
    }

    fn stop(&mut self, key: ThreadKey) {
        let fleet = self.fleet.clone();
        self.spawn_job(None, async move {
            match fleet
                .call(&key.env, methods::ThreadStop { id: key.id.clone() })
                .await
            {
                Ok(()) => Done::Msg(Msg::Refresh),
                Err(error) => Done::Msg(Msg::Notice(format!("stop turn: {error}"))),
            }
        });
    }

    fn older(&mut self, key: ThreadKey) {
        let fleet = self.fleet.clone();
        self.spawn_job(None, async move {
            match fleet.load_older(&key).await {
                Ok(_has_more) => Done::Msg(Msg::Refresh),
                Err(error) => Done::Msg(Msg::Notice(format!("load older: {error}"))),
            }
        });
    }
}
