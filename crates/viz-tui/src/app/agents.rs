//! The current thread's subagents, their commands, and status reports.

use std::collections::{BTreeMap, HashSet};

use ratatui::text::{Line, Span};
use viz_client::protocol::{CancelChild, ThreadId};
pub use viz_transcript::present::AgentStanding as Standing;
use viz_transcript::present::delegation_preview;

use super::{App, Choice, Effect, Job};
use crate::{
    osc,
    picker::{Item, Picker, truncate},
    theme,
};

const fn report(standing: Standing) -> osc::State {
    match standing {
        Standing::Queued | Standing::Working => osc::State::Working,
        Standing::Question => osc::State::Blocked(osc::Blocked::Question),
        Standing::Done => osc::State::Done,
        Standing::Failed => osc::State::Error,
        Standing::Stopped => osc::State::Idle,
    }
}

/// A child of the current thread, including ones queued on a peer.
#[derive(Debug, Clone)]
pub struct Agent {
    /// A stable id, also its OSC 7501 record id.
    pub key: String,
    pub title: String,
    pub standing: Standing,
    /// The thread to open, when it runs in this environment.
    pub thread: Option<ThreadId>,
    pub id: ThreadId,
    /// Whether the origin tracks this child's delegated run.
    pub delegated: bool,
    /// The environment it runs in, when another.
    pub environment: Option<String>,
    /// The first line of its result or error.
    pub outcome: Option<String>,
}

impl App {
    /// Children of this thread, including peer children tracked by the origin.
    pub fn agents(&self) -> Vec<Agent> {
        let (Some(id), Some(workspace)) = (self.thread, &self.workspace) else {
            return Vec::new();
        };
        let here = |environment: Option<&str>| {
            environment.is_none_or(|environment| environment == self.ctx.environment)
        };
        let summary = |thread: ThreadId| workspace.summary(thread);
        let mut covered = HashSet::new();
        let mut agents: Vec<Agent> = workspace
            .delegated()
            .iter()
            .filter(|task| task.parent == id)
            .map(|task| {
                let local = here(Some(&task.environment));
                let thread = task.open_thread().filter(|_| local && task.reachable);
                covered.extend(thread);
                Agent {
                    key: record_id(task.id.as_uuid().as_u128()),
                    title: task.title.clone(),
                    standing: Standing::for_child(task, thread.and_then(summary)),
                    thread,
                    id: task.id,
                    delegated: true,
                    environment: (!local).then(|| task.environment.clone()),
                    outcome: delegation_preview(task).map(str::to_owned),
                }
            })
            .collect();
        agents.extend(
            workspace
                .children(id, Some(&self.ctx.environment))
                .filter(|child| !covered.contains(&child.id))
                .map(|child| Agent {
                    key: record_id(child.id.as_uuid().as_u128()),
                    title: child.title.clone(),
                    standing: Standing::for_thread(child),
                    thread: Some(child.id),
                    id: child.id,
                    delegated: false,
                    environment: None,
                    outcome: None,
                }),
        );
        agents
    }

    /// Subagents still running or waiting.
    pub fn active_agents(&self) -> usize {
        self.agents()
            .iter()
            .filter(|agent| agent.standing.active())
            .count()
    }

