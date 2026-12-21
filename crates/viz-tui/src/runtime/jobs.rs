//! Side-effect execution and async job completion dispatch.

use anyhow::Result;
use ratatui::backend::Backend;
use viz_app::{
    EnvId, ThreadKey,
    protocol::{
        AttachmentInput, FileEntry, GitBranch, GitWorktree, SendOutcome, ThreadDeleted,
        ThreadSummary, Timer, methods,
    },
};

use super::{
    Runtime,
    startup::{is_connected, launch_target},
};
use crate::{
    Effect, LaunchOrigin, Msg,
    dialog::SearchHitRow,
    effect::MetadataChange,
    images::{AttachmentAsset, AttachmentKey},
    pickers::DraftTarget,
};

pub(super) enum Done {
    Updated,
    Notice(String),
    Opened {
        key: ThreadKey,
        result: Result<(), String>,
    },
    Sent {
        key: ThreadKey,
        revision: u64,
        outcome: Result<SendOutcome, String>,
    },
    Launched {
        env: EnvId,
        origin: LaunchOrigin,
        key: Result<ThreadKey, String>,
        revision: Option<u64>,
    },
    Answered {
        key: ThreadKey,
        request_id: String,
        outcome: Result<(), String>,
    },
    AttachmentLoaded {
        key: AttachmentKey,
        token: u64,
        result: Result<AttachmentAsset, String>,
    },
    BotTimersLoaded {
        env: EnvId,
        bot: String,
        result: Result<Vec<Timer>, String>,
    },
    MentionFiles {
        request_id: u64,
        env: EnvId,
        root: String,
        query: String,
        result: Result<Vec<FileEntry>, String>,
    },
    ThreadUpdated {
        key: ThreadKey,
        result: Result<ThreadSummary, String>,
    },
    HarnessesRefreshed {
        env: EnvId,
        result: Result<(), String>,
    },
    Attached {
        target: DraftTarget,
        result: Result<AttachmentInput, String>,
    },
    SearchResults {
        request_id: u64,
        result: Result<Vec<SearchHitRow>, String>,
    },
    UsageRefreshed {
        result: Result<(), String>,
    },
    MetadataUpdated {
        key: ThreadKey,
        change: MetadataChange,
        result: Result<ThreadSummary, String>,
    },
    ThreadDeleted {
        key: ThreadKey,
        result: Result<ThreadDeleted, String>,
    },
    Forked {
        result: Result<ThreadKey, String>,
    },
    WorktreesLoaded {
        request_id: u64,
        result: Result<Vec<GitWorktree>, String>,
    },
    BranchesLoaded {
        request_id: u64,
        result: Result<Vec<GitBranch>, String>,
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
                Effect::Quit => return Ok(true),
                Effect::Save(text) => self.save(text),
                Effect::Restore => self.restore(),
                Effect::Editor(text) => {
                    let edited = self.editor.edit(&text)?;
                    self.terminal.clear()?;
                    let quit = self.dispatch(match edited {
                        Ok(text) => Msg::Edited(text),
                        Err(error) => Msg::Notice(format!("editor: {error}")),
                    })?;
                    if quit {
                        return Ok(true);
                    }
                }
                Effect::Send(key) => self.send(key)?,
                Effect::Open(key) => self.open(key),
                Effect::Close(key) => self.close(key),
                Effect::CreateEmptyThread(env) => self.launch_empty(env)?,
                Effect::LaunchDraft { env, origin } => self.launch_draft(env, origin)?,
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
                Effect::RefreshUsage { envs } => self.refresh_usage(envs),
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
                Effect::LoadHistory { key, entry_seq } => self.load_history(key, entry_seq),
                Effect::LaunchNew { env, prompt } => self.launch_new(env, prompt)?,
            }
        }
        Ok(false)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one completion dispatcher translates every typed job result"
    )]
    pub(super) fn completed(&mut self, done: Done) -> Result<()> {
        match done {
            Done::Updated => {}
            Done::Notice(text) => self.app.notice = text,
            Done::Opened { key, result } => match result {
                Ok(()) => {
                    if !self.desired.contains(&key) {
                        self.close(key);
                    }
                }
                Err(error) => {
                    if self.desired.contains(&key) {
                        self.app.notice = format!("open thread: {error}");
                    }
                }
            },
            Done::Sent {
                key,
                revision,
                outcome,
            } => {
                if outcome.is_ok() && self.drafts.ack_submission(&key, revision) {
                    if self.app.active() == Some(&key) {
                        self.restore();
                    }
                    self.persist();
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
                            self.persist();
                        }
                        if revision.is_some() {
                            self.launch_ids.remove(&env);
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
            Done::Answered {
                key,
                request_id,
                outcome,
            } => {
                let _quit = self.dispatch(Msg::Answered {
                    key,
                    request_id,
                    outcome,
                })?;
            }
            Done::AttachmentLoaded { key, token, result } => {
                self.complete_attachment(key, token, result);
            }
            Done::BotTimersLoaded { env, bot, result } => {
                let _quit = self.dispatch(Msg::BotTimersLoaded { env, bot, result })?;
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
            Done::ThreadUpdated { key, result } => {
                let _quit = self.dispatch(Msg::ThreadUpdated { key, result })?;
            }
            Done::HarnessesRefreshed { env, result } => {
                let _quit = self.dispatch(Msg::HarnessesRefreshed { env, result })?;
            }
            Done::Attached { target, result } => {
                self.complete_attached(&target, result);
            }
            Done::SearchResults { request_id, result } => {
                self.complete_search(request_id, result)?;
            }
            Done::UsageRefreshed { result } => {
                let _quit = self.dispatch(Msg::UsageRefreshed { result })?;
            }
            Done::MetadataUpdated {
                key,
                change,
                result,
            } => {
                let _quit = self.dispatch(Msg::MetadataUpdated {
                    key,
                    change,
                    result,
                })?;
            }
            Done::ThreadDeleted { key, result } => {
                let _quit = self.dispatch(Msg::ThreadDeleted { key, result })?;
            }
            Done::Forked { result } => {
                let _quit = self.dispatch(Msg::Forked { result })?;
            }
            Done::WorktreesLoaded { request_id, result } => {
                let _quit = self.dispatch(Msg::WorktreesLoaded { request_id, result })?;
            }
            Done::BranchesLoaded { request_id, result } => {
                let _quit = self.dispatch(Msg::BranchesLoaded { request_id, result })?;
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
            self.launch_ids.remove(&env);
            let _revision = self.drafts.set_new_text(&env, text);
        }
        self.persist();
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
        let prompt = submission.into_prompt_submission(key.id.clone());
        let fleet = self.fleet.clone();
        let env = key.env.clone();
        self.jobs.spawn(async move {
            let outcome = fleet
                .send(&env, prompt)
                .await
                .map_err(|error| error.to_string());
            Done::Sent {
                key,
                revision,
                outcome,
            }
        });
        Ok(())
    }

    fn open(&mut self, key: ThreadKey) {
        self.desired.insert(key.clone());
        self.clear_attachment_failures(&key);
        let fleet = self.fleet.clone();
        let wait = self.handoff && !is_connected(&self.fleet, &key.env);
        self.jobs.spawn(async move {
            if wait && let Err(error) = fleet.wait_connected(&key.env).await {
                return Done::Opened {
                    key,
                    result: Err(error.to_string()),
                };
            }
            let result = fleet
                .open_thread(&key)
                .await
                .map_err(|error| error.to_string());
            Done::Opened { key, result }
        });
    }

    fn close(&mut self, key: ThreadKey) {
        self.desired.remove(&key);
        self.cancel_attachment_thread(&key);
        let fleet = self.fleet.clone();
        self.jobs.spawn(async move {
            let _result = fleet.close_thread(&key).await;
            Done::Updated
        });
    }

    fn launch_empty(&mut self, env: EnvId) -> Result<()> {
        let state = self.fleet.state();
        let (cwd, active_harness) = launch_target(&self.app, &state)?;
        let (harness, settings) = self.app.launch_settings(&env, active_harness);
        let fleet = self.fleet.clone();
        self.jobs.spawn(async move {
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
        });
        Ok(())
    }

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
        let (cwd, active_harness) = launch_target(&self.app, &state)?;
        let (harness, settings) = self.app.launch_settings(&env, active_harness);
        let fleet = self.fleet.clone();
        let wait = origin == LaunchOrigin::Startup;
        self.jobs.spawn(async move {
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
        });
        Ok(())
    }

    fn launch_new(&mut self, env: EnvId, prompt: String) -> Result<()> {
        let state = self.fleet.state();
        let (cwd, active_harness) = launch_target(&self.app, &state)?;
        let (harness, settings) = self.app.launch_settings(&env, active_harness);
        let fleet = self.fleet.clone();
        self.jobs.spawn(async move {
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
        self.jobs.spawn(async move {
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
            Done::Answered {
                key,
                request_id: request_id_string,
                outcome,
            }
        });
    }

    fn stop(&mut self, key: ThreadKey) {
        let fleet = self.fleet.clone();
        self.jobs.spawn(async move {
            match fleet
                .call(&key.env, methods::ThreadStop { id: key.id.clone() })
                .await
            {
                Ok(()) => Done::Updated,
                Err(error) => Done::Notice(format!("stop turn: {error}")),
            }
        });
    }

    fn older(&mut self, key: ThreadKey) {
        let fleet = self.fleet.clone();
        self.jobs.spawn(async move {
            match fleet.load_older(&key).await {
                Ok(_has_more) => Done::Updated,
                Err(error) => Done::Notice(format!("load older: {error}")),
            }
        });
    }
}
