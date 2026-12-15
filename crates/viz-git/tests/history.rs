//! Repository history operations that must preserve operator work and surface
//! Git failures instead of treating them as evidence.

use std::{
    error::Error,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use tokio_util::sync::CancellationToken;
use viz_git::{DreamOutcome, Error as GitError, Repository, RevertMode, Signature};

type TestResult<T> = Result<T, Box<dyn Error>>;

fn git(root: &Path, args: &[&str]) -> TestResult<Output> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()?;
    if !output.status.success() {
        return Err(std::io::Error::other(format!(
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        ))
        .into());
    }
    Ok(output)
}

async fn repository(outer: &Path) -> TestResult<(Repository, PathBuf)> {
    let root = outer.join("repo");
    std::fs::create_dir_all(&root)?;
    git(&root, &["init", "-q", "-b", "main"])?;
    git(&root, &["config", "user.name", "Test"])?;
    git(&root, &["config", "user.email", "test@example.com"])?;
    std::fs::write(root.join("target.txt"), "base\n")?;
    std::fs::write(root.join("staged.txt"), "base\n")?;
    std::fs::write(root.join("unstaged.txt"), "base\n")?;
    git(&root, &["add", "-A"])?;
    git(&root, &["commit", "-q", "-m", "base"])?;
    std::fs::write(root.join("target.txt"), "edited\n")?;
    git(&root, &["add", "target.txt"])?;
    git(&root, &["commit", "-q", "-m", "edit"])?;
    let repository = Repository::discover(&root, &CancellationToken::new()).await?;
    Ok((repository, root))
}

#[tokio::test]
async fn revert_preserves_staged_and_unstaged_tracked_changes() -> TestResult<()> {
    let outer = tempfile::tempdir()?;
    let (repository, root) = repository(outer.path()).await?;
    let head = String::from_utf8(git(&root, &["rev-parse", "HEAD"])?.stdout)?
        .trim()
        .to_owned();
    std::fs::write(root.join("staged.txt"), "staged\n")?;
    git(&root, &["add", "staged.txt"])?;
    std::fs::write(root.join("unstaged.txt"), "unstaged\n")?;

    let error = repository
        .revert(
            &head,
            "Revert edit\n\nViz-Run: run_test",
            Signature {
                name: "Test",
                email: "test@example.com",
            },
            "run_test",
            RevertMode::Fresh,
            &CancellationToken::new(),
        )
        .await
        .expect_err("a dirty tracked tree must not be reverted");
    assert!(matches!(error, GitError::UncommittedChanges), "{error}");
    assert_eq!(
        String::from_utf8(git(&root, &["rev-parse", "HEAD"])?.stdout)?.trim(),
        head
    );
    assert_eq!(
        std::fs::read_to_string(root.join("target.txt"))?,
        "edited\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("staged.txt"))?,
        "staged\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("unstaged.txt"))?,
        "unstaged\n"
    );
    let status = String::from_utf8(git(&root, &["status", "--porcelain"])?.stdout)?;
    assert!(status.contains("M  staged.txt"), "{status}");
    assert!(status.contains(" M unstaged.txt"), "{status}");
    Ok(())
}

#[tokio::test]
async fn dream_outcome_requires_an_exact_trailer_and_propagates_errors() -> TestResult<()> {
    let outer = tempfile::tempdir()?;
    let (repository, root) = repository(outer.path()).await?;
    let cancel = CancellationToken::new();
    git(
        &root,
        &[
            "commit",
            "--allow-empty",
            "-q",
            "-m",
            "Integrate dream",
            "-m",
            "Viz-Dream-Outcome: conflicted",
        ],
    )?;
    let conflicted = String::from_utf8(git(&root, &["rev-parse", "HEAD"])?.stdout)?
        .trim()
        .to_owned();
    assert_eq!(
        repository.dream_outcome(&conflicted, &cancel).await?,
        Some(DreamOutcome::Conflicted)
    );
    git(
        &root,
        &[
            "commit",
            "--allow-empty",
            "-q",
            "-m",
            "Integrate dream",
            "-m",
            "Viz-Dream-Outcome: maybe",
        ],
    )?;
    let invalid = String::from_utf8(git(&root, &["rev-parse", "HEAD"])?.stdout)?
        .trim()
        .to_owned();
    repository
        .dream_outcome(&invalid, &cancel)
        .await
        .expect_err("a malformed dream outcome trailer must be rejected");

    std::fs::rename(root.join(".git"), root.join(".git.off"))?;
    repository
        .dream_outcome(&conflicted, &cancel)
        .await
        .expect_err("a repository without .git must report a Git error");
    Ok(())
}

