//! Which checkout of its project's repository a thread runs in.
//!
//! A thread keeps its project while it moves between the project's own
//! checkout and linked worktrees; its working directory is the same path below
//! whichever checkout root it runs in. Moving never touches files in either
//! checkout and never removes the one left behind.

use std::{path::Path, sync::Arc};

use viz_protocol::{MoveThread, Moved, ThreadId, Worktree, WorktreeList, WorktreeTarget};

use super::{
    Workspace, runs,
    store::{self, Handoff, StoredThread},
    worktree::{self, Placement},
};
use crate::{
    error::Error,
    workspace::decisions::{
        placement::{self, Checkout, Placed, Site},
        threads,
    },
};

impl Workspace {
    /// Whether a thread's checkout is a place in the project it is filed
    /// under.
    pub(super) async fn within(&self, binding: &store::Binding) -> bool {
        let Some(project) = &binding.project else {
            return false;
        };
        let cwd = &binding.checkout.cwd;
        if cwd == project {
            return true;
        }
        let (here, there) = tokio::join!(worktree::repository(cwd), worktree::repository(project));
        placement::within(
            Site {
                path: cwd,
                repository: here.as_deref(),
            },
            Site {
                path: project,
                repository: there.as_deref(),
            },
        )
    }

    /// Resolves `target` in `project`'s repository. `source` is the checkout
    /// a new worktree branches from by default, and `title` names its branch.
    pub(super) async fn place(
        &self,
        project: &str,
        source: &Path,
        target: &WorktreeTarget,
        title: &str,
    ) -> Result<Placement, Error> {
        match target {
            WorktreeTarget::Local => Ok(Placement {
                checkout: Checkout {
                    cwd: project.to_owned(),
                    worktree: None,
                },
                created: None,
            }),
            WorktreeTarget::Existing { path } => worktree::existing(source, path).await,
            WorktreeTarget::New { base, branch } => {
                let project_owned = project.to_owned();
                let preferences = self
                    .db
                    .orm_read(move |db| {
                        Box::pin(async move {
                            {
                                Ok(store::StoredProject::require(db, &project_owned)
                                    .await?
                                    .settings
                                    .0)
                            }
                        })
                    })
                    .await?;
                worktree::create(
                    &self.worktrees,
                    source,
                    base.as_deref().or(preferences.base_branch.as_deref()),
                    branch.as_deref(),
                    preferences.branch_prefix.as_deref(),
                    title,
                )
                .await
            }
        }
    }

