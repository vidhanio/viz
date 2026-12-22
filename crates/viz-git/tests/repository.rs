//! Integration tests for repository discovery, worktrees, branches, and
//! commits against real temporary Git repositories.

use std::{
    error::Error as StdError,
    path::{Path, PathBuf},
    process::{Command, Output},
    time::{Duration, Instant},
};

use tokio_util::sync::CancellationToken;
use viz_git::{Error as GitError, Repository};

type TestResult<T> = Result<T, Box<dyn StdError>>;

fn git_output(root: &Path, args: &[&str]) -> TestResult<Output> {
    Ok(Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()?)
}

fn git(root: &Path, args: &[&str]) -> TestResult<String> {
    let output = git_output(root, args)?;
    if !output.status.success() {
        return Err(std::io::Error::other(format!(
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        ))
        .into());
    }
    Ok(String::from_utf8(output.stdout)?)
}

fn write(root: &Path, relative: &str, content: &str) -> TestResult<()> {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, content)?;
    Ok(())
}

fn init(root: &Path) -> TestResult<()> {
    std::fs::create_dir_all(root)?;
    git(root, &["init", "-q", "-b", "main"])?;
    git(root, &["config", "user.name", "Test"])?;
    git(root, &["config", "user.email", "test@example.com"])?;
    Ok(())
}

async fn repository(outer: &Path) -> TestResult<(Repository, PathBuf)> {
    let root = outer.join("repo");
    init(&root)?;
    write(&root, "base.txt", "base\n")?;
    git(&root, &["add", "-A"])?;
    git(&root, &["commit", "-q", "-m", "base"])?;
    let repository = Repository::open(&root).await?;
    Ok((repository, root))
}

#[tokio::test]
async fn open_discovers_root() -> TestResult<()> {
    let outer = tempfile::tempdir()?;
    let (repository, root) = repository(outer.path()).await?;
    assert_eq!(repository.root(), root.canonicalize()?);
    assert_eq!(repository.checkout(), Some(repository.root()));
    assert!(!repository.linked());
    Ok(())
}

#[tokio::test]
async fn open_outside_repository_reports_not_repository() -> TestResult<()> {
    let outer = tempfile::tempdir()?;
    let directory = outer.path().join("plain");
    std::fs::create_dir_all(&directory)?;
    let error = Repository::open(&directory)
        .await
        .expect_err("outside a repository must fail");
    assert!(matches!(error, GitError::NotRepository), "{error}");
    Ok(())
}

