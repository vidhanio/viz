//! Right Context Panel view model projected from `FleetState`.

use std::collections::BTreeMap;

use viz_client::{EnvId, FleetState, ThreadKey, short_thread_id};
use viz_protocol::{
    EntryData, HarnessInfo, HarnessOption, HarnessPresence, HarnessProbeState, Knowledge,
    OptionChoice, PlanEntry, PlanStatus, ThreadRef, ThreadSettings, ThreadStatus, Timer,
    TurnOutcome, TurnSummary, Usage,
};

/// One child subagent shown in the context panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentSummary {
    /// Child thread key, including its environment.
    pub key: ThreadKey,
    /// Display title, falling back to the short thread id.
    pub title: String,
    /// Current live status of the child.
    pub status: ThreadStatus,
    /// `@env` badge when the child lives in a different environment.
    pub env_badge: Option<String>,
}

/// Context-window, token, and session cost usage.
#[derive(Debug, Clone, PartialEq)]
pub struct ContextUsage {
    /// Context tokens currently occupied in the session.
    pub context_used: Option<u64>,
    /// Maximum context window size.
    pub context_size: Option<u64>,
    /// Ratio `context_used / context_size`, when both are known and the size is
    /// non-zero.
    pub context_ratio: Option<f32>,
    /// Input tokens billed for the latest usage-bearing turn.
    pub input_tokens: Option<u64>,
    /// Output tokens generated in the latest usage-bearing turn.
    pub output_tokens: Option<u64>,
    /// Cached input tokens read in the latest usage-bearing turn.
    pub cached_read_tokens: Option<u64>,
    /// Latest reported cumulative session cost in USD (ACP `UsageUpdate.cost`
    /// is cumulative, not a per-turn delta).
    pub cost_usd: Option<f64>,
}

/// Session settings and live harness state for the active thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionContext {
    /// Selected harness identifier.
    pub harness: Option<String>,
    /// Catalog descriptor for the selected harness, when configured.
    pub harness_info: Option<HarnessInfo>,
    /// Latest catalog probe state for the selected harness.
    pub probe_state: Option<HarnessProbeState>,
    /// Desired thread settings.
    pub settings: ThreadSettings,
    /// Live harness presence.
    pub presence: HarnessPresence,
    /// Live options advertised by the active harness session.
    pub available_options: Vec<HarnessOption>,
    /// What is known about each model's thinking choices.
    pub model_thinking: BTreeMap<String, Knowledge<Vec<OptionChoice>>>,
    /// Managed worktree path, when isolated.
    pub worktree: Option<String>,
}

/// Read-only bot status shown for a bot home thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotContext {
    /// Bot handle.
    pub handle: String,
    /// Bot display name.
    pub name: String,
    /// Whether the bot's Discord DM bridge is connected.
    pub discord_connected: bool,
    /// Home thread key.
    pub home_thread: ThreadKey,
    /// Home folder path (the home thread's working directory).
    pub home_folder: String,
    /// Earliest scheduled timer for this bot, when timers were supplied.
    pub next_timer: Option<Timer>,
}

/// Complete view model for one thread's Context Panel.
#[derive(Debug, Clone, PartialEq)]
pub struct ThreadContext {
    /// Thread key this context describes.
    pub key: ThreadKey,
    /// Live execution status of the thread.
    pub status: ThreadStatus,
    /// Latest plan entries from the transcript.
    pub plan: Vec<PlanEntry>,
    /// Child subagent threads linked across the fleet or task results.
    pub subagents: Vec<SubagentSummary>,
    /// Context/token/cost usage, when the loaded thread has a usage-bearing
    /// turn.
    pub usage: Option<ContextUsage>,
    /// Session settings and live harness presence.
    pub session: SessionContext,
    /// Read-only bot status when this is a bot home thread.
    pub bot: Option<BotContext>,
}

