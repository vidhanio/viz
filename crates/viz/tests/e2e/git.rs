//! Projects, branches, worktrees, diffs, partial worktree deletion, and file
//! reads.

use crate::support::*;

/// A project's status, diff, and files read without any thread, across its
/// repository's worktrees; a directory outside the repository is refused.
#[tokio::test]
async fn project_git_reads_need_no_thread() -> Result<()> {
    let daemon = Daemon::new()?;
    let repo = daemon.root.path().join("repo");
    init_repo(&repo)?;
    let feature = daemon.root.path().join("feature");
    let feature = feature.to_str().context("UTF-8 path")?;
    git(&repo, &["worktree", "add", "-q", "-b", "feature", feature])?;
    fs::write(repo.join("notes.txt"), "draft\n")?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        connect(&mut server, &daemon.endpoint()).await?;
        let path = repo.to_str().context("UTF-8 path")?;
        daemon
            .cli(&["project", "add", path, "--name", "demo"])
            .await?;
        let (_, statuses) = daemon
            .cli_json(&["project", "status", "--json", "demo"])
            .await?;
        let statuses = statuses.as_array().context("statuses are a list")?;
        let changed = |checkout: &str| {
            statuses
                .iter()
                .find(|status| status["checkout"] == checkout)
                .map(|status| status["changes"]["unstaged"] != serde_json::json!([]))
        };
        ensure!(
            changed(path) == Some(true) && changed(feature) == Some(false),
            "status missed a worktree or its changes: {statuses:?}"
        );
        let (_, diff) = daemon
            .cli_json(&["project", "diff", "--json", "demo"])
            .await?;
        ensure!(diff["unstaged"] != serde_json::json!([]), "{diff}");
        let (_, clean) = daemon
            .cli_json(&["project", "diff", "--json", "demo", "--worktree", feature])
            .await?;
        ensure!(clean["unstaged"] == serde_json::json!([]), "{clean}");
        let files = daemon.cli(&["project", "files", "demo", "notes"]).await?;
        ensure!(files.contains("notes.txt"), "{files}");
        let outside = daemon.root.path().to_str().context("UTF-8 path")?;
        let refused = daemon
            .cli_status(&["project", "status", "demo", "--worktree", outside])
            .await?;
        ensure!(!refused.status.success(), "a foreign directory was read");
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("project git test timed out")?
}

/// Deleting a thread with its worktree reports a removal that failed after
/// the deletion committed, instead of claiming success.
#[tokio::test]
async fn a_failed_worktree_removal_is_a_partial_deletion() -> Result<()> {
    let daemon = Daemon::new()?;
    let repo = daemon.root.path().join("repo");
    init_repo(&repo)?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        connect(&mut server, &daemon.endpoint()).await?;
        let path = repo.to_str().context("UTF-8 path")?;
        let launch = ["thread", "new", "--json", "--project", path, "--worktree"];
        let (_, launched) = daemon.cli_json(&launch).await?;
        let thread = launched["thread"].as_str().context("no thread")?.to_owned();
        let (_, shown) = daemon
            .cli_json(&["thread", "show", "--json", &thread])
            .await?;
        let worktree = shown["worktree"]["path"].as_str().context("no worktree")?;
        let parent = Path::new(worktree)
            .parent()
            .context("worktree has a parent")?;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o555))?;
        // A superuser ignores directory permissions, so nothing would fail.
        if fs::write(parent.join("probe"), "").is_ok() {
            fs::set_permissions(parent, fs::Permissions::from_mode(0o755))?;
            return Ok(());
        }
        let deleted = daemon
            .cli_json(&["thread", "delete", "--json", "--remove-worktree", &thread])
            .await;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o755))?;
        let (code, deleted) = deleted?;
        ensure!(
            code == Some(EXIT_PARTIAL) && deleted["removal_failed"]["path"] == worktree,
            "the failed removal was not reported: {code:?} {deleted}"
        );
        let gone = daemon.cli_status(&["thread", "show", &thread]).await?;
        ensure!(gone.status.code() == Some(EXIT_NOT_FOUND), "{gone:?}");
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("partial deletion test timed out")?
}

#[tokio::test]
async fn switching_a_branch_notifies_directory_watchers() -> Result<()> {
    let daemon = Daemon::new()?;
    let repo = daemon.root.path().join("repo");
    init_repo(&repo)?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(20), async {
        let endpoint = daemon.endpoint();
        let mut driver = connect(&mut server, &endpoint).await?;
        let project = driver
            .request(&CreateProject {
                path: repo.to_str().context("UTF-8 path")?.to_owned(),
                name: None,
            })
            .await?
            .project;
        ensure!(project.head.branch() == Some("main"));
        driver.watch_workspace().await?;
        let head = repo.join(".git/HEAD");
        let backup = repo.join("saved-head");
        fs::rename(&head, &backup)?;
        let failed = driver.next_head(project.id).await?;
        ensure!(
            matches!(failed, viz_client::protocol::CheckoutHead::Unavailable(_)),
            "unreadable HEAD became {failed:?}"
        );
        fs::rename(backup, head)?;
        git(&repo, &["switch", "-c", "observed"])?;
        while driver.next_head(project.id).await?.branch() != Some("observed") {}
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("git switch did not reach the directory watch")?
}

/// A launch without an explicit checkout runs in the project's own directory.
#[tokio::test]
async fn a_launch_without_a_checkout_runs_in_the_project() -> Result<()> {
    let daemon = Daemon::new()?;
    let repo = daemon.root.path().join("repo");
    init_repo(&repo)?;
    let mut server = daemon.spawn()?;

    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let project = client
            .request(&CreateProject {
                path: repo.to_str().context("UTF-8 path")?.to_owned(),
                name: None,
            })
            .await?
            .project
            .path;
        let launch = |worktree| LaunchThread {
            placement: Placement {
                project: Some(project.clone()),
                worktree,
                ..Placement::default()
            },
            ..LaunchThread::default()
        };
        for worktree in [None, Some(WorktreeTarget::Local)] {
            let thread = client.request(&launch(worktree.clone())).await?.thread;
            let state = client.request(&ReadThreadState { thread }).await?.state;
            ensure!(
                state.cwd == project && state.worktree.is_none(),
                "a launch with {worktree:?} ran in {} ({:?})",
                state.cwd,
                state.worktree
            );
        }
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("checkout launch test timed out")?
}