    pub(super) fn open_agents(&mut self) {
        let agents = self.agents();
        if agents.is_empty() {
            self.flash("This thread has no subagents");
            return;
        }
        let items = agents
            .into_iter()
            .map(|agent| {
                let detail = [
                    Some(agent.standing.label(false).to_owned()),
                    agent
                        .environment
                        .as_ref()
                        .map(|environment| format!("on {environment}")),
                    agent
                        .outcome
                        .as_deref()
                        .map(|outcome| truncate(outcome, 80)),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · ");
                let value = agent
                    .thread
                    .map_or(Choice::ChildThread(agent.id), Choice::Thread);
                Item {
                    label: agent.title,
                    detail,
                    preview: None,
                    current: false,
                    value,
                }
            })
            .collect();
        self.pick = Some(Picker::new("Subagents", items));
    }

    /// Lists the running tasks to cancel.
    pub(super) fn open_cancel(&mut self) {
        let items: Vec<Item<Choice>> = self
            .agents()
            .into_iter()
            .filter(|agent| agent.standing.active() && agent.delegated)
            .map(|agent| Item {
                detail: agent.standing.label(false).to_owned(),
                label: agent.title,
                preview: None,
                current: false,
                value: Choice::CancelChild(agent.id),
            })
            .collect();
        if items.is_empty() {
            self.flash("No running subagents to cancel");
            return;
        }
        self.pick = Some(Picker::new("Cancel a subagent", items));
    }

    pub(super) fn cancel_subagent(&mut self, task: ThreadId) {
        self.effects.push(Effect::Job(Job::CancelChild(CancelChild {
            thread: task,
            parent: None,
        })));
        self.flash("Cancelling the subagent…");
    }

    /// Writes a task that cannot be opened here, such as one on another
    /// environment, to scrollback.
    pub(super) fn describe_subagent(&mut self, task: ThreadId) {
        let Some(task) = self
            .workspace
            .as_ref()
            .and_then(|workspace| {
                workspace
                    .delegated()
                    .iter()
                    .find(|candidate| candidate.id == task)
            })
            .cloned()
        else {
            return;
        };
        let standing = Standing::for_child(&task, None);
        let meta = if task.environment == self.ctx.environment {
            format!("  {}", standing.label(false))
        } else {
            format!("  {} · on {}", standing.label(false), task.environment)
        };
        let mut lines = vec![Line::from(vec![
            Span::styled("◆ ", theme::accent()),
            Span::styled(task.title.clone(), theme::bold()),
            Span::styled(meta, theme::dim()),
        ])];
        let body = task.error.as_deref().or(task.result.as_deref());
        lines.extend(body.into_iter().flat_map(str::lines).map(|line| {
            Line::styled(
                format!("  {line}"),
                if task.error.is_some() {
                    theme::error()
                } else {
                    theme::dim()
                },
            )
        }));
        self.say_lines(lines);
    }

    /// Opens the thread that started this one.
    pub(super) fn open_parent(&mut self) {
        match self
            .summary()
            .map(|summary| (summary.parent, summary.parent_environment.clone()))
        {
            Some((Some(parent), environment))
                if environment
                    .as_deref()
                    .is_none_or(|environment| environment == self.ctx.environment) =>
            {
                self.switch_to(parent, None);
            }
            Some((Some(_), Some(environment))) => {
                self.flash(format!("The parent thread runs on {environment}"));
            }
            _ => self.flash("This thread is not a subagent"),
        }
    }

    /// OSC 7501 child records for the subagents that changed. An agent is
    /// reported while active and once when it finishes; agents that finished
    /// before this session are left alone, and records of agents that are
    /// gone, or of another thread's agents, are cleared.
    pub(super) fn agent_reports(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        let agents = self.agents();
        let mut next: BTreeMap<String, osc::State> = BTreeMap::new();
        for agent in &agents {
            let state = report(agent.standing);
            let previous = self.reported_agents.get(&agent.key).copied();
            if !agent.standing.active() && previous.is_none() {
                continue;
            }
            if previous != Some(state) {
                out.push(osc::agent_status(
                    &agent.key,
                    &osc::Status {
                        state,
                        title: Some(agent.title.clone()),
                        message: agent.outcome.clone(),
                    },
                ));
            }
            next.insert(agent.key.clone(), state);
        }
        for gone in self
            .reported_agents
            .keys()
            .filter(|key| !next.contains_key(*key))
        {
            out.push(osc::clear_agent(gone));
        }
        self.reported_agents = next;
        out
    }

    /// Re-emits currently tracked child agent status records, for full redraws
    /// that replay OSC 133 prompt marks.
    pub(super) fn reassert_agent_reports(&self) -> Vec<String> {
        let mut out = Vec::new();
        for agent in self.agents() {
            let Some(&state) = self.reported_agents.get(&agent.key) else {
                continue;
            };
            out.push(osc::agent_status(
                &agent.key,
                &osc::Status {
                    state,
                    title: Some(agent.title),
                    message: agent.outcome,
                },
            ));
        }
        out
    }
}

/// Full 32-hex-character UUID for an OSC 7501 child record id (max 32 chars).
/// Unlike `short()`, which only keeps the top 32 timestamp bits (~65s), this
/// never collides between parallel subagents.
fn record_id(uuid: u128) -> String {
    format!("{uuid:032x}")
}

#[cfg(test)]
mod tests {
    use viz_client::{
        commands::CommandId,
        protocol::{
            Attention, ChildThread, Lifecycle, RunStatus, Shelf, ThreadStatus, ThreadSummary,
            WorkspaceSnapshot,
        },
    };