#[tokio::test]
async fn revert_fresh_never_aborts_an_operator_owned_revert() -> TestResult<()> {
    let outer = tempfile::tempdir()?;
    let (repository, root) = repository(outer.path()).await?;
    let head = String::from_utf8(git(&root, &["rev-parse", "HEAD"])?.stdout)?
        .trim()
        .to_owned();
    git(&root, &["revert", "--no-commit", &head])?;
    assert!(root.join(".git/REVERT_HEAD").exists());
    let error = repository
        .revert(
            &head,
            "Revert edit\n\nViz-Run: run_fresh",
            Signature {
                name: "Test",
                email: "test@example.com",
            },
            "run_fresh",
            RevertMode::Fresh,
            &CancellationToken::new(),
        )
        .await
        .expect_err("an operator-owned interrupted revert must not be aborted");
    assert!(matches!(error, GitError::UncommittedChanges), "{error}");
    assert!(root.join(".git/REVERT_HEAD").exists());
    assert_eq!(std::fs::read_to_string(root.join("target.txt"))?, "base\n");
    let status = String::from_utf8(git(&root, &["status", "--porcelain"])?.stdout)?;
    assert!(status.contains("M  target.txt"), "{status}");
    Ok(())
}

#[tokio::test]
async fn revert_recovers_only_its_own_marker_and_staged_revert() -> TestResult<()> {
    let outer = tempfile::tempdir()?;
    let (repository, root) = repository(outer.path()).await?;
    let head = String::from_utf8(git(&root, &["rev-parse", "HEAD"])?.stdout)?
        .trim()
        .to_owned();
    git(&root, &["revert", "--no-commit", &head])?;
    std::fs::write(
        root.join(".git/VIZ_REVERT_RUN"),
        format!("run_recover\n{head}\n"),
    )?;
    assert!(root.join(".git/REVERT_HEAD").exists());
    let commit = repository
        .revert(
            &head,
            "Revert edit\n\nViz-Run: run_recover",
            Signature {
                name: "Test",
                email: "test@example.com",
            },
            "run_recover",
            RevertMode::RecoverInterrupted,
            &CancellationToken::new(),
        )
        .await?;
    assert_eq!(std::fs::read_to_string(root.join("target.txt"))?, "base\n");
    assert!(!root.join(".git/REVERT_HEAD").exists());
    assert!(!root.join(".git/VIZ_REVERT_RUN").exists());
    assert_eq!(
        commit.revision,
        String::from_utf8(git(&root, &["rev-parse", "HEAD"])?.stdout)?.trim()
    );
    let message = String::from_utf8(git(&root, &["show", "-s", "--format=%B", "HEAD"])?.stdout)?;
    assert!(
        message
            .lines()
            .any(|line| line.trim() == "Viz-Run: run_recover")
    );
    Ok(())
}

#[tokio::test]
async fn revert_recovery_refuses_operator_staged_edits() -> TestResult<()> {
    let outer = tempfile::tempdir()?;
    let (repository, root) = repository(outer.path()).await?;
    let head = String::from_utf8(git(&root, &["rev-parse", "HEAD"])?.stdout)?
        .trim()
        .to_owned();
    git(&root, &["revert", "--no-commit", &head])?;
    std::fs::write(
        root.join(".git/VIZ_REVERT_RUN"),
        format!("run_recover\n{head}\n"),
    )?;
    std::fs::write(root.join("staged.txt"), "operator\n")?;
    git(&root, &["add", "staged.txt"])?;
    let error = repository
        .revert(
            &head,
            "Revert edit\n\nViz-Run: run_recover",
            Signature {
                name: "Test",
                email: "test@example.com",
            },
            "run_recover",
            RevertMode::RecoverInterrupted,
            &CancellationToken::new(),
        )
        .await
        .expect_err("operator staged edits must not be aborted");
    assert!(matches!(error, GitError::UncommittedChanges), "{error}");
    assert!(root.join(".git/REVERT_HEAD").exists());
    assert!(root.join(".git/VIZ_REVERT_RUN").exists());
    assert_eq!(std::fs::read_to_string(root.join("target.txt"))?, "base\n");
    assert_eq!(
        std::fs::read_to_string(root.join("staged.txt"))?,
        "operator\n"
    );
    let status = String::from_utf8(git(&root, &["status", "--porcelain"])?.stdout)?;
    assert!(status.contains("M  target.txt"), "{status}");
    assert!(status.contains("M  staged.txt"), "{status}");
    Ok(())
}

