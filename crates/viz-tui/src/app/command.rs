//! Built-in slash commands.

use ratatui::{
    style::Style,
    text::{Line, Span},
};
use viz_client::{
    commands::CommandId,
    protocol::{GitDiff, GitFileKind, Patch, TriageAction, TriageThread, UpdateThread},
};

use super::{App, Effect, Job};
use crate::{commands, osc, render, theme};

impl App {
    pub(super) fn run(&mut self, command: CommandId, args: &str) {
        match command {
            CommandId::New => self.start_new("── new thread ──"),
            CommandId::Resume => self.open_threads(),
            CommandId::Import => self.open_import(args),
            CommandId::Search => {
                if args.is_empty() {
                    self.flash("Usage: /search <text>");
                } else {
                    self.effects.push(Effect::Job(Job::Search(args.to_owned())));
                }
            }
            CommandId::Model => self.open_models(),
            CommandId::Thinking => self.open_thinking(),
            CommandId::HarnessSettings => self.open_settings(),
            CommandId::Worktree => self.open_worktrees(),
            CommandId::Branch => self.open_branches(),
            CommandId::Attach => self.attach_command(args),
            CommandId::Detach => self.open_detach(),
            CommandId::Queue => self.open_queue(),
            CommandId::Env => self.open_environments(),
            CommandId::Name => self.rename(args),
            CommandId::Session => self.describe(),
            CommandId::Diff => self.diff(),
            CommandId::Agents => self.open_agents(),
            CommandId::Parent => self.open_parent(),
            CommandId::Cancel => self.open_cancel(),
            CommandId::Continue => match self.thread {
                Some(_) if self.working() => self.flash("A turn is already running"),
                Some(thread) => {
                    self.effects
                        .push(Effect::Job(Job::Resume(viz_client::protocol::SendInput {
                            thread,
                            prompt: None,
                            request_id: None,
                        })));
                }
                None => self.flash("Nothing to continue yet"),
            },
            CommandId::Copy => match self.last_answer.clone() {
                Some(answer) => {
                    self.control.push(osc::clipboard(&answer));
                    self.flash("Copied the last answer");
                }
                None => self.flash("Nothing to copy yet"),
            },
            CommandId::Stop => self.stop(),
            CommandId::Settle => self.triage(TriageAction::Settle, "Marked done"),
            CommandId::Archive => {
                if self.thread.is_some() {
                    self.triage(TriageAction::Archive, "Archived");
                    self.start_new("── archived; new thread ──");
                } else {
                    self.flash("Nothing to archive yet");
                }
            }
            CommandId::Delete => self.confirm_delete(),
            CommandId::Hotkeys => {
                let mut lines = vec![Line::styled("Keyboard shortcuts", theme::bold())];
                lines.extend(commands::HOTKEYS.iter().map(|(keys, action)| {
                    Line::from(vec![
                        Span::styled(format!("  {keys:<24}"), theme::accent()),
                        Span::styled((*action).to_owned(), theme::dim()),
                    ])
                }));
                self.say_lines(lines);
            }
            CommandId::Quit => self.effects.push(Effect::Quit),
            // Desktop-only: `commands::parse` never yields these on `TuiSlash`.
            CommandId::NewScratch
            | CommandId::Read
            | CommandId::AddProject
            | CommandId::Projects
            | CommandId::ProjectSettings
            | CommandId::Sidebar
            | CommandId::Inspector => {}
        }
    }

    /// Leaves the current thread for a new one, launched with the next prompt.
    /// The settings chosen for new threads stay.
    pub(crate) fn start_new(&mut self, label: &str) {
        self.leave_draft();
        if self.thread.take().is_some() {
            self.effects.push(Effect::Unwatch);
        }
        self.state = None;
        self.answering = None;
        self.unseen = None;
        self.cost = None;
        self.git = None;
        self.last_answer = None;
        self.settings.title = None;
        self.attachments.clear();
        self.transcript.reset();
        self.reset_screen = true;
        self.say(Line::styled(label.to_owned(), theme::dim()));
        self.load_launch_draft();
    }

    fn triage(&mut self, action: TriageAction, done: &str) {
        let Some(thread) = self.thread else {
            self.flash("Nothing to update yet");
            return;
        };
        self.effects
            .push(Effect::Job(Job::Triage(TriageThread { thread, action })));
        self.flash(done.to_owned());
    }

    /// Lists the checkout's changed files with their line counts.
    fn diff(&mut self) {
        let Some(git) = &self.git else {
            self.flash(if self.thread.is_some() {
                "No Git status for this thread"
            } else {
                "Nothing to show before the thread starts"
            });
            return;
        };
        let changes = &git.changes;
        if changes.is_empty() {
            self.flash("No changes");
            return;
        }
        let total = changes.len();
        let mut lines = vec![Line::from(vec![
            Span::styled(
                format!("{total} changed file{}", if total == 1 { "" } else { "s" }),
                theme::bold(),
            ),
            Span::styled(format!("  +{}", changes.stats.added), theme::added()),
            Span::styled(format!(" -{}", changes.stats.removed), theme::removed()),
        ])];
        let groups = [("Staged", &changes.staged), ("Unstaged", &changes.unstaged)];
        for (heading, files) in groups {
            if files.is_empty() {
                continue;
            }
            lines.push(Line::styled(
                format!("  {heading} ({})", files.len()),
                theme::dim(),
            ));
            for file in files {
                let path = match (&file.old_path, &file.new_path) {
                    (Some(old), Some(new)) if old != new => format!("{old} → {new}"),
                    (_, Some(path)) | (Some(path), None) => path.clone(),
                    (None, None) => continue,
                };
                let (mark, style) = file_mark(file.kind);
                let mut spans = vec![Span::styled(format!("    {mark} "), style), Span::raw(path)];
                if let Some(stats) = file.stats {
                    spans.push(Span::styled(format!("  +{}", stats.added), theme::added()));
                    spans.push(Span::styled(
                        format!(" -{}", stats.removed),
                        theme::removed(),
                    ));
                }
                lines.push(Line::from(spans));
            }
        }
        if changes.incomplete {
            lines.push(Line::styled(
                "  … more changes than viz summarizes",
                theme::dim(),
            ));
        }
        self.say_lines(lines);
        if let Some(thread) = self.thread {
            self.effects.push(Effect::Job(Job::Diff(thread)));
        }
    }

