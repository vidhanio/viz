//! Public workspace methods bind deserialized parameters to typed operations.

use std::{path::Path, sync::Arc, time::Duration};

use viz_protocol::{
    AnswerRequest, BranchList, BrowseFolders, CancelDelivery, ConfigureThread, CreateProject,
    DeleteDraft, DeleteThread, DraftSaved, Empty, FileBody, FileContent, FileList, FileRoot,
    HarnessList, HarnessOptions, HarnessOptionsResult, ImportSession, LaunchThread, ListBranches,
    ListEntries, ListHarnessSessions, ListHarnesses, ListProjects, ListQueue, ListRequests,
    ListThreads, ListWorktrees, MoveThread, ProjectResult, ReadDraft, ReadFile, ReadGitDiff,
    ReadThreadState, ReleaseQueue, RemoveProject, RemoveQueuedInput, RemoveWorktree, RetrySetup,
    SaveDraft, SearchFiles, SearchHits, SearchThreads, SendInput, StopThread, ThreadStateResult,
    TriageThread, UpdateProject, UpdateThread, WaitThread,
};

use super::{
    Workspace,
    files::{FileError, LineWindowSpec, RegularFile, sniff_mime},
    projects, runs, threads, transcript,
};
use crate::{error::Error, rpc::handlers};