    pub(super) async fn list_worktrees(&self, project: &str) -> Result<WorktreeList, Error> {
        let project_owned = project.to_owned();
        let project = self
            .db
            .orm_read(move |db| {
                Box::pin(async move {
                    Ok(store::StoredProject::require(db, &project_owned)
                        .await?
                        .path)
                })
            })
            .await?;
        let listed = worktree::list(Path::new(&project)).await?;
        let project_for_query = project.clone();
        let filed: Vec<(ThreadId, String)> = self
            .db
            .orm_read(move |db| {
                Box::pin(async move {
                    let fields = StoredThread::fields();
                    StoredThread::filter(
                        fields
                            .project()
                            .eq(project_for_query)
                            .or(fields.worktree().is_some()),
                    )
                    .order_by(fields.id().asc())
                    .select((fields.id(), fields.cwd()))
                    .exec(db)
                    .await?
                    .into_iter()
                    .map(|(id, cwd)| {
                        let id = uuid::Uuid::from_slice(&id).map_err(Error::corrupt)?;
                        Ok((ThreadId::from_uuid(id), cwd))
                    })
                    .collect()
                })
            })
            .await?;
        let mut by_checkout = std::collections::HashMap::<String, Vec<ThreadId>>::new();
        let mut resolved = std::collections::HashMap::new();
        for (thread, cwd) in filed {
            let root = match resolved.entry(cwd) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let repo =
                        viz_git::Repository::discover(Path::new(entry.key()), &self.closing).await;
                    let checkout = repo.ok().and_then(|repo| {
                        repo.identity()
                            .checkout
                            .as_deref()
                            .and_then(Path::to_str)
                            .map(str::to_owned)
                    });
                    entry.insert(checkout)
                }
            };
            if let Some(path) = root {
                by_checkout.entry(path.clone()).or_default().push(thread);
            }
        }
        let mut worktrees = Vec::with_capacity(listed.len());
        for checkout in listed {
            let threads = by_checkout.remove(&checkout.path).unwrap_or_default();
            worktrees.push(Worktree {
                managed: !checkout.main && worktree::managed(&self.worktrees, &checkout.path).await,
                path: checkout.path,
                branch: checkout.branch,
                main: checkout.main,
                threads,
            });
        }
        Ok(WorktreeList { worktrees })
    }

    /// Checks that no thread other than `except` runs in `path`.
    /// Uses a binary range for descendants whose paths begin with `path/`.
    pub(super) async fn require_unused(
        db: &mut dyn toasty::Executor,
        path: &str,
        except: Option<ThreadId>,
    ) -> Result<(), Error> {
        let fields = store::StoredThread::fields();
        let mut query = store::StoredThread::filter(
            fields
                .worktree()
                .eq(Some(path.to_owned()))
                .or(fields.cwd().eq(path))
                .or(fields
                    .cwd()
                    .ge(format!("{path}/"))
                    .and(fields.cwd().lt(format!("{path}0")))),
        );
        if let Some(except) = except {
            query = query.filter(fields.id().ne(except.as_uuid().as_bytes().to_vec()));
        }
        let user = query
            .select(fields.id())
            .first()
            .exec(db)
            .await?
            .map(|id| uuid::Uuid::from_slice(&id).map(ThreadId::from_uuid))
            .transpose()
            .map_err(Error::corrupt)?;
        Ok(placement::removable(path, true, user)?)
    }

    pub(super) async fn remove_worktree(
        self: &Arc<Self>,
        path: &str,
        force: bool,
    ) -> Result<(), Error> {
        let workspace = Arc::clone(self);
        let path = path.to_owned();
        self.jobs
            .spawn(async move {
                if !worktree::managed(&workspace.worktrees, &path).await {
                    return Err(placement::Rejection::Unmanaged(path).into());
                }
                let path_for_write = path.clone();
                let ws = Arc::clone(&workspace);
                let reservation = workspace
                    .db
                    .orm_write(async move |mut db| {
                        Self::require_unused(&mut db, &path_for_write, None).await?;
                        ws.reserve(Path::new(&path_for_write))
                    })
                    .await?;
                let result = worktree::remove(&workspace.worktrees, &path, force).await;
                drop(reservation);
                result?;
                workspace.changed(None);
                Ok(())
            })
            .await
            .map_err(viz_git::Error::from)?
    }

    /// Moves an idle thread. Its harness stops; the next run starts a new
    /// session in the new directory (see [`store::SavedSession::handoff`]).
    /// Placement and rebinding run as a tracked job so a new worktree is
    /// either bound or discarded even if the caller stops waiting.
    pub(super) async fn move_thread(self: &Arc<Self>, args: MoveThread) -> Result<Moved, Error> {
        let thread = args.thread;
        let (binding, title) = self
            .db
            .orm_snapshot(move |tx| {
                Box::pin(async move {
                    let record = StoredThread::require(tx, thread).await?;
                    runs::require_idle(tx, thread).await?;
                    let title = record.title.clone();
                    Ok((record.into_binding()?, title))
                })
            })
            .await?;
        let project = binding
            .project
            .clone()
            .ok_or(threads::Rejection::NoProject)?;
        let source = Placed {
            project: Some(&project),
            checkout: &binding.checkout,
            within: self.within(&binding).await,
        }
        .source(&project)
        .to_owned();
        let workspace = Arc::clone(self);
        self.jobs
            .spawn(async move {
                let placement = workspace
                    .place(&project, Path::new(&source), &args.worktree, &title)
                    .await?;
                if placement.checkout == binding.checkout {
                    return Ok(moved(placement.checkout).await);
                }
                let result = workspace.rebind(thread, binding, placement.clone()).await;
                if result.is_err() {
                    worktree::discard(&workspace.worktrees, Path::new(&project), &placement).await;
                }
                result?;
                Ok(moved(placement.checkout).await)
            })
            .await
            .map_err(viz_git::Error::from)?
    }

    async fn rebind(
        self: &Arc<Self>,
        thread: ThreadId,
        before: store::Binding,
        placement: Placement,
    ) -> Result<(), Error> {
        let ws = Arc::clone(self);
        let driver = self
            .db
            .orm_write(async move |mut db| {
                store::StoredThread::require(&mut db, thread).await?;
                ws.driver(thread)
            })
            .await?;
        driver.rebind(before, placement).await
    }

    /// Only the session owner may change the binding while the thread is idle.
    pub(super) async fn apply_checkout(
        self: &Arc<Self>,
        thread: ThreadId,
        before: &store::Binding,
        placement: &Placement,
    ) -> Result<(), Error> {
        let dest = Path::new(
            placement
                .checkout
                .worktree
                .as_deref()
                .unwrap_or(&placement.checkout.cwd),
        );
        let canonical = tokio::fs::canonicalize(dest).await?;
        let expected_checkout = before.checkout.clone();
        let next_checkout = placement.checkout.clone();
        let reservations = Arc::clone(&self.reservations);
        self.write_and_publish(
            move |tx| {
                Box::pin(async move {
                    let current = StoredThread::require(tx, thread).await?.into_binding()?;
                    if current.checkout != expected_checkout {
                        return Err(threads::Rejection::Moved.into());
                    }
                    runs::require_idle(tx, thread).await?;
                    if reservations.removing(&canonical) {
                        return Err(viz_git::Error::Busy.into());
                    }
                    reservations.admit_checkout(&next_checkout)?;
                    let prompted = runs::has_history(tx, thread).await?;
                    let mut session = current.session;
                    session.handoff =
                        threads::handoff(prompted, session.handoff, || Handoff::Moved {
                            from: current.checkout.cwd,
                        });
                    session.session_id = None;
                    StoredThread::filter_by_id(thread.as_uuid().as_bytes().to_vec())
                        .update()
                        .cwd(next_checkout.cwd)
                        .worktree(next_checkout.worktree)
                        .setup_failed(false)
                        .session(store::json(&session)?)
                        .exec(tx)
                        .await?;
                    Ok(())
                })
            },
            move |ws, ()| ws.relist(thread),
        )
        .await
    }
}

async fn moved(checkout: Checkout) -> Moved {
    let worktree = store::thread_worktree(checkout.worktree).await;
    Moved {
        worktree,
        cwd: checkout.cwd,
    }
}
