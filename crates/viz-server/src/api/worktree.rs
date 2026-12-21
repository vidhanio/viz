//! Git worktree and branch RPC handlers.

use std::path::PathBuf;

use viz_git::Repository;
use viz_protocol::{GitBranch, GitTarget, GitWorktree, Response, RpcError};

use super::Rpc;
use crate::files;

impl Rpc {
    pub(super) async fn git_branches(&self, target: GitTarget) -> Result<Response, RpcError> {
        let repo = self.open_repository(&target).await?;
        let branches = repo
            .branches()
            .await
            .map_err(git_error)?
            .into_iter()
            .map(|branch| GitBranch {
                name: branch.name,
                remote: branch.remote,
                current: branch.current,
            })
            .collect();
        Ok(Response::GitBranches { branches })
    }

    pub(super) async fn git_worktrees(&self, target: GitTarget) -> Result<Response, RpcError> {
        let repo = self.open_repository(&target).await?;
        let worktrees = repo
            .worktrees()
            .await
            .map_err(git_error)?
            .into_iter()
            .map(|worktree| GitWorktree {
                path: path_string(&worktree.path),
                branch: worktree.branch,
                main: worktree.main,
                bare: worktree.bare,
            })
            .collect();
        Ok(Response::GitWorktrees { worktrees })
    }

    async fn open_repository(&self, target: &GitTarget) -> Result<Repository, RpcError> {
        let path = match target {
            GitTarget::Thread { thread_id } => {
                PathBuf::from(self.require_thread(thread_id).await?.summary.cwd)
            }
            GitTarget::Path { path } => {
                let path = PathBuf::from(path);
                if !path.is_absolute() {
                    return Err(RpcError::invalid_input("Git paths must be absolute"));
                }
                path
            }
        };
        files::require_directory(&path).await?;
        Repository::open(&path).await.map_err(git_error)
    }
}

fn path_string(path: &std::path::Path) -> String {
    path.to_string_lossy().into_owned()
}

pub fn git_error(error: viz_git::Error) -> RpcError {
    match error {
        error @ (viz_git::Error::NotRepository
        | viz_git::Error::Bare
        | viz_git::Error::Invalid(_)) => RpcError::invalid_input(error.to_string()),
        error @ (viz_git::Error::BranchCheckedOut(_) | viz_git::Error::WorktreeExists) => {
            RpcError::conflict(error.to_string())
        }
        other
        @ (viz_git::Error::Git { .. } | viz_git::Error::Io(_) | viz_git::Error::Cancelled) => {
            RpcError::internal(other.to_string())
        }
    }
}