    use super::*;
    use crate::{
        app::{Context, Settings},
        view,
    };

    fn thread_summary(id: u128, title: &str, parent: Option<ThreadId>) -> ThreadSummary {
        ThreadSummary {
            id: ThreadId::from_u128(id),
            title: title.into(),
            status: ThreadStatus::Idle,
            shelf: Shelf::Active,
            attention: None,
            project: None,
            worktree: None,
            parent,
            parent_environment: None,
            harness: "echo".into(),
            harness_name: "Echo".into(),
            model: None,
            thinking: None,
            last_input_at: None,
            updated_at: 0,
            lifecycle: Lifecycle::default(),
            waiting_on: 0,
        }
    }

    fn task(id: u128, parent: ThreadId, title: &str, status: RunStatus) -> ChildThread {
        ChildThread {
            id: ThreadId::from_u128(id),
            parent,
            environment: "local".into(),
            started: false,
            run: None,
            legacy_task_ids: Vec::new(),
            status,
            reachable: true,
            title: title.into(),
            result: None,
            error: None,
        }
    }

    fn app_with(threads: Vec<ThreadSummary>, delegated: Vec<ChildThread>) -> App {
        let mut app = App::new(
            Context {
                same_host: true,
                hostname: "box".into(),
                environment: "local".into(),
                cwd: "/tmp".into(),
            },
            Settings::default(),
        );
        app.workspace = Some(viz_client::workspace::WorkspaceReplica::from_snapshot(
            1,
            WorkspaceSnapshot {
                projects: Vec::new(),
                threads,
                delegated,
                drafts: Vec::new(),
            },
        ));
        app.take_effects();
        app
    }

    #[test]
    fn lists_tasks_and_uncovered_children_with_waiting_status() {
        let parent = ThreadId::from_u128(1);
        let child_covered = ThreadId::from_u128(2);

        let mut covered_summary = thread_summary(2, "Lint", Some(parent));
        covered_summary.attention = Some(Attention::Question);
        let mut uncovered_summary = thread_summary(3, "Docs", Some(parent));
        uncovered_summary.status = ThreadStatus::Working;
        let mut archived_summary = thread_summary(4, "Old", Some(parent));
        archived_summary.lifecycle.archived = true;

        let mut t1 = task(10, parent, "Lint", RunStatus::Running);
        t1.id = child_covered;
        t1.started = true;
        let mut t_remote = task(11, parent, "Remote build", RunStatus::Completed);
        t_remote.environment = "peer".into();
        t_remote.id = ThreadId::from_u128(99);
        t_remote.started = true;
        t_remote.result = Some("all green\nmore".into());

        let mut app = app_with(
            vec![
                thread_summary(1, "Main", None),
                covered_summary,
                uncovered_summary,
                archived_summary,
            ],
            vec![t1, t_remote],
        );
        app.thread = Some(parent);

        let agents = app.agents();
        assert_eq!(agents.len(), 3);
        assert_eq!(agents[0].title, "Lint");
        assert_eq!(agents[0].standing, Standing::Question);
        assert_eq!(agents[0].thread, Some(child_covered));
        assert_eq!(agents[1].title, "Remote build");
        assert_eq!(agents[1].thread, None);
        assert_eq!(agents[1].environment.as_deref(), Some("peer"));
        assert_eq!(agents[1].outcome.as_deref(), Some("all green"));
        assert_eq!(agents[2].title, "Docs");
        assert_eq!(agents[2].standing, Standing::Working);
        assert_eq!(app.active_agents(), 2);
        assert!(app.animating());
    }

