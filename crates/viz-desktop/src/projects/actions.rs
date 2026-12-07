//! Direct project palette navigation, folder picker, and RPC actions on
//! [`Desktop`].

use std::time::Duration;

use rune::Tx;
use viz_client::protocol::{
    BrowseFolders, CreateProject, ImportSession, ListHarnessSessions, Project,
};

use crate::{
    app::Desktop,
    state::{
        Model,
        projects::{PagePhase, ProjectAction, ProjectPage, ProjectReply, ProjectView},
    },
};

const LOOKUP_DELAY: Duration = Duration::from_millis(180);

enum ProjectRequest {
    Browse(BrowseFolders),
    Sessions(ListHarnessSessions),
    Import(ImportSession),
    Add(String),
}

impl Desktop {
    pub(crate) fn project_push(&mut self, view: ProjectView, query: String, tx: &mut Tx) {
        self.model
            .palette
            .pages
            .stack
            .push(ProjectPage::new(view, query));
        self.sync_project_page(false, tx);
        self.refresh_project_page(tx);
        self.finish_mutation(Some(tx), true);
    }

    /// Opens either the native OS folder picker (on local host) or the remote
    /// folder browser palette page.
    pub fn project_pick_folder(&mut self, tx: &mut Tx) {
        if !self.model.connected() {
            return;
        }
        if self.model.connection.live.local_host {
            if self.model.palette.open {
                self.palette_close(Some(tx));
            }
            let scope = self.model.connection.epoch;
            let spawned = self.spawn_blocking(
                move || {
                    rfd::FileDialog::new()
                        .set_title("Choose project folder")
                        .pick_folder()
                },
                move |desktop, tx, path| {
                    if scope == desktop.model.connection.epoch
                        && desktop.model.connected()
                        && let Some(path) = path
                    {
                        desktop.apply_picked_folder(path.to_string_lossy().into_owned(), tx);
                    }
                },
            );
            if !spawned {
                self.show_toast(tx, "Offline", None, crate::ui::Tone::Warning);
            }
        } else {
            if !self.model.palette.open {
                self.palette_open(tx);
                self.model.palette.pages.stack.clear();
            }
            self.project_push(ProjectView::Folders, String::new(), tx);
        }
    }

    pub fn project_back(&mut self, tx: &mut Tx) {
        if page(&self.model).is_some_and(ProjectPage::pending) {
            return;
        }
        if self.model.palette.pages.stack.pop().is_some() {
            self.sync_project_page(true, tx);
            self.finish_mutation(Some(tx), true);
        }
    }

    pub(crate) fn project_query(&mut self, text: String, clock: f64, tx: &mut Tx) {
        let Some(current) = page_mut(&mut self.model) else {
            return;
        };
        current.query = text;
        current.active = None;
        if matches!(current.view, ProjectView::Folders) {
            current.data = None;
            current.error = None;
            current.phase = PagePhase::Debouncing(clock + LOOKUP_DELAY.as_secs_f64());
            tx.wake_after(LOOKUP_DELAY);
        }
        self.finish_mutation(Some(tx), true);
    }

