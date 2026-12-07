use ratatui::{
    style::Style,
    text::{Line, Span},
};
use viz_client::{
    commands::CommandId,
    protocol::{
        GitChanges, GitChangesFile, GitCheckout, GitDiff, GitFileKind, Patch, ReadGitDiff,
        SendInput, TriageAction, TriageThread, UpdateThread,
    },
};

use super::{App, Update};
use crate::{commands, osc, render, theme};

pub(super) fn run(app: &mut App, command: CommandId, args: &str) {
    match command {
        CommandId::New => start_new(app, "── new thread ──"),
        CommandId::Resume => super::options::open_threads(app),
        CommandId::Import => super::options::open_import(app, args),
        CommandId::Search => search(app, args),
        CommandId::Model => super::options::open_models(app),
        CommandId::Thinking => super::options::open_thinking(app),
        CommandId::HarnessSettings => super::options::open_settings(app),
        CommandId::Worktree => super::options::open_worktrees(app),
        CommandId::Branch => super::options::open_branches(app),
        CommandId::Attach => app.attach_command(args),
        CommandId::Detach => super::options::open_detach(app),
        CommandId::Env => super::options::open_environments(app),
        CommandId::Name => rename(app, args),
        CommandId::Session => describe(app),
        CommandId::Diff => diff(app),
        CommandId::Agents => super::agents::open_agents(app),
        CommandId::Parent => super::agents::open_parent(app),
        CommandId::Cancel => super::agents::open_cancel(app),
        CommandId::Continue => continue_run(app),
        CommandId::Copy => copy(app),
        CommandId::Stop => app.stop(),
        CommandId::Settle => triage(app, TriageAction::Settle, "Marked done"),
        CommandId::Archive => archive(app),
        CommandId::Delete => super::options::confirm_delete(app),
        CommandId::Hotkeys => hotkeys(app),
        CommandId::Quit => app.quit = super::Quit::Quit,
        CommandId::NewScratch
        | CommandId::Read
        | CommandId::AddProject
        | CommandId::Projects
        | CommandId::Sidebar
        | CommandId::Inspector => {}
    }
}

pub(super) fn search(app: &mut App, args: &str) {
    if args.is_empty() {
        app.flash("Usage: /search <text>");
    } else {
        app.search_threads(args.to_owned());
    }
}

pub(super) fn continue_run(app: &mut App) {
    match app.thread {
        Some(_) if app.working() => app.flash("A turn is already running"),
        Some(thread) => app.done_request(
            "continue the turn",
            SendInput {
                thread,
                prompt: None,
                request_id: None,
            },
        ),
        None => app.flash("Nothing to continue yet"),
    }
}

pub(super) fn copy(app: &mut App) {
    match app.last_answer.clone() {
        Some(answer) => {
            app.control.push(osc::clipboard(&answer));
            app.flash("Copied the last answer");
        }
        None => app.flash("Nothing to copy yet"),
    }
}

pub(super) fn archive(app: &mut App) {
    if app.thread.is_some() {
        triage(app, TriageAction::Archive, "Archived");
        start_new(app, "── archived; new thread ──");
    } else {
        app.flash("Nothing to archive yet");
    }
}

pub(super) fn hotkeys(app: &mut App) {
    let mut lines = vec![Line::styled("Keyboard shortcuts", theme::bold())];
    lines.extend(commands::HOTKEYS.iter().map(|(keys, action)| {
        Line::from(vec![
            Span::styled(format!("  {keys:<24}"), theme::accent()),
            Span::styled((*action).to_owned(), theme::dim()),
        ])
    }));
    app.say_lines(lines);
}

pub(super) fn start_new(app: &mut App, label: &str) {
    super::draft::leave_draft(app);
    if app.thread.take().is_some() {
        app.handle.unwatch_thread();
        app.handle.unwatch_git();
        app.watch = None;
    }
    app.state = None;
    app.answering = None;
    app.cost = None;
    app.git = None;
    app.last_answer = None;
    app.settings.title = None;
    app.attachments.clear();
    app.transcript.reset();
    app.screen = super::Screen::Reset;
    app.say(Line::styled(label.to_owned(), theme::dim()));
    super::draft::load_launch_draft(app);
}

pub(super) fn triage(app: &mut App, action: TriageAction, done: &str) {
    let Some(thread) = app.thread else {
        app.flash("Nothing to update yet");
        return;
    };
    app.done_request("update the thread", TriageThread { thread, action });
    app.flash(done.to_owned());
}