handlers! {
    Arc<Workspace> {
        ListThreads, |workspace, ListThreads { project, archived }| {
            workspace.list_threads(archived, project.as_deref()).await
        }
        ListEntries, |workspace, ListEntries { thread, anchor, limit }| {
            workspace.entries(thread, anchor, page_limit(limit, usize::from(viz_protocol::limits::MAX_PAGE_LIMIT))?).await
        }
        ReadThreadState, |workspace, ReadThreadState { thread }| {
            Ok(ThreadStateResult { state: workspace.state(thread).await? })
        }
        ListRequests, |workspace, ListRequests { thread, after, limit }| {
            workspace.requests(thread, after, page_limit(limit, 50)?).await
        }
        ListQueue, |workspace, ListQueue { thread, after, limit }| {
            workspace.queue(thread, after, page_limit(limit, 50)?).await
        }
        SearchThreads, |workspace, SearchThreads { query, limit }| {
            let limit = page_limit(limit, 50)?;
            let hits = workspace.db.read(async move |db| transcript::search(db, &query, limit).await).await?;
            Ok(SearchHits { hits })
        }
        SearchFiles, |workspace, SearchFiles { root, query, limit }| {
            let cwd = match root {
                FileRoot::Thread { thread } => {
                    workspace.db.read(async move |db| threads::thread_cwd(db, thread).await).await?
                }
                FileRoot::Project { project } => {
                    workspace.db.read(async move |db| Ok(projects::StoredProject::require(db, &project).await?.path)).await?
                }
            };
            let files = viz_git::find_files(
                Path::new(&cwd), &query, page_limit(limit, 50)?, &workspace.closing
            ).await?.into_iter().map(|found| viz_protocol::FileSearchMatch {
                path: found.path.to_string_lossy().into_owned(),
                kind: match found.kind {
                    viz_git::PathKind::File => viz_protocol::FileSearchKind::File,
                    viz_git::PathKind::Directory => viz_protocol::FileSearchKind::Directory,
                },
                score: found.score,
                positions: found.positions,
            }).collect();
            Ok(FileList { files })
        }
        ReadFile, |workspace, args| {
            workspace.read_file_preview(args).await
        }
        ReadDraft, |workspace, ReadDraft { draft }| { workspace.read_draft(draft).await }
        SaveDraft, |workspace, SaveDraft { draft }| {
            Ok(DraftSaved { revision: workspace.save_draft(draft).await? })
        }
        DeleteDraft, |workspace, DeleteDraft { draft }| {
            workspace.delete_draft(draft).await?;
            Ok(Empty {})
        }
        ListProjects, |workspace, _| {
            workspace.list_projects().await
        }
        CreateProject, |workspace, CreateProject { path, name }| {
            Ok(ProjectResult { project: workspace.create_project(&path, name).await? })
        }
        UpdateProject, |workspace, UpdateProject { project, name, changes }| {
            workspace
                .update_project(&project, name, changes.unwrap_or_default())
                .await?;
            Ok(ProjectResult { project: workspace.read_project(&project).await? })
        }
        BrowseFolders, |workspace, args| { workspace.browse_folders(args).await }
        RemoveProject, |workspace, RemoveProject { project }| {
            workspace.remove_project(&project).await?;
            Ok(Empty {})
        }
        ListBranches, |workspace, ListBranches { project, query, offset, limit }| {
            let project = workspace
                .db
                .read(async move |db| Ok(projects::StoredProject::require(db, &project).await?.path))
                .await?;
            let query = query.unwrap_or_default().to_lowercase();
            let offset = offset.unwrap_or_default();
            let limit = page_limit(limit, 100)?;
            let repo = viz_git::Repository::discover(Path::new(&project), &workspace.closing).await?;
            let all = repo.branches(&workspace.closing).await?;
            let mut branches = all.entries.into_iter()
                .filter(|branch| branch.name.to_lowercase().contains(&query))
                .skip(offset).take(limit + 1).map(|branch| viz_protocol::GitBranch {
                    name: branch.name, remote: branch.remote, upstream: branch.upstream,
                    checked_out_elsewhere: branch.checked_out_elsewhere,
                }).collect::<Vec<_>>();
            let next = (branches.len() > limit).then(|| offset.saturating_add(limit));
            branches.truncate(limit);
            Ok(BranchList { branches, next, default: all.default })
        }
        ReadGitDiff, |workspace, ReadGitDiff { thread }| {
            workspace.git_diff(thread).await
        }
        ListWorktrees, |workspace, ListWorktrees { project }| {
            workspace.list_worktrees(&project).await
        }
        RemoveWorktree, |workspace, RemoveWorktree { path, force }| {
            workspace.remove_worktree(&path, force).await?;
            Ok(Empty {})
        }
        MoveThread, |workspace, input| {
            workspace.move_thread(input).await
        }
        LaunchThread, |workspace, ctx, input| {
            workspace.launch(ctx.clone(), input).await
        }
        SendInput, |workspace, ctx, input| {
            workspace.send(ctx, input).await
        }
        RemoveQueuedInput, |workspace, RemoveQueuedInput { thread, run }| {
            let ws = Arc::clone(workspace);
            workspace
                .db
                .write(async move |tx| {
                    threads::require_thread(tx, thread).await?;
                    let waiting = super::runs::waiting_group(tx, thread).await?;
                    let removed = runs::remove(tx, thread, run).await?;
                    if let Some(group) = waiting {
                        ws.wake_quota(tx, &group).await?;
                    }
                    tx.after(move || {
                        ws.relist(thread);
                        ws.wake(thread);
                    });
                    Ok(removed)
                })
                .await
        }
        WaitThread, |workspace, WaitThread { thread, run, timeout_ms }| {
            let timeout = timeout_ms.unwrap_or(30_000);
            if timeout > 120_000 {
                return Err(Error::invalid("timeoutMs must not exceed 120000"));
            }
            workspace.wait_run(thread, run, Duration::from_millis(timeout)).await
        }
        CancelDelivery, |workspace, ctx, input| { workspace.cancel_delivery(ctx.clone(), input).await }
        StopThread, |workspace, ctx, input| {
            workspace.stop(ctx, input).await
        }
        RetrySetup, |workspace, RetrySetup { thread }| {
            workspace.retry_setup(thread).await?;
            Ok(Empty {})
        }
        ReleaseQueue, |workspace, ReleaseQueue { thread }| {
            workspace.release_queue(thread).await?;
            Ok(Empty {})
        }
        UpdateThread, |workspace, input| {
            workspace.update(input).await
        }
        TriageThread, |workspace, input| {
            workspace.triage(input).await
        }
        ConfigureThread, |workspace, ConfigureThread { thread, changes }| {
            workspace.configure(thread, changes).await?;
            Ok(Empty {})
        }
        DeleteThread, |workspace, input| {
            workspace.delete(input.thread, input.remove_worktree).await?;
            Ok(Empty {})
        }
        AnswerRequest, |workspace, ctx, input| {
            // A delegating peer answers for the thread it delegated from;
            // anyone else, including a user proxied through a peer, as the user.
            let (by, from) = match (ctx.delegator(), input.on_behalf_of) {
                (Some(peer), Some(parent)) => {
                    (viz_protocol::AnsweredBy::Agent(parent), Some(peer.to_owned()))
                }
                (Some(_), None) => {
                    return Err(Error::invalid("a peer answers on behalf of its thread"));
                }
                (None, _) => (viz_protocol::AnsweredBy::User, None),
            };
            workspace.answer(input, by, from).await
        }
        ListHarnesses, |workspace, _| {
            Ok(HarnessList { harnesses: workspace.list_harnesses().await? })
        }
        ListHarnessSessions, |workspace, input| {
            workspace.harness_sessions(input).await
        }
        ImportSession, |workspace, input| {
            workspace.import(input).await
        }
        HarnessOptions, |workspace, HarnessOptions { harness, model }| {
            let harness = workspace.probe_model(&harness, &model).await?;
            Ok(HarnessOptionsResult { harness })
        }
    }
}