    pub(crate) fn project_poll(&mut self, clock: f64, tx: &mut Tx) {
        self.model.palette.pages.clock = clock;
        if let Some(current) = page_mut(&mut self.model)
            && matches!(current.phase, PagePhase::Debouncing(due) if clock >= due)
        {
            current.phase = PagePhase::Idle;
            self.refresh_project_page(tx);
            self.finish_mutation(Some(tx), true);
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one exhaustive project-action dispatch keeps page transitions ordered"
    )]
    pub fn project_action(&mut self, action: ProjectAction, tx: &mut Tx) {
        let Some(current) = page(&self.model) else {
            return;
        };
        if current.pending() {
            return;
        }
        match action {
            ProjectAction::Push(view, query) => self.project_push(view, query, tx),
            ProjectAction::Browse(path) => {
                if let Some(current) = page_mut(&mut self.model) {
                    current.query = path;
                    current.data = None;
                    current.active = None;
                }
                self.sync_project_page(false, tx);
                self.refresh_project_page(tx);
                self.finish_mutation(Some(tx), true);
            }
            ProjectAction::Hidden => {
                if let Some(page) = page_mut(&mut self.model) {
                    page.show_hidden = !page.show_hidden;
                }
                self.refresh_project_page(tx);
                self.finish_mutation(Some(tx), true);
            }
            ProjectAction::SubmitFolder => {
                let Some(current) = page(&self.model) else {
                    return;
                };
                let (ProjectView::Folders, Some(ProjectReply::Folders(folders))) =
                    (&current.view, &current.data)
                else {
                    return;
                };
                if current.pending() || folders.issue.is_some() {
                    return;
                }
                let path = folders.path.clone();
                self.apply_picked_folder(path, tx);
            }
            ProjectAction::Activate(path) => {
                if let Some(project) = self.model.cache.project(&path).cloned() {
                    self.open_project(&project, tx);
                }
            }
            ProjectAction::Import(args) => {
                self.send_project_request(ProjectRequest::Import(args), tx);
                self.finish_mutation(Some(tx), true);
            }
            ProjectAction::Open(thread) => {
                self.palette_close(Some(tx));
                self.select_thread(thread, Some(tx));
            }
            ProjectAction::MoreSessions => {
                if let (
                    ProjectView::Sessions { harness, project },
                    Some(ProjectReply::Sessions(result)),
                ) = (&current.view, &current.data)
                {
                    let req = ListHarnessSessions {
                        harness: harness.clone(),
                        project: project.clone(),
                        cursor: result.next.clone(),
                    };
                    self.send_project_request(ProjectRequest::Sessions(req), tx);
                    self.finish_mutation(Some(tx), true);
                }
            }
            ProjectAction::Switch(environment) => {
                self.palette_close(Some(tx));
                self.open_in_environment(environment, None, Some(tx));
            }
        }
    }

    pub fn project_highlight(&mut self, index: usize, tx: &mut Tx) {
        if let Some(page) = page_mut(&mut self.model) {
            page.active = Some(index);
            tx.scroll_into_view_in("palette-results", format!("project-option-{index}"));
            self.finish_mutation(Some(tx), true);
        }
    }

    fn sync_project_page(&mut self, backwards: bool, tx: &mut Tx) {
        let query = page(&self.model)
            .map_or(&self.model.palette.query, |page| &page.query)
            .clone();
        let pages = &mut self.model.palette.pages;
        pages.revision = pages.revision.wrapping_add(1);
        pages.backwards = backwards;
        self.widgets.palette_query.replace_text(&query);
        tx.focus_when_shown("palette-query", false);
    }

    fn refresh_project_page(&mut self, tx: &mut Tx) {
        let Some(current) = page(&self.model) else {
            return;
        };
        let command = match &current.view {
            ProjectView::Folders => ProjectRequest::Browse(BrowseFolders {
                path: (!current.query.is_empty()).then(|| current.query.clone()),
                project: current
                    .query
                    .starts_with('.')
                    .then(|| self.model.project_path())
                    .flatten()
                    .map(str::to_owned),
                show_hidden: current.show_hidden,
            }),
            ProjectView::Sessions { harness, project } => {
                ProjectRequest::Sessions(ListHarnessSessions {
                    harness: harness.clone(),
                    project: project.clone(),
                    cursor: None,
                })
            }
            ProjectView::Projects | ProjectView::Harnesses | ProjectView::Environments => return,
        };
        self.send_project_request(command, tx);
    }

    fn apply_picked_folder(&mut self, path: String, tx: &mut Tx) {
        if let Some(project) = self.model.cache.project(&path).cloned() {
            self.open_project(&project, tx);
        } else {
            self.send_project_request(ProjectRequest::Add(path), tx);
        }
        self.finish_mutation(Some(tx), false);
    }