    #[test]
    fn agents_parent_and_cancel_commands_drive_navigation_and_jobs() {
        let parent = ThreadId::from_u128(1);
        let child = ThreadId::from_u128(2);
        let mut t_local = task(10, parent, "Tests", RunStatus::Running);
        t_local.id = child;
        t_local.started = true;
        let mut t_remote = task(11, parent, "Deploy", RunStatus::Failed);
        t_remote.environment = "prod".into();
        t_remote.error = Some("timeout".into());

        let mut app = app_with(
            vec![
                thread_summary(1, "Main", None),
                thread_summary(2, "Tests", Some(parent)),
            ],
            vec![t_local, t_remote],
        );
        app.thread = Some(parent);

        // /agents opens picker; picking the local child switches to it.
        app.run(CommandId::Agents, "");
        let pick = app.pick.take().expect("subagents picker");
        app.chose(pick);
        assert_eq!(app.thread, Some(child));
        assert!(
            app.take_effects()
                .iter()
                .any(|effect| matches!(effect, Effect::Watch(id) if *id == child))
        );

        // /parent returns to the parent thread.
        app.run(CommandId::Parent, "");
        assert_eq!(app.thread, Some(parent));
        app.take_effects();

        // Picking the remote task describes it in the transcript.
        app.transcript.reset();
        app.run(CommandId::Agents, "");
        let mut pick = app.pick.take().expect("subagents picker");
        pick.down();
        app.chose(pick);
        assert_eq!(app.thread, Some(parent));
        let rendered = app.transcript.plain_text(app.options, None);
        assert!(rendered.contains("Deploy"));
        assert!(rendered.contains("on prod"));
        assert!(rendered.contains("timeout"));

        // /cancel offers only active tasks and emits CancelChild.
        app.run(CommandId::Cancel, "");
        let pick = app.pick.take().expect("cancel picker");
        app.chose(pick);
        assert!(app.take_effects().iter().any(|effect| matches!(
            effect,
            Effect::Job(Job::CancelChild(CancelChild { thread: task, .. })) if *task == child
        )));
    }

    #[test]
    fn osc_reports_track_subagent_lifecycle_and_clear_on_switch_or_exit() {
        let parent = ThreadId::from_u128(1);
        let other = ThreadId::from_u128(2);
        let running = task(10, parent, "Tests", RunStatus::Running);
        let already_done = task(11, parent, "Old", RunStatus::Completed);

        let mut app = app_with(
            vec![
                thread_summary(1, "Main", None),
                thread_summary(2, "Other", None),
            ],
            vec![running, already_done],
        );
        app.thread = Some(parent);

        let first = app.reports();
        let active_id = record_id(ThreadId::from_u128(10).as_uuid().as_u128());
        let done_id = record_id(ThreadId::from_u128(11).as_uuid().as_u128());
        assert_eq!(active_id.len(), 32);
        assert_ne!(active_id, done_id);
        assert!(
            first
                .iter()
                .any(|seq| seq.contains(&format!("state=working:id={active_id}")))
        );
        assert!(
            !first.iter().any(|seq| seq.contains(&done_id)),
            "pre-existing finished tasks are not reported"
        );

        // No duplicate reports when nothing changed.
        assert_eq!(app.reports(), Vec::<String>::new());

        // Completion emits done once.
        app.workspace.as_mut().expect("workspace").children_mut()[0].status = RunStatus::Completed;
        let finished = app.reports();
        assert!(
            finished
                .iter()
                .any(|seq| seq.contains(&format!("state=done:id={active_id}")))
        );
        assert_eq!(app.reports(), Vec::<String>::new());

        // Farewell clears reported child records.
        assert!(
            app.farewell()
                .iter()
                .any(|seq| seq == &osc::clear_agent(&active_id))
        );

        // Switching threads clears the previous thread's child records.
        app.switch_to(other, None);
        let switched = app.reports();
        assert!(
            switched
                .iter()
                .any(|seq| seq == &osc::clear_agent(&active_id))
        );
    }

    #[test]
    fn view_shows_active_subagents_and_child_footer() {
        let parent = ThreadId::from_u128(1);
        let child = ThreadId::from_u128(2);
        let mut child_summary = thread_summary(2, "Audit", Some(parent));
        child_summary.attention = Some(Attention::Question);
        let mut t1 = task(10, parent, "Audit", RunStatus::Running);
        t1.id = child;
        t1.started = true;
        let t2 = task(11, parent, "Bench", RunStatus::Running);

        let mut app = app_with(
            vec![thread_summary(1, "Main", None), child_summary],
            vec![t1, t2],
        );
        app.thread = Some(parent);

        let (rows, _) = view::document(&mut app, 100);
        let screen = rows
            .iter()
            .map(crate::terminal::RenderedRow::plain_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(screen.contains("Audit · has a question"));
        assert!(screen.contains("Subagent: Bench"));

        app.thread = Some(child);

        let (rows, _) = view::document(&mut app, 100);
        let screen = rows
            .iter()
            .map(crate::terminal::RenderedRow::plain_text)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(screen.contains("↳ Audit"));
        assert!(screen.contains("subagent (/parent)"));
    }
}
