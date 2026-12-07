//! Which checkout of its project's repository a thread runs in.
//!
//! A thread keeps its project while it moves between the project's own
//! checkout and linked worktrees; its working directory is the same path below
//! whichever checkout root it runs in. Moving never touches files in either
//! checkout and never removes the one left behind.

use std::{path::Path, sync::Arc};

use crate::workspace::StoredId;
use sqlx::SqliteConnection;
use tokio::sync::oneshot;
use viz_protocol::{MoveThread, Moved, ThreadId, Worktree, WorktreeList, WorktreeTarget};

use super::{
    Workspace, git, projects, runs,
    store::{self, Handoff, StoredThread},
    worker::{ThreadMsg, worker_closed},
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

    /// Resolves `target` in `project`'s repository, inheriting the project's
    /// default checkout when it is `None`. `source` is the checkout a new
    /// worktree branches from by default, and `title` names its branch.
    pub(super) async fn place(
        &self,
        project: &str,
        source: &Path,
        target: Option<&WorktreeTarget>,
        title: &str,
    ) -> Result<Placement, Error> {
        let owned = project.to_owned();
        let settings = self
            .db
            .read(async move |db| Ok(projects::StoredProject::require(db, &owned).await?.settings))
            .await?;
        match settings.checkout(target) {
            WorktreeTarget::Local => Ok(Placement {
                checkout: Checkout {
                    cwd: project.to_owned(),
                    worktree: None,
                },
                created: None,
            }),
            WorktreeTarget::Existing { path } => worktree::existing(source, &path).await,
            WorktreeTarget::New { base, branch } => {
                worktree::create(
                    &self.worktrees,
                    source,
                    base.as_deref(),
                    branch.as_deref(),
                    settings.branch_prefix.as_deref(),
                    title,
                )
                .await
            }
        }
    }

    pub(super) async fn list_worktrees(&self, project: &str) -> Result<WorktreeList, Error> {
        let project = project.to_owned();
        let (project, filed) = self
            .db
            .read(async move |db| {
                let project = projects::StoredProject::require(db, &project).await?.path;
                let __sqlx_arg9_0 = project.clone();
                let rows = sqlx::query!(
                    "SELECT id, cwd FROM threads
                     WHERE project = ?1 OR worktree IS NOT NULL ORDER BY id",
                    __sqlx_arg9_0,
                )
                .fetch_all(&mut *db)
                .await?;
                let mut filed = Vec::with_capacity(rows.len());
                for row in rows {
                    filed.push((ThreadId::from_stored(&row.id)?, row.cwd));
                }
                Ok((project, filed))
            })
            .await?;
        let listed = worktree::list(Path::new(&project)).await?;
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
        db: &mut SqliteConnection,
        path: &str,
        except: Option<ThreadId>,
    ) -> Result<(), Error> {
        // `/` sorts just before `0`, so the range holds every path below
        // `path`.
        let __sqlx_arg10_0 = path;
        let __sqlx_arg10_1 = except.map(StoredId::stored);
        let user: Option<Vec<u8>> = sqlx::query_scalar!(
            "SELECT id FROM threads
             WHERE (worktree = ?1 OR cwd = ?1 OR (cwd >= ?1 || '/' AND cwd < ?1 || '0'))
               AND (?2 IS NULL OR id <> ?2)
             LIMIT 1",
            __sqlx_arg10_0,
            __sqlx_arg10_1,
        )
        .fetch_optional(db)
        .await?;
        let user = match user {
            Some(user) => Some(ThreadId::from_stored(&user)?),
            None => None,
        };
        Ok(placement::removable(path, user)?)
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
                let unused = path.clone();
                workspace
                    .db
                    .write(async move |tx| {
                        Self::require_unused(tx, &unused, None).await?;
                        git::reserve_removal(tx, &unused, force).await
                    })
                    .await?;
                let prepared = async {
                    let token = worktree::prepare_release(&path, force).await?;
                    let armed_path = path.clone();
                    let armed_token = token.clone();
                    workspace
                        .db
                        .write(async move |tx| {
                            git::arm_removal(tx, &armed_path, &armed_token).await
                        })
                        .await?;
                    Ok::<_, Error>(token)
                }
                .await;
                match prepared {
                    Ok(token) => workspace.finish_removal(&path, &token, force).await,
                    Err(error) => {
                        workspace.clear_removal(&path).await?;
                        Err(error)
                    }
                }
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
            .read(async move |db| {
                let record = StoredThread::require(db, thread).await?;
                runs::require_idle(db, thread).await?;
                let title = record.title.clone();
                Ok((record.into_binding(), title))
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
                    .place(&project, Path::new(&source), Some(&args.worktree), &title)
                    .await?;
                if placement.checkout == binding.checkout {
                    return workspace.moved(thread).await;
                }
                let result = workspace.rebind(thread, binding, placement.clone()).await;
                if result.is_err() {
                    worktree::discard(&workspace.worktrees, Path::new(&project), &placement).await;
                }
                result?;
                workspace.moved(thread).await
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
        let (reply, result) = oneshot::channel();
        self.db
            .write(async move |tx| {
                store::require_thread(tx, thread).await?;
                tx.after(move || {
                    ws.post(
                        thread,
                        ThreadMsg::Rebind {
                            before: Box::new(before),
                            after: placement,
                            reply,
                        },
                    );
                });
                Ok(())
            })
            .await?;
        result.await.map_err(|_| worker_closed())?
    }

    /// Only the session owner may change the binding while the thread is idle.
    pub(super) async fn apply_checkout(
        self: &Arc<Self>,
        thread: ThreadId,
        before: &store::Binding,
        placement: &Placement,
    ) -> Result<(), Error> {
        let dest = placement
            .checkout
            .worktree
            .as_deref()
            .unwrap_or(&placement.checkout.cwd);
        // Placement was resolved before waiting for the session owner.
        tokio::fs::metadata(dest).await?;
        let expected_checkout = before.checkout.clone();
        let next_checkout = placement.checkout.clone();
        let ws = Arc::clone(self);
        self.db
            .write(async move |tx| {
                let current = StoredThread::require(tx, thread).await?.into_binding();
                if current.checkout != expected_checkout {
                    return Err(threads::Rejection::Moved.into());
                }
                runs::require_idle(tx, thread).await?;
                if git::thread_checkout_removing(tx, thread).await? {
                    return Err(viz_git::Error::Busy.into());
                }
                git::admit_checkout(tx, &next_checkout).await?;
                let prompted = runs::has_history(tx, thread).await?;
                let mut session = current.session;
                session.handoff = threads::handoff(prompted, session.handoff, || Handoff::Moved {
                    from: current.checkout.cwd,
                });
                session.session_id = None;
                let __sqlx_arg11_0 = thread.stored();
                let __sqlx_arg11_1 = next_checkout.cwd;
                let __sqlx_arg11_2 = next_checkout.worktree;
                let __sqlx_arg11_3 = store::json(&session)?;
                sqlx::query!(
                    "UPDATE threads SET cwd = ?2, worktree = ?3, setup_failure = NULL,
                        session = ?4
                     WHERE id = ?1",
                    __sqlx_arg11_0,
                    __sqlx_arg11_1,
                    __sqlx_arg11_2,
                    __sqlx_arg11_3,
                )
                .execute(&mut **tx)
                .await?;
                tx.after(move || ws.relist(thread));
                Ok(())
            })
            .await
    }

    async fn moved(&self, thread: ThreadId) -> Result<Moved, Error> {
        self.db
            .read(async move |db| {
                let thread = StoredThread::require(db, thread).await?;
                Ok(Moved {
                    worktree: thread.worktree(),
                    cwd: thread.cwd,
                })
            })
            .await
    }
}