    fn send_project_request(&mut self, command: ProjectRequest, tx: &mut Tx) {
        let ticket = self.model.tickets.next();
        let pages = &mut self.model.palette.pages;
        if let Some(page) = pages.stack.last_mut() {
            let write = !matches!(
                command,
                ProjectRequest::Browse(_) | ProjectRequest::Sessions(_)
            );
            page.phase = PagePhase::Request { ticket, write };
            page.error = None;
        } else {
            pages.request = Some(ticket);
        }
        let sent = self.spawn_rpc(
            move |live| async move {
                let env = live.environment.clone();
                let res = execute_project_request(&live.client, command)
                    .await
                    .map_err(|err| viz_client::report(&err));
                (env, res)
            },
            move |desktop, tx, (env, res)| {
                if desktop.model.connection.environment.as_deref() == Some(env.as_str()) {
                    desktop.on_project_reply(ticket, res, tx);
                }
            },
        );
        if !sent {
            self.on_project_reply(ticket, Err("The server is offline.".into()), tx);
        }
    }

    fn on_project_reply(
        &mut self,
        request: crate::state::Ticket,
        result: Result<ProjectReply, String>,
        tx: &mut Tx,
    ) {
        let valid = if let Some(current) = page_mut(&mut self.model).filter(
            |page| matches!(page.phase, PagePhase::Request { ticket, .. } if ticket == request),
        ) {
            current.phase = PagePhase::Idle;
            true
        } else {
            self.model.palette.pages.stack.is_empty()
                && Some(request) == self.model.palette.pages.request
                && self.model.palette.pages.request.take().is_some()
        };
        if !valid {
            return;
        }
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                if let Some(current) = page_mut(&mut self.model) {
                    current.error = Some(error);
                } else {
                    self.show_toast(
                        tx,
                        "Project request failed",
                        Some(error),
                        crate::ui::Tone::Danger,
                    );
                }
                return;
            }
        };
        match result {
            ProjectReply::Added(project) => {
                tx.animated();
                self.open_project(&project, tx);
            }
            ProjectReply::Imported(thread) => {
                tx.animated();
                self.palette_close(Some(tx));
                self.select_thread(thread, Some(tx));
            }
            ProjectReply::Sessions(reply) => merge_sessions(&mut self.model, reply),
            result @ ProjectReply::Folders(_) => {
                if let Some(page) = page_mut(&mut self.model) {
                    page.data = Some(result);
                }
            }
        }
    }

    pub(crate) fn open_project(&mut self, project: &Project, tx: &mut Tx) {
        self.palette_close(Some(tx));
        if let Some(draft) = self.model.editable_launch() {
            draft.set_project(Some(project));
            tx.focus("draft", false);
            self.sync_open_draft();
            return;
        }
        let thread = self
            .model
            .cache
            .threads()
            .find(|thread| {
                thread.project.as_deref() == Some(project.path.as_str())
                    && !thread.lifecycle.archived
            })
            .map(|thread| thread.id);
        if let Some(thread) = thread {
            self.select_thread(thread, Some(tx));
        } else {
            self.sidebar_new_thread_in(Some(project.path.as_str()), None, tx);
        }
    }
}

pub fn page(model: &Model) -> Option<&ProjectPage> {
    model.palette.pages.stack.last()
}

fn page_mut(model: &mut Model) -> Option<&mut ProjectPage> {
    model.palette.pages.stack.last_mut()
}

fn merge_sessions(model: &mut Model, mut reply: viz_client::protocol::HarnessSessions) {
    if let Some(page) = page_mut(model) {
        if let Some(ProjectReply::Sessions(previous)) = &mut page.data {
            previous
                .sessions
                .retain(|session| !reply.sessions.iter().any(|next| next.id == session.id));
            previous.sessions.append(&mut reply.sessions);
            previous.next = reply.next;
        } else {
            page.data = Some(ProjectReply::Sessions(reply));
        }
    }
}

async fn execute_project_request(
    client: &viz_client::Client,
    command: ProjectRequest,
) -> Result<ProjectReply, viz_client::Error> {
    let reply = match command {
        ProjectRequest::Browse(args) => ProjectReply::Folders(client.request(&args).await?),
        ProjectRequest::Sessions(args) => ProjectReply::Sessions(client.request(&args).await?),
        ProjectRequest::Import(args) => ProjectReply::Imported(client.request(&args).await?.thread),
        ProjectRequest::Add(path) => ProjectReply::Added(
            client
                .request(&CreateProject { path, name: None })
                .await?
                .project,
        ),
    };
    Ok(reply)
}