#[tokio::test]
async fn main_root_resolves_checkouts_subdirectories_and_worktrees() -> TestResult<()> {
    let outer = tempfile::tempdir()?;
    let (repository, root) = repository(outer.path()).await?;
    let canonical_root = root.canonicalize()?;
    write(&root, "nested/deeper/file.txt", "file\n")?;
    assert_eq!(
        Repository::main_root(&root).await?,
        Some(canonical_root.clone())
    );
    assert_eq!(
        Repository::main_root(&root.join("nested/deeper")).await?,
        Some(canonical_root.clone())
    );

    let worktree = outer.path().join("feature");
    repository
        .create_worktree(&worktree, "feature", "main")
        .await?;
    assert_eq!(
        Repository::main_root(&worktree).await?,
        Some(canonical_root.clone())
    );
    std::fs::create_dir_all(worktree.join("sub"))?;
    assert_eq!(
        Repository::main_root(&worktree.join("sub")).await?,
        Some(canonical_root.clone())
    );

    let plain = outer.path().join("plain");
    std::fs::create_dir_all(&plain)?;
    assert_eq!(Repository::main_root(&plain).await?, None);

    let bare = outer.path().join("bare.git");
    std::fs::create_dir_all(&bare)?;
    git(&bare, &["init", "-q", "--bare"])?;
    assert_eq!(Repository::main_root(&bare).await?, None);
    Ok(())
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one test covers submodules, separate git directories, and bare linked worktrees"
)]
async fn main_root_resolves_submodules_separate_git_dirs_and_bare_worktrees() -> TestResult<()> {
    let outer = tempfile::tempdir()?;
    let (_, root) = repository(outer.path()).await?;

    let subsource = outer.path().join("subsource");
    init(&subsource)?;
    write(&subsource, "sub.txt", "sub\n")?;
    git(&subsource, &["add", "-A"])?;
    git(&subsource, &["commit", "-q", "-m", "sub"])?;
    let subsource_arg = subsource.to_string_lossy();
    git(
        &root,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            &subsource_arg,
            "sub",
        ],
    )?;
    let submodule = root.join("sub").canonicalize()?;
    assert_eq!(
        Repository::main_root(&root.join("sub")).await?,
        Some(submodule.clone())
    );
    let sub_worktree = outer.path().join("sub-worktree");
    let sub_worktree_arg = sub_worktree.to_string_lossy();
    git(
        &root.join("sub"),
        &["worktree", "add", "-q", &sub_worktree_arg, "-b", "sub-feat"],
    )?;
    assert_eq!(Repository::main_root(&sub_worktree).await?, Some(submodule));

    let separate_repo = outer.path().join("separate");
    let separate_git = outer.path().join("separate.git");
    let separate_repo_arg = separate_repo.to_string_lossy();
    let separate_git_arg = separate_git.to_string_lossy();
    git(
        outer.path(),
        &[
            "init",
            "-q",
            "-b",
            "main",
            "--separate-git-dir",
            &separate_git_arg,
            &separate_repo_arg,
        ],
    )?;
    git(&separate_repo, &["config", "user.name", "Test"])?;
    git(
        &separate_repo,
        &["config", "user.email", "test@example.com"],
    )?;
    write(&separate_repo, "file.txt", "file\n")?;
    git(&separate_repo, &["add", "-A"])?;
    git(&separate_repo, &["commit", "-q", "-m", "base"])?;
    assert_eq!(
        Repository::main_root(&separate_repo).await?,
        Some(separate_repo.canonicalize()?)
    );
    let separate_worktree = outer.path().join("separate-worktree");
    let separate_worktree_arg = separate_worktree.to_string_lossy();
    git(
        &separate_repo,
        &[
            "worktree",
            "add",
            "-q",
            &separate_worktree_arg,
            "-b",
            "separate-feat",
        ],
    )?;
    assert_eq!(
        Repository::main_root(&separate_worktree).await?,
        Some(separate_git.canonicalize()?)
    );

    let bare = outer.path().join("bare.git");
    let bare_arg = bare.to_string_lossy();
    let root_arg = root.to_string_lossy();
    git(
        outer.path(),
        &["clone", "-q", "--bare", &root_arg, &bare_arg],
    )?;
    let bare_worktree = outer.path().join("bare-worktree");
    let bare_worktree_arg = bare_worktree.to_string_lossy();
    git(
        &bare,
        &[
            "worktree",
            "add",
            "-q",
            &bare_worktree_arg,
            "-b",
            "bare-feat",
        ],
    )?;
    assert_eq!(
        Repository::main_root(&bare_worktree).await?,
        Some(bare.canonicalize()?)
    );
    assert_eq!(Repository::main_root(&bare).await?, None);
    Ok(())
}

#[tokio::test]
async fn worktrees_add_list_open_and_remove() -> TestResult<()> {
    let outer = tempfile::tempdir()?;
    let (repository, root) = repository(outer.path()).await?;
    let worktree = outer.path().join("feature");
    repository
        .create_worktree(&worktree, "feature", "main")
        .await?;

    let entries = repository.worktrees().await?;
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].path, repository.root());
    assert!(entries[0].main);
    assert_eq!(entries[0].branch.as_deref(), Some("main"));
    assert_eq!(entries[1].path, worktree.canonicalize()?);
    assert!(!entries[1].main);
    assert_eq!(entries[1].branch.as_deref(), Some("feature"));

    let linked = Repository::open(&worktree).await?;
    assert!(linked.linked());
    assert_eq!(linked.root(), worktree.canonicalize()?);
    assert_eq!(linked.common_dir(), repository.common_dir());

    write(&worktree, "dirty.txt", "dirty\n")?;
    let error = repository
        .remove_worktree(&worktree)
        .await
        .expect_err("a dirty worktree must not be removed");
    assert!(matches!(error, GitError::Git { .. }), "{error}");
    std::fs::remove_file(worktree.join("dirty.txt"))?;
    write(&worktree, "base.txt", "modified\n")?;
    let error = repository
        .remove_worktree(&worktree)
        .await
        .expect_err("a modified worktree must not be removed");
    assert!(matches!(error, GitError::Git { .. }), "{error}");
    std::fs::write(worktree.join("base.txt"), "base\n")?;
    repository.remove_worktree(&worktree).await?;
    assert_eq!(repository.worktrees().await?.len(), 1);
    assert_eq!(root, repository.root());
    Ok(())
}