    /// Shows the staged and unstaged patches under the `/diff` summary.
    pub(super) fn show_patches(&mut self, diff: &GitDiff) {
        let groups = [("Staged", &diff.staged), ("Unstaged", &diff.unstaged)];
        let mut lines = Vec::new();
        for (heading, patch) in groups {
            if patch.is_empty() {
                continue;
            }
            if !lines.is_empty() {
                lines.push(Line::default());
            }
            lines.push(Line::styled(format!("  {heading}"), theme::bold()));
            lines.extend(patch.iter().flat_map(render::patch));
        }
        if diff.truncated {
            lines.push(Line::styled(
                "  … the rest is too large to show",
                theme::dim(),
            ));
        }
        self.say_lines(lines);
    }

    pub(super) fn rename(&mut self, title: &str) {
        if title.is_empty() {
            self.flash("Usage: /name <title>");
            return;
        }
        match self.thread {
            Some(thread) => self.effects.push(Effect::Job(Job::Retitle(UpdateThread {
                thread,
                title: Patch::Set(title.to_owned()),
                project: Patch::Keep,
            }))),
            None => self.settings.title = Some(title.to_owned()),
        }
        self.flash(format!("Renamed to “{title}”"));
    }

    pub(super) fn describe(&mut self) {
        let mut rows: Vec<(&str, String)> = vec![("environment", self.ctx.environment.clone())];
        if let Some(thread) = self.thread {
            rows.push(("thread", thread.to_string()));
        }
        if let Some(title) = self.title() {
            rows.push(("title", title.to_owned()));
        }
        if let Some(summary) = self.summary()
            && let Some(parent) = summary.parent
        {
            let local = summary
                .parent_environment
                .as_deref()
                .is_none_or(|environment| environment == self.ctx.environment);
            let label = if local {
                self.workspace
                    .as_ref()
                    .and_then(|workspace| workspace.summary(parent))
                    .map_or_else(|| parent.short(), |thread| thread.title.clone())
            } else {
                format!(
                    "{} · on {}",
                    parent.short(),
                    summary.parent_environment.as_deref().unwrap_or("")
                )
            };
            rows.push(("parent", label));
        }
        let agents = self.agents();
        if !agents.is_empty() {
            let active = agents
                .iter()
                .filter(|agent| agent.standing.active())
                .count();
            let count = if active > 0 {
                format!("{} ({active} active)", agents.len())
            } else {
                agents.len().to_string()
            };
            rows.push(("subagents", count));
        }
        if let Some(state) = &self.state {
            rows.push(("harness", state.harness.clone()));
            rows.push(("directory", state.cwd.clone()));
            if let Some(worktree) = &state.worktree {
                rows.push((
                    "worktree",
                    worktree
                        .branch
                        .clone()
                        .unwrap_or_else(|| worktree.path.clone()),
                ));
            }
            if let Some(usage) = state.usage {
                rows.push((
                    "context",
                    format!(
                        "{} of {}",
                        render::tokens(usage.used),
                        render::tokens(usage.size)
                    ),
                ));
            }
        } else if let Some(project) = &self.settings.project {
            rows.push(("project", project.clone()));
        }
        if let Some(model) = self.current_value(viz_client::protocol::OptionRole::Model) {
            rows.push(("model", model));
        }
        if let Some(cost) = &self.cost {
            rows.push(("cost", format!("{} {}", cost.amount, cost.currency)));
        }
        let lines: Vec<Line<'static>> = rows
            .into_iter()
            .map(|(label, value)| {
                Line::from(vec![
                    Span::styled(format!("{label:<12}"), theme::dim()),
                    Span::raw(value),
                ])
            })
            .collect();
        self.say_lines(lines);
    }
}

/// A status letter and its style for a changed file.
const fn file_mark(kind: GitFileKind) -> (&'static str, Style) {
    match kind {
        GitFileKind::Added => ("A", theme::added()),
        GitFileKind::Untracked => ("?", theme::added()),
        GitFileKind::Deleted => ("D", theme::removed()),
        GitFileKind::Modified => ("M", theme::warning()),
        GitFileKind::Renamed => ("R", theme::warning()),
        GitFileKind::Copied => ("C", theme::warning()),
        GitFileKind::TypeChanged => ("T", theme::warning()),
        GitFileKind::Conflicted => ("U", theme::error()),
        GitFileKind::Other => ("·", theme::dim()),
    }
}