impl ThreadContext {
    /// Projects `key` from `fleet`, optionally folding in `timers` for a bot's
    /// next scheduled run. Returns `None` when the environment or thread is not
    /// present.
    #[expect(
        clippy::too_many_lines,
        reason = "one projection pass keeps every context-panel field together"
    )]
    #[must_use]
    pub fn project(fleet: &FleetState, key: &ThreadKey, timers: &[Timer]) -> Option<Self> {
        let env = fleet.env(&key.env)?;
        let summary = env.workspace.thread_summary(&key.id)?.clone();
        let view = env.workspace.thread(&key.id);
        let live_summary =
            view.map_or_else(|| summary.clone(), |view| view.detail().summary.clone());

        let plan = view
            .and_then(|view| {
                view.entries()
                    .iter()
                    .rev()
                    .find_map(|entry| match &entry.data {
                        EntryData::Plan { entries } => Some(entries.clone()),
                        EntryData::Prompt { .. }
                        | EntryData::Text { .. }
                        | EntryData::Thought { .. }
                        | EntryData::Tool(_)
                        | EntryData::Error { .. }
                        | EntryData::Compaction { .. }
                        | EntryData::TaskResult { .. } => None,
                    })
            })
            .unwrap_or_default();

        let mut subagents: BTreeMap<ThreadKey, SubagentSummary> = BTreeMap::new();
        for child_env in fleet.envs() {
            for child in child_env.workspace.threads() {
                let Some(parent) = &child.parent else {
                    continue;
                };
                if !parent_matches(fleet, parent, key) {
                    continue;
                }
                let child_key = ThreadKey::new(child_env.id.clone(), child.id.clone());
                let status = child_env
                    .workspace
                    .thread(&child.id)
                    .map_or(child.status, |view| view.detail().summary.status);
                let env_badge = (child_env.id != key.env).then(|| format!("@{}", child_env.id));
                subagents.insert(
                    child_key.clone(),
                    SubagentSummary {
                        key: child_key,
                        title: display_title(&child.title, &child.id),
                        status,
                        env_badge,
                    },
                );
            }
        }
        if let Some(view) = view {
            for entry in view.entries() {
                if let EntryData::TaskResult {
                    child,
                    title,
                    status,
                    ..
                } = &entry.data
                {
                    let child_env = fleet
                        .resolve_env(&child.env)
                        .cloned()
                        .or_else(|| EnvId::parse(&child.env).ok())
                        .unwrap_or_else(|| key.env.clone());
                    let child_key = ThreadKey::new(child_env.clone(), child.thread_id.clone());
                    let env_badge = (child_env != key.env).then(|| format!("@{child_env}"));
                    subagents
                        .entry(child_key.clone())
                        .or_insert_with(|| SubagentSummary {
                            key: child_key,
                            title: display_title(title, &child.thread_id),
                            status: outcome_status(*status),
                            env_badge,
                        });
                }
            }
        }

        let usage = view.and_then(context_usage);

        let harness = live_summary
            .harness
            .clone()
            .or_else(|| summary.harness.clone());
        let harness_info = harness.as_deref().and_then(|harness_id| {
            env.workspace
                .harnesses()
                .iter()
                .find(|info| info.id == harness_id)
                .cloned()
        });
        let probe_state = harness_info.as_ref().map(|info| info.probe_state.clone());
        let model_thinking = harness_info
            .as_ref()
            .map(|info| info.model_thinking.clone())
            .unwrap_or_default();
        let presence = view.map_or(HarnessPresence::Closed, |view| view.detail().presence);
        let available_options =
            view.map_or_else(Vec::new, |view| view.detail().available_options.clone());
        let session = SessionContext {
            harness,
            harness_info,
            probe_state,
            settings: live_summary.settings.clone(),
            presence,
            available_options,
            model_thinking,
            worktree: live_summary.worktree.clone(),
        };

        let bot = live_summary.bot.as_deref().map(|handle| {
            let info = env
                .workspace
                .bots()
                .iter()
                .find(|info| info.handle == handle);
            let next_timer = timers
                .iter()
                .filter(|timer| timer.bot == handle)
                .min_by(|left, right| {
                    left.due_at
                        .cmp(&right.due_at)
                        .then_with(|| left.id.cmp(&right.id))
                })
                .cloned();
            BotContext {
                handle: handle.to_owned(),
                name: info.map_or_else(|| handle.to_owned(), |info| info.name.clone()),
                discord_connected: info.is_some_and(|info| info.discord_connected),
                home_thread: ThreadKey::new(key.env.clone(), key.id.clone()),
                home_folder: live_summary.cwd.clone(),
                next_timer,
            }
        });

        Some(Self {
            key: key.clone(),
            status: live_summary.status,
            plan,
            subagents: subagents.into_values().collect(),
            usage,
            session,
            bot,
        })
    }

    /// Number of completed plan steps.
    #[must_use]
    pub fn plan_completed(&self) -> usize {
        self.plan
            .iter()
            .filter(|entry| entry.status == PlanStatus::Completed)
            .count()
    }

    /// Number of plan steps currently in progress.
    #[must_use]
    pub fn plan_in_progress(&self) -> usize {
        self.plan
            .iter()
            .filter(|entry| entry.status == PlanStatus::InProgress)
            .count()
    }

    /// Total number of plan steps.
    #[must_use]
    pub const fn plan_total(&self) -> usize {
        self.plan.len()
    }

    /// Completed and total plan step counts.
    #[must_use]
    pub fn plan_counts(&self) -> (usize, usize) {
        (self.plan_completed(), self.plan_total())
    }
}

