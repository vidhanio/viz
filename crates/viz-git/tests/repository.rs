//! Integration tests for repository discovery, worktrees, branches, and
//! commits against real temporary Git repositories.

use std::{
    error::Error as StdError,
    path::{Path, PathBuf},
    process::{Command, Output},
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
async fn open_discovers_root_and_branch() -> TestResult<()> {
    let outer = tempfile::tempdir()?;
    let (repository, root) = repository(outer.path()).await?;
    assert_eq!(repository.root(), root.canonicalize()?);
    assert_eq!(repository.checkout(), Some(repository.root()));
    assert!(!repository.linked());
    assert_eq!(repository.branch(), Some("main"));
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
    assert_eq!(linked.branch(), Some("feature"));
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
    assert_eq!(
        repository.commit_all_cancellable("empty", &open).await?,
        None
    );

    write(&root, "a.txt", "a\n")?;
    let first = repository
        .commit_all_cancellable("first", &open)
        .await?
        .ok_or("expected first commit")?;
    assert_eq!(first.summary, "first");
    assert_eq!(first.revision, git(&root, &["rev-parse", "HEAD"])?.trim());
    assert!(first.time > 0);

    write(&root, "a.txt", "changed\n")?;
    write(&root, "b.txt", "b\n")?;
    let second = repository
        .commit_all_cancellable("second", &open)
        .await?
        .ok_or("expected second commit")?;
    assert_eq!(second.summary, "second");
    assert_ne!(second.revision, first.revision);
    assert_eq!(
        repository.commit_all_cancellable("nothing", &open).await?,
        None
    );

    write(&root, "c.txt", "c\n")?;
    let third = repository
        .commit_all_cancellable("third", &CancellationToken::new())
        .await?
        .ok_or("expected third commit")?;
    assert_eq!(third.summary, "third");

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
