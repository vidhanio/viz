//! Integration tests for repository discovery, worktrees, branches, status,
//! diffs, file listing, and commits against real temporary Git repositories.

use std::{
    error::Error as StdError,
    fmt::Write as _,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use viz_git::{ChangedFile, Error as GitError, FileState, Repository};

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
async fn open_discovers_root_branch_and_lists_ignored_files() -> TestResult<()> {
    let outer = tempfile::tempdir()?;
    let (repository, root) = repository(outer.path()).await?;
    assert_eq!(repository.root(), root.canonicalize()?);
    assert_eq!(repository.checkout(), Some(repository.root()));
    assert!(!repository.linked());
    assert_eq!(repository.branch(), Some("main"));

    write(&root, ".gitignore", "ignored.txt\n")?;
    write(&root, "ignored.txt", "ignored\n")?;
    write(&root, "tracked.txt", "tracked\n")?;
    write(&root, "src/untracked.txt", "untracked\n")?;
    let files = repository.list_files().await?;
    assert_eq!(
        files,
        vec![
            PathBuf::from("base.txt"),
            PathBuf::from("src/untracked.txt"),
            PathBuf::from("tracked.txt"),
        ]
    );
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
    repository.remove_worktree(&worktree).await?;
    assert_eq!(repository.worktrees().await?.len(), 1);
    assert_eq!(root, repository.root());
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
async fn status_reports_staged_unstaged_and_untracked() -> TestResult<()> {
    let outer = tempfile::tempdir()?;
    let root = outer.path().join("repo");
    init(&root)?;
    write(&root, "staged.txt", "staged base\n")?;
    write(&root, "unstaged.txt", "unstaged base\n")?;
    write(&root, "deleted.txt", "deleted base\n")?;
    write(&root, "old.txt", "old base\n")?;
    git(&root, &["add", "-A"])?;
    git(&root, &["commit", "-q", "-m", "base"])?;
    let repository = Repository::open(&root).await?;

    write(&root, "staged.txt", "changed\n")?;
    git(&root, &["add", "staged.txt"])?;
    write(&root, "added.txt", "new\n")?;
    git(&root, &["add", "added.txt"])?;
    git(&root, &["rm", "-q", "deleted.txt"])?;
    git(&root, &["mv", "old.txt", "new.txt"])?;
    write(&root, "unstaged.txt", "changed\n")?;
    write(&root, "dir with space/file name.txt", "new\n")?;
    write(&root, "untracked.txt", "new\n")?;

    let status = repository.status().await?;
    let staged = status
        .staged
        .iter()
        .map(|file| {
            (
                file.path.as_path(),
                file.previous_path.as_deref(),
                file.state,
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        staged,
        vec![
            (Path::new("added.txt"), None, FileState::Added),
            (Path::new("deleted.txt"), None, FileState::Deleted),
            (
                Path::new("new.txt"),
                Some(Path::new("old.txt")),
                FileState::Renamed,
            ),
            (Path::new("staged.txt"), None, FileState::Modified),
        ]
    );
    assert_eq!(
        status.unstaged,
        vec![ChangedFile {
            path: PathBuf::from("unstaged.txt"),
            previous_path: None,
            state: FileState::Modified,
        }]
    );
    assert_eq!(
        status.untracked,
        vec![
            PathBuf::from("dir with space/file name.txt"),
            PathBuf::from("untracked.txt"),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn status_reports_conflicts() -> TestResult<()> {
    let outer = tempfile::tempdir()?;
    let root = outer.path().join("repo");
    init(&root)?;
    write(&root, "conflict.txt", "base\n")?;
    git(&root, &["add", "-A"])?;
    git(&root, &["commit", "-q", "-m", "base"])?;
    git(&root, &["branch", "other"])?;
    git(&root, &["checkout", "-q", "other"])?;
    write(&root, "conflict.txt", "other\n")?;
    git(&root, &["commit", "-qam", "other"])?;
    git(&root, &["checkout", "-q", "main"])?;
    write(&root, "conflict.txt", "main\n")?;
    git(&root, &["commit", "-qam", "main"])?;
    let merge = git_output(&root, &["merge", "--no-ff", "other"])?;
    assert!(!merge.status.success(), "merge should conflict");

    let repository = Repository::open(&root).await?;
    let status = repository.status().await?;
    assert!(status.unstaged.contains(&ChangedFile {
        path: PathBuf::from("conflict.txt"),
        previous_path: None,
        state: FileState::Conflicted,
    }));
    Ok(())
}

#[tokio::test]
async fn diff_includes_tracked_and_untracked_changes_and_filters_paths() -> TestResult<()> {
    let outer = tempfile::tempdir()?;
    let (repository, root) = repository(outer.path()).await?;
    let clean = repository.diff(None).await?;
    assert_eq!(clean.text, "");
    assert!(!clean.truncated);

    write(&root, "base.txt", "changed\n")?;
    write(&root, "other.txt", "other\n")?;
    git(&root, &["add", "other.txt"])?;
    write(&root, "untracked.txt", "fresh\n")?;

    let diff = repository.diff(None).await?;
    assert!(!diff.truncated);
    assert!(diff.text.contains("-base"));
    assert!(diff.text.contains("+changed"));
    assert!(diff.text.contains("other.txt"));
    assert!(
        diff.text
            .contains("diff --git a/untracked.txt b/untracked.txt")
    );
    assert!(diff.text.contains("+fresh"));

    let untracked = repository.diff(Some(Path::new("untracked.txt"))).await?;
    assert!(untracked.text.contains("+fresh"));
    assert!(!untracked.text.contains("base.txt"));
    assert!(!untracked.text.contains("other.txt"));

    let other = repository.diff(Some(Path::new("other.txt"))).await?;
    assert!(other.text.contains("+other"));
    assert!(!other.text.contains("fresh"));
    assert!(!other.text.contains("base.txt"));
    Ok(())
}

#[tokio::test]
async fn diff_caps_tracked_output_and_untracked_previews() -> TestResult<()> {
    let outer = tempfile::tempdir()?;
    let (repository, root) = repository(outer.path()).await?;
    let large = "x".repeat(600 * 1024);
    write(&root, "base.txt", &large)?;
    let tracked = repository.diff(None).await?;
    assert!(tracked.truncated);
    assert!(tracked.text.len() <= 512 * 1024);

    let mut large = String::new();
    for index in 0..10_000 {
        writeln!(large, "line {index}").expect("writing to a String cannot fail");
    }
    write(&root, "untracked.txt", &large)?;
    let untracked = repository.diff(Some(Path::new("untracked.txt"))).await?;
    assert!(untracked.truncated);
    assert!(untracked.text.len() <= 64 * 1024 + 1024);
    assert!(!untracked.text.contains("line 9999"));
    Ok(())
}

#[tokio::test]
async fn commit_all_commits_changes_and_logs_newest_first() -> TestResult<()> {
    let outer = tempfile::tempdir()?;
    let root = outer.path().join("repo");
    std::fs::create_dir_all(&root)?;
    let repository = Repository::init(&root).await?;
    git(&root, &["config", "user.name", "Test"])?;
    git(&root, &["config", "user.email", "test@example.com"])?;
    assert_eq!(repository.head().await?, None);
    assert_eq!(repository.log(10).await?, Vec::new());
    assert_eq!(repository.commit_all("empty").await?, None);

    write(&root, "a.txt", "a\n")?;
    let first = repository
        .commit_all("first")
        .await?
        .ok_or("expected first commit")?;
    assert_eq!(first.summary, "first");
    assert_eq!(
        first.revision,
        repository.head().await?.ok_or("expected HEAD")?
    );
    assert!(first.time > 0);

    write(&root, "a.txt", "changed\n")?;
    write(&root, "b.txt", "b\n")?;
    let second = repository
        .commit_all("second")
        .await?
        .ok_or("expected second commit")?;
    assert_eq!(second.summary, "second");
    assert_eq!(repository.commit_all("nothing").await?, None);
    let log = repository.log(10).await?;
    assert_eq!(
        log.iter()
            .map(|commit| commit.summary.as_str())
            .collect::<Vec<_>>(),
        vec!["second", "first"]
    );
    assert_eq!(repository.log(1).await?.len(), 1);
    let status = repository.status().await?;
    assert_eq!(status.staged.len(), 0);
    assert_eq!(status.unstaged.len(), 0);
    assert_eq!(status.untracked.len(), 0);
    Ok(())
}

#[tokio::test]
async fn diff_renders_symlinks_without_following_targets() -> TestResult<()> {
    let outer = tempfile::tempdir()?;
    let (repository, root) = repository(outer.path()).await?;
    write(outer.path(), "external.txt", "external secret\n")?;
    symlink("../external.txt", root.join("external_link"))?;
    symlink("missing-target.txt", root.join("dangling_link"))?;

    let diff = repository.diff(None).await?;
    assert!(
        diff.text
            .contains("diff --git a/external_link b/external_link")
    );
    assert!(diff.text.contains("new file mode 120000"));
    assert!(diff.text.contains("+../external.txt"));
    assert!(!diff.text.contains("external secret"));
    assert!(
        diff.text
            .contains("diff --git a/dangling_link b/dangling_link")
    );
    assert!(diff.text.contains("+missing-target.txt"));
    Ok(())
}

#[tokio::test]
async fn diff_unborn_head_compares_against_empty_tree() -> TestResult<()> {
    let outer = tempfile::tempdir()?;
    let root = outer.path().join("repo");
    std::fs::create_dir_all(&root)?;
    let repository = Repository::init(&root).await?;
    assert_eq!(repository.head().await?, None);

    write(&root, "a.txt", "staged\n")?;
    git(&root, &["add", "a.txt"])?;
    write(&root, "a.txt", "edited\n")?;

    let diff = repository.diff(None).await?;
    assert!(!diff.truncated);
    assert!(diff.text.contains("+edited"), "diff was: {}", diff.text);
    assert!(!diff.text.contains("staged"), "diff was: {}", diff.text);
    Ok(())
}

#[tokio::test]
async fn diff_path_filter_is_literal() -> TestResult<()> {
    let outer = tempfile::tempdir()?;
    let (repository, root) = repository(outer.path()).await?;
    write(&root, "literal*.txt", "base star\n")?;
    write(&root, "literalX.txt", "base x\n")?;
    git(&root, &["add", "-A"])?;
    git(&root, &["commit", "-q", "-m", "wildcards"])?;
    write(&root, "literal*.txt", "changed star\n")?;
    write(&root, "literalX.txt", "changed x\n")?;

    let diff = repository.diff(Some(Path::new("literal*.txt"))).await?;
    assert!(diff.text.contains("+changed star"));
    assert!(!diff.text.contains("changed x"));
    assert!(!diff.text.contains("literalX.txt"));
    Ok(())
}

#[tokio::test]
async fn head_reports_corrupt_head_as_error() -> TestResult<()> {
    let outer = tempfile::tempdir()?;
    let root = outer.path().join("repo");
    std::fs::create_dir_all(&root)?;
    let repository = Repository::init(&root).await?;
    std::fs::write(root.join(".git/HEAD"), "garbage\n")?;
    let error = repository
        .head()
        .await
        .expect_err("corrupt HEAD must be an error");
    assert!(matches!(error, GitError::Git { .. }), "{error}");
    Ok(())
}

#[tokio::test]
async fn head_missing_commit_object_is_error_not_unborn() -> TestResult<()> {
    let outer = tempfile::tempdir()?;
    let (repository, root) = repository(outer.path()).await?;
    let head = repository.head().await?.ok_or("expected HEAD")?;
    let object = root.join(".git/objects").join(&head[..2]).join(&head[2..]);
    std::fs::remove_file(object)?;

    let error = repository
        .head()
        .await
        .expect_err("missing commit object must be an error");
    assert!(matches!(error, GitError::Git { .. }), "{error}");
    let diff_error = repository
        .diff(None)
        .await
        .expect_err("diff must not fall back to an empty tree");
    assert!(matches!(diff_error, GitError::Git { .. }), "{diff_error}");
    Ok(())
}