impl Workspace {
    async fn read_file_preview(&self, args: ReadFile) -> Result<FileContent, Error> {
        let resolved = self.resolve_file_path(args.root, &args.path).await?;
        let spec = args.window.map_or(
            LineWindowSpec {
                start: 1,
                count: viz_protocol::limits::DEFAULT_FILE_WINDOW_LINES,
            },
            |window| LineWindowSpec {
                start: window.start.max(1),
                count: window
                    .count
                    .clamp(1, viz_protocol::limits::MAX_FILE_WINDOW_LINES),
            },
        );
        tokio::task::spawn_blocking(move || {
            let mut file = RegularFile::open(&resolved).map_err(Error::file("open the file"))?;
            let size = file.len();
            let path_str = resolved.to_string_lossy().into_owned();
            let guessed = mime_guess::from_path(&resolved)
                .first_raw()
                .unwrap_or("application/octet-stream");
            if guessed.starts_with("image/") {
                let (header, total) = file
                    .read_range(0, 4096)
                    .map_err(Error::file("inspect the image"))?;
                let mime = sniff_mime(&resolved, &header);
                let body = if total > viz_protocol::limits::PREVIEW_IMAGE_BYTES as u64 {
                    FileBody::Binary { too_large: true }
                } else {
                    FileBody::Image
                };
                return Ok(FileContent {
                    path: path_str,
                    mime: mime.to_owned(),
                    size: total,
                    body,
                });
            }
            match file.read_line_window(spec, viz_protocol::limits::PREVIEW_TEXT_BYTES) {
                Ok(window) => {
                    let mime = if guessed == "application/octet-stream" {
                        "text/plain"
                    } else {
                        guessed
                    };
                    Ok(FileContent {
                        path: path_str,
                        mime: mime.to_owned(),
                        size: window.size,
                        body: FileBody::Text {
                            text: window.text,
                            start_line: window.start_line,
                            line_count: window.line_count,
                            total_lines: window.total_lines,
                            truncated: window.truncated,
                            has_more: window.has_more,
                        },
                    })
                }
                Err(FileError::InvalidUtf8) => Ok(FileContent {
                    path: path_str,
                    mime: guessed.to_owned(),
                    size,
                    body: FileBody::Binary { too_large: false },
                }),
                Err(error) => Err(Error::File("read the file", error)),
            }
        })
        .await
        .map_err(Error::worker("file preview"))?
    }
}

fn page_limit(limit: Option<u16>, default: usize) -> Result<usize, Error> {
    match limit {
        None => Ok(default),
        Some(limit @ 1..=viz_protocol::limits::MAX_PAGE_LIMIT) => Ok(limit.into()),
        Some(_) => Err(Error::invalid(format!(
            "limit must be between 1 and {}",
            viz_protocol::limits::MAX_PAGE_LIMIT
        ))),
    }
}
