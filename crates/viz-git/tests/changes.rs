//! Identities reported for paths and Git object kinds that text parsing loses.

use std::{
    error::Error,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use tokio_util::sync::CancellationToken;
use viz_git::{ChangedFile, DiffContent, FileDiff, FileKind, Repository};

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

fn path(path: &Path) -> TestResult<&str> {
    path.to_str()
        .ok_or_else(|| std::io::Error::other("test path is not UTF-8").into())
}

fn init_repository(outer: &Path) -> TestResult<(PathBuf, PathBuf)> {
    let root = outer.join("space \" b").join("repo");
    std::fs::create_dir_all(&root)?;
    git(&root, &["init", "-q", "-b", "main"])?;
    git(&root, &["config", "user.name", "Test"])?;
    git(&root, &["config", "user.email", "test@example.com"])?;
    git(&root, &["config", "diff.external", "false"])?;

    std::fs::write(root.join("target.txt"), "target\n")?;
    std::fs::write(root.join("plain file"), "before\n")?;
    std::fs::write(root.join("conflict.txt"), "base\n")?;
    let weird = root.join("dir with \" b").join("file name.txt");
    std::fs::create_dir_all(weird.parent().ok_or("weird parent")?)?;
    std::fs::write(&weird, "before\n")?;
    git(&root, &["add", "-A"])?;
    git(&root, &["commit", "-q", "-m", "base"])?;
    add_submodule(outer, &root)?;
    Ok((root, weird))
}

fn add_submodule(outer: &Path, root: &Path) -> TestResult<()> {
    let source = outer.join("sub source");
    std::fs::create_dir_all(&source)?;
    git(&source, &["init", "-q", "-b", "main"])?;
    git(&source, &["config", "user.name", "Test"])?;
    git(&source, &["config", "user.email", "test@example.com"])?;
    std::fs::write(source.join("sub.txt"), "sub\n")?;
    git(&source, &["add", "-A"])?;
    git(&source, &["commit", "-q", "-m", "sub"])?;
    git(
        root,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "--",
            path(&source)?,
            "mod ule",
        ],
    )?;
    git(root, &["commit", "-q", "-m", "submodule"])?;
    Ok(())
}

fn create_conflict(root: &Path) -> TestResult<()> {
    git(root, &["branch", "other"])?;
    git(root, &["checkout", "-q", "other"])?;
    git(root, &["rm", "-q", "--", "conflict.txt"])?;
    git(root, &["commit", "-q", "-m", "delete conflict"])?;
    git(root, &["checkout", "-q", "main"])?;
    std::fs::write(root.join("conflict.txt"), "main\n")?;
    git(root, &["add", "--", "conflict.txt"])?;
    git(root, &["commit", "-q", "-m", "modify conflict"])?;
    let merge = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["merge", "--no-ff", "other"])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .output()?;
    if merge.status.success() {
        return Err(std::io::Error::other("merge should stop on modify/delete").into());
    }
    Ok(())
}

fn stage_edits(root: &Path, weird: &Path) -> TestResult<()> {
    let module = root.join("mod ule");
    git(&module, &["config", "user.name", "Test"])?;
    git(&module, &["config", "user.email", "test@example.com"])?;
    std::fs::write(module.join("sub.txt"), "sub changed\n")?;
    git(&module, &["add", "-A"])?;
    git(&module, &["commit", "-q", "-m", "change"])?;
    git(root, &["add", "--", "mod ule"])?;

    std::fs::remove_file(root.join("plain file"))?;
    std::os::unix::fs::symlink("target.txt", root.join("plain file"))?;
    git(root, &["add", "--", "plain file"])?;
    std::fs::write(weird, "after\n")?;
    Ok(())
}

fn changed<'a>(files: &'a [ChangedFile], path: &str) -> TestResult<&'a ChangedFile> {
    files
        .iter()
        .find(|file| file.new_path.as_deref() == Some(Path::new(path)))
        .ok_or_else(|| std::io::Error::other(format!("missing change for {path}")).into())
}

fn diff<'a>(files: &'a [FileDiff], path: &str) -> TestResult<&'a FileDiff> {
    files
        .iter()
        .find(|file| file.file.new_path.as_deref() == Some(Path::new(path)))
        .ok_or_else(|| std::io::Error::other(format!("missing diff for {path}")).into())
}

#[tokio::test]
async fn reports_exact_paths_and_git_kinds() -> TestResult<()> {
    let outer = tempfile::tempdir()?;
    let (root, weird) = init_repository(outer.path())?;
    create_conflict(&root)?;
    stage_edits(&root, &weird)?;

    let cancel = CancellationToken::new();
    let repo = Repository::discover(&root, &cancel).await?;
    let changes = repo.changes(1_000_000, &cancel).await?;
    let plain = changed(&changes.staged, "plain file")?;
    assert_eq!(plain.kind, FileKind::TypeChanged);
    assert_eq!(plain.old_path, plain.new_path);
    assert_eq!(plain.new_path, Some(PathBuf::from("plain file")));

    let module_change = changed(&changes.staged, "mod ule")?;
    assert_eq!(module_change.kind, FileKind::Modified);
    let repository_diff = repo.diff(1_000_000, &cancel).await?;
    let plain_diff = diff(&repository_diff.staged, "plain file")?;
    assert!(matches!(plain_diff.content, DiffContent::Text(_)));
    let module_diff = diff(&repository_diff.staged, "mod ule")?;
    assert_eq!(module_diff.new_mode, Some(0o160_000));
    assert_eq!(module_diff.content, DiffContent::Submodule);

    let conflict = changed(&changes.unstaged, "conflict.txt")?;
    assert_eq!(conflict.kind, FileKind::Conflicted);

    let spaced = changed(&changes.unstaged, "dir with \" b/file name.txt")?;
    assert_eq!(spaced.kind, FileKind::Modified);
    assert_eq!(
        spaced.new_path.as_deref(),
        Some(Path::new("dir with \" b/file name.txt"))
    );
    Ok(())
}
