//! Projects, branches, worktrees, diffs, partial worktree deletion, and file
//! reads.

#![expect(
    clippy::too_many_lines,
    reason = "each test is one end-to-end workflow whose steps read in order; \
              splitting a scenario across helpers hides the sequence it proves"
)]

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
            placement: Placement::Existing(project.clone()),
            worktree,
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

/// `Placement::Register` registers a directory as a project and launches the
/// thread in one transaction. A retry under the same key replays the launch;
/// the same key asking to place the thread differently is refused; and a
/// launch that fails registers nothing.
#[tokio::test]
async fn a_register_launch_is_atomic_and_keyed_by_its_placement() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(60), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let project = daemon.root.path().join("registered");
        fs::create_dir_all(&project)?;
        let project = fs::canonicalize(&project)?.to_string_lossy().into_owned();
        let projects =
            || async { Ok::<_, anyhow::Error>(client.request(&ListProjects {}).await?.projects) };
        ensure!(projects().await?.is_empty(), "a new daemon had projects");

        let unknown = client
            .request(&LaunchThread {
                placement: Placement::Existing(project.clone()),
                ..LaunchThread::default()
            })
            .await;
        ensure!(
            unknown.is_err() && projects().await?.is_empty(),
            "an existing-project launch registered an unknown directory: {unknown:?}"
        );

        let key = IdempotencyKey::generate();
        let launch = LaunchThread {
            identity: LaunchIdentity::keyed(key),
            prompt: Some(Prompt::new("hello")),
            placement: Placement::Register(project.clone()),
            ..LaunchThread::default()
        };
        let launched = client.request(&launch).await?;
        let run = launched.run.context("a prompt launch queued no run")?;
        ensure!(
            wait_answer(&client, launched.thread, run).await? == "echo: hello",
            "the registered thread did not run"
        );
        let listed = projects().await?;
        ensure!(
            listed.len() == 1 && listed[0].path == project,
            "the launch did not register exactly its project: {listed:?}"
        );
        let state = client
            .request(&ReadThreadState {
                thread: launched.thread,
            })
            .await?
            .state;
        ensure!(
            state.project.as_deref() == Some(project.as_str()) && state.cwd == project,
            "the thread did not run in the registered project: {state:?}"
        );

        ensure!(
            client.request(&launch).await? == launched,
            "a retry under the launch's key was not replayed"
        );
        let elsewhere = client
            .request(&LaunchThread {
                placement: Placement::Existing(project.clone()),
                ..launch.clone()
            })
            .await;
        ensure!(
            matches!(
                elsewhere,
                Err(Error::Rpc {
                    code: ErrorCode::INVALID_PARAMS,
                    ..
                })
            ),
            "the launch's key was accepted for a different placement: {elsewhere:?}"
        );
        ensure!(
            projects().await?.len() == 1
                && client.request(&ListThreads::default()).await?.threads.len() == 1,
            "a retry registered or launched again"
        );

        let broken = daemon.root.path().join("never-registered");
        fs::create_dir_all(&broken)?;
        let failed = client
            .request(&LaunchThread {
                identity: LaunchIdentity::keyed(IdempotencyKey::generate()),
                placement: Placement::Register(broken.to_string_lossy().into_owned()),
                harness: Some("missing".to_owned()),
                ..LaunchThread::default()
            })
            .await;
        ensure!(
            failed.is_err(),
            "a launch on an unknown harness was accepted"
        );
        let listed = projects().await?;
        ensure!(
            listed.len() == 1 && listed[0].path == project,
            "a failed launch left its registration behind: {listed:?}"
        );
        ensure!(
            client.request(&ListThreads::default()).await?.threads.len() == 1,
            "a failed launch left a thread behind"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await;
    stop(&mut server).await?;
    result.context("register launch test timed out")?
}

/// Deleting a thread with its managed worktree while its session open is
/// still queued holds the thread closed through the removal: no harness
/// restarts in the worktree being removed, and the worktree goes.
#[tokio::test]
async fn deleting_a_worktree_never_restarts_its_harness() -> Result<()> {
    let daemon = Daemon::named("quiesce")?;
    let root = daemon.root.path().to_owned();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/echo_acp.py");
    let starts = root.join("harness-starts");
    let release = root.join("release-harness");
    let script = root.join("logged-gated-harness.sh");
    // Each harness start records where it runs, then waits at the gate.
    fs::write(
        &script,
        "#!/bin/sh\npwd >> \"$1\"\nwhile [ ! -e \"$2\" ]; do sleep 0.02; done\nexec python3 \"$3\"\n",
    )?;
    let echo = format!(
        "command = \"python3\"\nargs = [ {} ]\n",
        toml_string(&fixture)?
    );
    let gated = format!(
        "command = \"sh\"\nargs = [ {}, {}, {}, {} ]\n",
        toml_string(&script)?,
        toml_string(&starts)?,
        toml_string(&release)?,
        toml_string(&fixture)?,
    );
    let config = fs::read_to_string(&daemon.config)?;
    ensure!(
        config.contains(&echo),
        "the echo harness declaration was not found"
    );
    fs::write(&daemon.config, config.replace(&echo, &gated))?;
    let repo = root.join("repo");
    init_repo(&repo)?;
    let repo = fs::canonicalize(&repo)?.to_string_lossy().into_owned();
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let thread = client
            .request(&LaunchThread {
                placement: Placement::Register(repo),
                worktree: Some(WorktreeTarget::New {
                    base: None,
                    branch: None,
                }),
                ..LaunchThread::default()
            })
            .await?
            .thread;
        let cwd = client.request(&ReadThreadState { thread }).await?.state.cwd;
        let name = Path::new(&cwd)
            .file_name()
            .context("the worktree has a name")?
            .to_string_lossy()
            .into_owned();
        let started_here = || -> Result<usize> {
            Ok(fs::read_to_string(&starts)
                .unwrap_or_default()
                .lines()
                .filter(|line| line.ends_with(&name))
                .count())
        };
        // The open is queued and its harness waits at the gate.
        while started_here()? == 0 {
            time::sleep(Duration::from_millis(20)).await;
        }

        let deleted = client
            .request(&DeleteThread {
                thread,
                remove_worktree: true,
            })
            .await?;
        ensure!(
            matches!(deleted, viz_client::protocol::ThreadDeleted::Removed { .. }),
            "the worktree was not removed: {deleted:?}"
        );
        fs::write(&release, "")?;
        time::sleep(Duration::from_millis(300)).await;
        ensure!(
            started_here()? == 1,
            "a harness restarted in the worktree being removed"
        );
        ensure!(!Path::new(&cwd).exists(), "the worktree is still on disk");
        Ok::<_, anyhow::Error>(())
    })
    .await;
    stop(&mut server).await?;
    result.context("worktree deletion hold test timed out")?
}