#[tokio::test]
async fn revert_recovery_supports_a_root_commit() -> TestResult<()> {
    let outer = tempfile::tempdir()?;
    let root = outer.path().join("root-repo");
    std::fs::create_dir_all(&root)?;
    git(&root, &["init", "-q", "-b", "main"])?;
    git(&root, &["config", "user.name", "Test"])?;
    git(&root, &["config", "user.email", "test@example.com"])?;
    std::fs::write(root.join("root.txt"), "root\n")?;
    git(&root, &["add", "-A"])?;
    git(&root, &["commit", "-q", "-m", "root"])?;
    let target = String::from_utf8(git(&root, &["rev-parse", "HEAD"])?.stdout)?
        .trim()
        .to_owned();
    let repository = Repository::discover(&root, &CancellationToken::new()).await?;
    git(&root, &["revert", "--no-commit", &target])?;
    std::fs::write(
        root.join(".git/VIZ_REVERT_RUN"),
        format!("run_root\n{target}\n"),
    )?;
    assert!(root.join(".git/REVERT_HEAD").exists());
    repository
        .revert(
            &target,
            "Revert root\n\nViz-Run: run_root",
            Signature {
                name: "Test",
                email: "test@example.com",
            },
            "run_root",
            RevertMode::RecoverInterrupted,
            &CancellationToken::new(),
        )
        .await?;
    assert!(!root.join("root.txt").exists());
    assert!(!root.join(".git/REVERT_HEAD").exists());
    assert!(!root.join(".git/VIZ_REVERT_RUN").exists());
    let message = String::from_utf8(git(&root, &["show", "-s", "--format=%B", "HEAD"])?.stdout)?;
    assert!(
        message
            .lines()
            .any(|line| line.trim() == "Viz-Run: run_root")
    );
    Ok(())
}

#[tokio::test]
async fn commit_all_reports_post_commit_when_metadata_lookup_fails() -> TestResult<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let outer = tempfile::tempdir()?;
    let root = outer.path().join("repo");
    std::fs::create_dir_all(&root)?;
    git(&root, &["init", "-q", "-b", "main"])?;
    git(&root, &["config", "user.name", "Test"])?;
    git(&root, &["config", "user.email", "test@example.com"])?;
    std::fs::write(root.join("a.txt"), "a\n")?;
    git(&root, &["add", "-A"])?;
    git(&root, &["commit", "-q", "-m", "base"])?;
    let repository = Repository::discover(&root, &CancellationToken::new()).await?;
    let hook = root.join(".git/hooks/post-commit");
    std::fs::write(
        &hook,
        format!(
            "#!/bin/sh\necho garbage > '{}'
",
            root.join(".git/HEAD").display()
        ),
    )?;
    let mut permissions = std::fs::metadata(&hook)?.permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&hook, permissions)?;
    std::fs::write(root.join("b.txt"), "b\n")?;
    let error = repository
        .commit_all(
            "second",
            Signature {
                name: "Test",
                email: "test@example.com",
            },
            &CancellationToken::new(),
        )
        .await
        .expect_err("a post-commit metadata lookup failure must be reported");
    assert!(matches!(error, GitError::PostCommit(_)), "{error}");
    Ok(())
}

#[tokio::test]
async fn find_run_commit_requires_an_exact_trailer_and_propagates_errors() -> TestResult<()> {
    let outer = tempfile::tempdir()?;
    let (repository, root) = repository(outer.path()).await?;
    let cancel = CancellationToken::new();
    git(
        &root,
        &[
            "commit",
            "--allow-empty",
            "-q",
            "-m",
            "Run extra",
            "-m",
            "Viz-Run: run_extra",
        ],
    )?;
    assert_eq!(repository.find_run_commit("run_test", &cancel).await?, None);
    git(
        &root,
        &[
            "commit",
            "--allow-empty",
            "-q",
            "-m",
            "Run test",
            "-m",
            "Viz-Run: run_test",
        ],
    )?;
    let revision = String::from_utf8(git(&root, &["rev-parse", "HEAD"])?.stdout)?
        .trim()
        .to_owned();
    assert_eq!(
        repository.find_run_commit("run_test", &cancel).await?,
        Some(revision)
    );

    std::fs::rename(root.join(".git"), root.join(".git.off"))?;
    repository
        .find_run_commit("run_test", &cancel)
        .await
        .expect_err("a repository without .git must report a Git error");
    Ok(())
}