pub(super) fn diff(app: &mut App) {
    let Some(git) = &app.git else {
        app.flash(if app.thread.is_some() {
            "No Git status for this thread"
        } else {
            "Nothing to show before the thread starts"
        });
        return;
    };
    if git.changes.is_empty() {
        app.flash("No changes");
        return;
    }
    app.say_lines(diff_lines(&git.changes));
    if let Some(thread) = app.thread {
        app.fetch("read the diff", move |client| async move {
            let diff = client
                .request(&ReadGitDiff {
                    checkout: GitCheckout::Thread { thread },
                })
                .await?;
            Ok(Update::Diff { thread, diff })
        });
    }
}

fn diff_lines(changes: &GitChanges) -> Vec<Line<'static>> {
    let total = changes.len();
    let mut lines = vec![Line::from(vec![
        Span::styled(
            format!("{total} changed file{}", if total == 1 { "" } else { "s" }),
            theme::bold(),
        ),
        Span::styled(format!("  +{}", changes.stats.added), theme::added()),
        Span::styled(format!(" -{}", changes.stats.removed), theme::removed()),
    ])];
    for (heading, files) in [("Staged", &changes.staged), ("Unstaged", &changes.unstaged)] {
        if files.is_empty() {
            continue;
        }
        lines.push(Line::styled(
            format!("  {heading} ({})", files.len()),
            theme::dim(),
        ));
        lines.extend(files.iter().filter_map(diff_file));
    }
    if changes.incomplete {
        lines.push(Line::styled(
            "  … more changes than viz summarizes",
            theme::dim(),
        ));
    }
    lines
}

fn diff_file(file: &GitChangesFile) -> Option<Line<'static>> {
    let path = match (&file.old_path, &file.new_path) {
        (Some(old), Some(new)) if old != new => format!("{old} → {new}"),
        (_, Some(path)) | (Some(path), None) => path.clone(),
        (None, None) => return None,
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
    Some(Line::from(spans))
}

pub(super) fn show_patches(app: &mut App, diff: &GitDiff) {
    let mut lines = Vec::new();
    for (heading, patch) in [("Staged", &diff.staged), ("Unstaged", &diff.unstaged)] {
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
    app.say_lines(lines);
}

pub(super) fn rename(app: &mut App, title: &str) {
    if title.is_empty() {
        app.flash("Usage: /name <title>");
        return;
    }
    match app.thread {
        Some(thread) => app.done_request(
            "rename the thread",
            UpdateThread {
                thread,
                title: Patch::Set(title.to_owned()),
                project: Patch::Keep,
            },
        ),
        None => app.settings.title = Some(title.to_owned()),
    }
    app.flash(format!("Renamed to “{title}”"));
}

pub(super) fn describe(app: &mut App) {
    let mut rows: Vec<(&'static str, String)> = vec![("environment", app.ctx.environment.clone())];
    if let Some(thread) = app.thread {
        rows.push(("thread", thread.to_string()));
    }
    if let Some(title) = app.title() {
        rows.push(("title", title.to_owned()));
    }
    rows.extend(describe_parent(app));
    rows.extend(describe_agents(app));
    rows.extend(describe_state(app));
    let lines: Vec<Line<'static>> = rows
        .into_iter()
        .map(|(label, value)| {
            Line::from(vec![
                Span::styled(format!("{label:<12}"), theme::dim()),
                Span::raw(value),
            ])
        })
        .collect();
    app.say_lines(lines);
}

fn describe_parent(app: &App) -> Option<(&'static str, String)> {
    let summary = app.summary()?;
    let parent = summary.parent?;
    let local = summary
        .parent_environment
        .as_deref()
        .is_none_or(|environment| environment == app.ctx.environment);
    let label = if local {
        app.workspace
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
    Some(("parent", label))
}

fn describe_agents(app: &App) -> Option<(&'static str, String)> {
    let agents = super::agents::agents(app);
    if agents.is_empty() {
        return None;
    }
    let active = agents
        .iter()
        .filter(|agent| agent.standing.active())
        .count();
    let count = if active > 0 {
        format!("{} ({active} active)", agents.len())
    } else {
        agents.len().to_string()
    };
    Some(("subagents", count))
}

fn describe_state(app: &App) -> Vec<(&'static str, String)> {
    let mut rows = Vec::new();
    if let Some(state) = &app.state {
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
                    viz_transcript::present::format_tokens(usage.used),
                    viz_transcript::present::format_tokens(usage.size)
                ),
            ));
        }
    } else if let Some(project) = &app.settings.project {
        rows.push(("project", project.clone()));
    }
    if let Some(model) = super::options::current_value(app, viz_client::protocol::OptionRole::Model)
    {
        rows.push(("model", model));
    }
    if let Some(cost) = &app.cost {
        rows.push(("cost", format!("{} {}", cost.amount, cost.currency)));
    }
    rows
}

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