#[tokio::test]
async fn add_worktree_reuses_existing_branch_and_rejects_checked_out() -> TestResult<()> {
    let outer = tempfile::tempdir()?;
    let (repository, root) = repository(outer.path()).await?;
    git(&root, &["branch", "feature"])?;
    let worktree = outer.path().join("feature");
    repository.add_worktree(&worktree, "feature").await?;
    assert_eq!(
        git(&worktree, &["branch", "--show-current"])?.trim(),
        "feature"
    );
    let error = repository
        .add_worktree(&outer.path().join("again"), "feature")
        .await
        .expect_err("checked-out branch must be refused");
    assert!(
        matches!(&error, GitError::BranchCheckedOut(branch) if branch == "feature"),
        "{error}"
    );
    Ok(())
}

#[tokio::test]
async fn add_worktree_rejects_head_flags_and_malformed_branches() -> TestResult<()> {
    let outer = tempfile::tempdir()?;
    let (repository, _root) = repository(outer.path()).await?;
    for branch in ["", "HEAD", "@{-1}", "-flag", "-b", "bad..name", "bad name"] {
        let error = repository
            .add_worktree(&outer.path().join("invalid"), branch)
            .await
            .expect_err("invalid branch must be refused");
        assert!(
            matches!(&error, GitError::Invalid("branch name")),
            "{branch:?}: {error}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn commit_all_cancellable_uses_viz_identity_when_git_identity_is_empty() -> TestResult<()> {
    let outer = tempfile::tempdir()?;
    let root = outer.path().join("repo");
    std::fs::create_dir_all(&root)?;
    let repository = Repository::init(&root).await?;
    git(&root, &["config", "user.name", ""])?;
    git(&root, &["config", "user.email", ""])?;
    write(&root, "fallback.txt", "fallback\n")?;
    assert!(
        repository
            .commit_all_cancellable("fallback identity", &CancellationToken::new())
            .await?
    );
    let ident = git(&root, &["log", "-1", "--format=%an <%ae>"])?;
    assert_eq!(ident.trim(), "viz <viz@local>");
    Ok(())
}

#[tokio::test]
async fn branches_list_local_remote_and_current() -> TestResult<()> {
    let outer = tempfile::tempdir()?;
    let (repository, root) = repository(outer.path()).await?;
    git(&root, &["branch", "feature"])?;
    let head = git(&root, &["rev-parse", "HEAD"])?.trim().to_owned();
    git(&root, &["update-ref", "refs/remotes/origin/main", &head])?;
    git(
        &root,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    )?;
    let branches = repository.branches().await?;
    let summary = branches
        .iter()
        .map(|branch| (branch.name.as_str(), branch.remote, branch.current))
        .collect::<Vec<_>>();
    assert_eq!(
        summary,
        vec![
            ("feature", false, false),
            ("main", false, true),
            ("origin/main", true, false),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn commit_all_cancellable_commits_changes() -> TestResult<()> {
    let outer = tempfile::tempdir()?;
    let root = outer.path().join("repo");
    std::fs::create_dir_all(&root)?;
    let repository = Repository::init(&root).await?;
    git(&root, &["config", "user.name", "Test"])?;
    git(&root, &["config", "user.email", "test@example.com"])?;
    let open = CancellationToken::new();
    assert!(!repository.commit_all_cancellable("empty", &open).await?);

    write(&root, "a.txt", "a\n")?;
    assert!(repository.commit_all_cancellable("first", &open).await?);
    assert_eq!(git(&root, &["log", "-1", "--format=%s"])?.trim(), "first");
    assert_eq!(git(&root, &["rev-list", "--count", "HEAD"])?.trim(), "1");

    write(&root, "a.txt", "changed\n")?;
    write(&root, "b.txt", "b\n")?;
    assert!(repository.commit_all_cancellable("second", &open).await?);
    assert_eq!(git(&root, &["log", "-1", "--format=%s"])?.trim(), "second");
    assert_eq!(git(&root, &["rev-list", "--count", "HEAD"])?.trim(), "2");
    assert!(!repository.commit_all_cancellable("nothing", &open).await?);

    write(&root, "c.txt", "c\n")?;
    assert!(
        repository
            .commit_all_cancellable("third", &CancellationToken::new())
            .await?
    );
    assert_eq!(git(&root, &["log", "-1", "--format=%s"])?.trim(), "third");

    write(&root, "d.txt", "d\n")?;
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let error = repository
        .commit_all_cancellable("never", &cancelled)
        .await
        .expect_err("a cancelled commit must stop");
    assert!(matches!(error, GitError::Cancelled), "{error}");
    Ok(())
}

fn process_alive(pid: u32) -> bool {
    Command::new("sh")
        .arg("-c")
        .arg(format!("kill -0 {pid} 2>/dev/null"))
        .status()
        .is_ok_and(|status| status.success())
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one cancellation scenario configures a TERM-resistant clean filter and checks both descendants"
)]
async fn cancelling_git_command_kills_term_resistant_descendants() -> TestResult<()> {
    let outer = tempfile::tempdir()?;
    let root = outer.path().join("repo");
    std::fs::create_dir_all(&root)?;
    let repository = Repository::init(&root).await?;
    git(&root, &["config", "user.name", "Test"])?;
    git(&root, &["config", "user.email", "test@example.com"])?;

    let script = outer.path().join("hang-filter.sh");
    let pids = outer.path().join("filter.pids");
    std::fs::write(
        &script,
        "#!/bin/sh\ntrap '' TERM\nprintf '%s\\n' \"$$\" > \"$1\"\nsleep 60 &\nprintf '%s\\n' \"$!\" >> \"$1\"\nwait\n",
    )?;
    let clean = format!("sh '{}' '{}'", script.display(), pids.display());
    git(&root, &["config", "filter.hang.clean", &clean])?;
    git(&root, &["config", "filter.hang.required", "true"])?;
    write(&root, ".gitattributes", "data.txt filter=hang\n")?;
    write(&root, "data.txt", "content\n")?;

    let cancel = CancellationToken::new();
    let cancel_clone = cancel.clone();
    let repo_clone = repository.clone();
    let task = tokio::spawn(async move {
        repo_clone
            .commit_all_cancellable("hang", &cancel_clone)
            .await
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    let pids_text = loop {
        if let Ok(text) = std::fs::read_to_string(&pids) {
            let parsed = text
                .lines()
                .filter_map(|line| line.trim().parse::<u32>().ok())
                .count();
            if parsed >= 2 {
                break text;
            }
        }
        if Instant::now() >= deadline {
            break String::new();
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let parsed = pids_text
        .lines()
        .filter_map(|line| line.trim().parse::<u32>().ok())
        .collect::<Vec<_>>();
    cancel.cancel();
    let result = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("cancel task")
        .expect("join task");
    assert!(
        parsed.len() >= 2,
        "clean filter did not start before cancellation: {pids_text:?}"
    );
    assert!(
        matches!(result, Err(GitError::Cancelled)),
        "expected cancellation error, got {result:?}"
    );
    for pid in parsed {
        let deadline = Instant::now() + Duration::from_secs(2);
        while process_alive(pid) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            !process_alive(pid),
            "TERM-resistant descendant {pid} survived cancellation"
        );
    }
    Ok(())
}