fn parent_matches(fleet: &FleetState, parent: &ThreadRef, key: &ThreadKey) -> bool {
    if parent.thread_id != key.id {
        return false;
    }
    fleet
        .resolve_env(&parent.env)
        .is_some_and(|env| env == &key.env)
}

fn display_title(title: &str, id: &viz_protocol::ThreadId) -> String {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        short_thread_id(id)
    } else {
        trimmed.to_owned()
    }
}

const fn outcome_status(outcome: TurnOutcome) -> ThreadStatus {
    match outcome {
        TurnOutcome::Failed => ThreadStatus::Error,
        TurnOutcome::Completed | TurnOutcome::Cancelled | TurnOutcome::Interrupted => {
            ThreadStatus::Idle
        }
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "context-window ratio is a UI proportion; 64-bit token counts fit f32 meters"
)]
fn context_usage(view: &viz_client::ThreadView) -> Option<ContextUsage> {
    let mut turns: Vec<&TurnSummary> = view.turns().iter().collect();
    if let Some(running) = &view.detail().running_turn
        && !turns.iter().any(|turn| turn.id == running.id)
    {
        turns.push(running);
    }
    turns.sort_by_key(|turn| turn.seq);
    let mut latest_usage: Option<&Usage> = None;
    let mut context_used: Option<u64> = None;
    let mut context_size: Option<u64> = None;
    let mut cost_usd: Option<f64> = None;
    for turn in &turns {
        let Some(usage) = turn.usage.as_ref() else {
            continue;
        };
        latest_usage = Some(usage);
        if usage.context_used.is_some() {
            context_used = usage.context_used;
        }
        if usage.context_size.is_some() {
            context_size = usage.context_size;
        }
        if usage.cost_usd.is_some() {
            cost_usd = usage.cost_usd;
        }
    }
    let usage = latest_usage?;
    let context_ratio = match (context_used, context_size) {
        (Some(used), Some(size)) if size > 0 => Some(used as f32 / size as f32),
        _ => None,
    };
    Some(ContextUsage {
        context_used,
        context_size,
        context_ratio,
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
        cached_read_tokens: usage.cached_read_tokens,
        cost_usd,
    })
}
