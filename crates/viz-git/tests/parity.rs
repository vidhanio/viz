//! Integration tests verifying `viz-git` against the `git` CLI.

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use tempfile::tempdir;
use tokio_util::sync::CancellationToken;
use viz_git::{
    DiffContent, DiffLineKind, Error, FileDiff, FileKind, LineStats, PathKind, Repository,
    WorktreeRemoval, fast_head_branch, find_files,
};

fn git_output(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .args(args)
        .output()
        .expect("run git")
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = git_output(dir, args);
    assert!(
        output.status.success(),
        "git {:?} in {} failed: {}",
        args,
        dir.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("utf-8 git stdout")
}

fn init_repo(dir: &Path) {
    git(dir, &["init", "-b", "main"]);
    git(dir, &["config", "user.name", "Test"]);
    git(dir, &["config", "user.email", "test@example.com"]);
}

fn commit_all(dir: &Path, message: &str) {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-m", message]);
}

#[cfg(unix)]
fn make_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt as _;

    let mut perms = fs::metadata(path).expect("stat").permissions();
    perms.set_mode(perms.mode() | 0o755);
    fs::set_permissions(path, perms).expect("chmod");
}

#[tokio::test]
async fn discover_regular_subdir_linked_bare_and_non_repo() {
    let cancel = CancellationToken::new();

    // Non-repo returns NotRepository.
    let outside = tempdir().expect("outside tempdir");
    let err = Repository::discover(outside.path(), &cancel)
        .await
        .expect_err("non-repo must fail");
    assert!(matches!(err, Error::NotRepository), "got {err:?}");
    assert_eq!(fast_head_branch(outside.path()), None);

    // Regular repo and subdirectory.
    let dir = tempdir().expect("repo tempdir");
    init_repo(dir.path());
    fs::create_dir_all(dir.path().join("nested/sub")).expect("mkdir");
    fs::write(dir.path().join("nested/sub/file.txt"), "hi\n").expect("write");
    commit_all(dir.path(), "initial");

    let canonical_root = dir.path().canonicalize().expect("canonicalize root");
    let repo = Repository::discover(&dir.path().join("nested/sub"), &cancel)
        .await
        .expect("discover from subdir");
    assert_eq!(
        repo.identity().checkout.as_deref(),
        Some(canonical_root.as_path())
    );
    assert_eq!(
        repo.identity().main_checkout.as_deref(),
        Some(canonical_root.as_path())
    );
    assert!(!repo.identity().linked);
    assert_eq!(
        repo.branch(&cancel).await.expect("branch").as_deref(),
        Some("main")
    );
    assert_eq!(
        fast_head_branch(&dir.path().join("nested/sub")),
        Some(Some("main".to_owned()))
    );

    // Linked worktree.
    let wt_parent = tempdir().expect("wt parent");
    let wt_path = wt_parent.path().join("wt-feat");
    repo.add_worktree_from(&wt_path, "feat", "HEAD", &cancel)
        .await
        .expect("add worktree");
    let canonical_wt = wt_path.canonicalize().expect("canonicalize wt");
    let wt_repo = Repository::discover(&wt_path, &cancel)
        .await
        .expect("discover wt");
    assert!(wt_repo.identity().linked);
    assert_eq!(
        wt_repo.identity().checkout.as_deref(),
        Some(canonical_wt.as_path())
    );
    assert_eq!(
        wt_repo.identity().main_checkout.as_deref(),
        Some(canonical_root.as_path())
    );
    assert_eq!(wt_repo.identity().common_dir, repo.identity().common_dir);
    assert_eq!(fast_head_branch(&wt_path), Some(Some("feat".to_owned())));

    // Detached HEAD.
    git(&wt_path, &["checkout", "--detach", "HEAD"]);
    assert_eq!(
        wt_repo.branch(&cancel).await.expect("detached branch"),
        None
    );
    assert_eq!(fast_head_branch(&wt_path), Some(None));

    // Bare repository.
    let bare = tempdir().expect("bare tempdir");
    git(bare.path(), &["init", "--bare", "-b", "main"]);
    let bare_repo = Repository::discover(bare.path(), &cancel)
        .await
        .expect("discover bare");
    assert_eq!(bare_repo.identity().checkout, None);
    assert_eq!(bare_repo.identity().main_checkout, None);
    assert!(!bare_repo.identity().linked);
}

#[tokio::test]
async fn changes_and_hunks_match_git_across_renames_binary_and_mode() {
    let cancel = CancellationToken::new();
    let dir = tempdir().expect("tempdir");
    init_repo(dir.path());
    fs::write(dir.path().join(".gitignore"), "*.log\n").expect("gitignore");
    fs::write(
        dir.path().join("rename_me.txt"),
        "line1\nline2\nline3\nline4\n",
    )
    .expect("rename source");
    fs::write(dir.path().join("script.sh"), "#!/bin/sh\necho ok\n").expect("script");
    fs::write(dir.path().join("edit.txt"), "a\nb\nc\n").expect("edit");
    commit_all(dir.path(), "initial");

    // Staged rename + staged modification + staged binary add.
    git(dir.path(), &["mv", "rename_me.txt", "renamed.txt"]);
    fs::write(dir.path().join("edit.txt"), "a\nb2\nc\nd\n").expect("edit staged");
    fs::write(dir.path().join("bin.dat"), b"\x00\x01\x02\xffbinary").expect("binary");
    git(dir.path(), &["add", "edit.txt", "bin.dat"]);

    // Unstaged modification + executable bit change + untracked + ignored.
    fs::write(dir.path().join("edit.txt"), "a\nb2\nc\nd\ne\n").expect("edit unstaged");
    #[cfg(unix)]
    make_executable(&dir.path().join("script.sh"));
    fs::write(dir.path().join("untracked.txt"), "u1\nu2\n").expect("untracked");
    fs::write(dir.path().join("skip.log"), "ignored\n").expect("ignored");

    let repo = Repository::discover(dir.path(), &cancel)
        .await
        .expect("discover");
    let changes = repo.changes(&cancel).await.expect("changes");

    // Compare text line counts against `git diff --numstat`.
    let parse_numstat = |text: &str| -> (usize, usize) {
        let mut added = 0;
        let mut removed = 0;
        for line in text.lines() {
            let mut cols = line.split('\t');
            if let (Some(a), Some(r)) = (cols.next(), cols.next())
                && let (Ok(a), Ok(r)) = (a.parse::<usize>(), r.parse::<usize>())
            {
                added += a;
                removed += r;
            }
        }
        (added, removed)
    };
    let (git_staged_add, git_staged_rem) =
        parse_numstat(&git(dir.path(), &["diff", "--cached", "--numstat"]));
    let (git_unstaged_add, git_unstaged_rem) =
        parse_numstat(&git(dir.path(), &["diff", "--numstat"]));

    let gix_staged: (usize, usize) = changes
        .staged
        .iter()
        .filter_map(|f| f.stats)
        .fold((0, 0), |(a, r), s| (a + s.added, r + s.removed));
    assert_eq!(gix_staged, (git_staged_add, git_staged_rem));

    let gix_unstaged_tracked: (usize, usize) = changes
        .unstaged
        .iter()
        .filter(|f| f.kind != FileKind::Untracked)
        .filter_map(|f| f.stats)
        .fold((0, 0), |(a, r), s| (a + s.added, r + s.removed));
    assert_eq!(gix_unstaged_tracked, (git_unstaged_add, git_unstaged_rem));

    // Verify rename detection.
    assert!(changes.staged.iter().any(|f| {
        f.kind == FileKind::Renamed
            && f.old_path.as_deref() == Some(Path::new("rename_me.txt"))
            && f.new_path.as_deref() == Some(Path::new("renamed.txt"))
    }));
    // Ignored file must not appear.
    assert!(
        !changes
            .unstaged
            .iter()
            .any(|f| f.new_path.as_deref() == Some(Path::new("skip.log")))
    );
    // Untracked file must appear with line stats.
    assert!(changes.unstaged.iter().any(|f| {
        f.kind == FileKind::Untracked
            && f.new_path.as_deref() == Some(Path::new("untracked.txt"))
            && f.stats
                == Some(LineStats {
                    added: 2,
                    removed: 0,
                })
    }));

    let diff = repo.diff(64 * 1024, &cancel).await.expect("diff");
    assert!(!diff.truncated);
    assert_diff_parity(
        dir.path(),
        &diff,
        (git_staged_add, git_staged_rem),
        (git_unstaged_add, git_unstaged_rem),
    );
    assert!(diff.staged.iter().any(|file| {
        file.file.new_path.as_deref() == Some(Path::new("bin.dat"))
            && file.content == DiffContent::Binary
    }));
    #[cfg(unix)]
    assert!(diff.unstaged.iter().any(|file| {
        file.file.new_path.as_deref() == Some(Path::new("script.sh"))
            && file.old_mode == Some(0o100_644)
            && file.new_mode == Some(0o100_755)
    }));
}

fn assert_diff_parity(
    path: &Path,
    diff: &viz_git::Diff,
    staged: (usize, usize),
    unstaged: (usize, usize),
) {
    let hunk_counts = |files: &[FileDiff]| {
        files
            .iter()
            .filter(|diff| diff.file.kind != FileKind::Untracked)
            .filter_map(|diff| match &diff.content {
                DiffContent::Text(hunks) => Some(hunks),
                _ => None,
            })
            .flatten()
            .flat_map(|hunk| &hunk.lines)
            .fold((0, 0), |(added, removed), (kind, _)| match kind {
                DiffLineKind::Add => (added + 1, removed),
                DiffLineKind::Remove => (added, removed + 1),
                DiffLineKind::Context => (added, removed),
            })
    };
    assert_eq!(hunk_counts(&diff.staged), staged);
    assert_eq!(hunk_counts(&diff.unstaged), unstaged);
    for (flags, files) in [
        (&["diff", "--name-only", "--cached"][..], &diff.staged),
        (&["diff", "--name-only"][..], &diff.unstaged),
    ] {
        let expected = git(path, flags);
        let paths: BTreeSet<_> = files
            .iter()
            .filter(|diff| diff.file.kind != FileKind::Untracked)
            .filter_map(|diff| diff.file.new_path.as_ref().or(diff.file.old_path.as_ref()))
            .map(PathBuf::as_path)
            .collect();
        assert_eq!(paths, expected.lines().map(Path::new).collect());
    }
}

#[tokio::test]
async fn merge_conflict_appears_only_in_unstaged_and_blocks_clean_check() {
    let cancel = CancellationToken::new();
    let dir = tempdir().expect("tempdir");
    init_repo(dir.path());
    fs::write(dir.path().join("shared.txt"), "base\n").expect("base");
    commit_all(dir.path(), "base");

    git(dir.path(), &["checkout", "-b", "side"]);
    fs::write(dir.path().join("shared.txt"), "side\n").expect("side");
    commit_all(dir.path(), "side");

    git(dir.path(), &["checkout", "main"]);
    fs::write(dir.path().join("shared.txt"), "main\n").expect("main");
    commit_all(dir.path(), "main");

    let merge = git_output(dir.path(), &["merge", "side"]);
    assert!(!merge.status.success(), "merge should conflict");

    let repo = Repository::discover(dir.path(), &cancel)
        .await
        .expect("discover");
    let err = repo
        .require_clean(&cancel)
        .await
        .expect_err("conflict must fail require_clean");
    assert!(matches!(err, Error::Conflicted), "got {err:?}");

    let changes = repo.changes(&cancel).await.expect("changes");
    assert!(
        changes.staged.is_empty(),
        "conflicted path must not appear in staged: {:?}",
        changes.staged
    );
    assert_eq!(changes.unstaged.len(), 1);
    assert_eq!(changes.unstaged[0].kind, FileKind::Conflicted);
    assert_eq!(
        changes.unstaged[0].new_path.as_deref(),
        Some(Path::new("shared.txt"))
    );
    assert_eq!(changes.unstaged[0].stats, None);

    let diff = repo.diff(64 * 1024, &cancel).await.expect("diff");
    assert_eq!(diff.unstaged[0].file.kind, FileKind::Conflicted);
    assert_eq!(diff.unstaged[0].content, DiffContent::Unavailable);
}

#[tokio::test]
async fn branches_upstreams_defaults_and_checked_out_elsewhere() {
    let cancel = CancellationToken::new();

    // Standalone repo without remote uses init.defaultBranch.
    let solo = tempdir().expect("solo");
    init_repo(solo.path());
    git(solo.path(), &["config", "init.defaultBranch", "main"]);
    fs::write(solo.path().join("a.txt"), "a\n").expect("write");
    commit_all(solo.path(), "init");
    let solo_repo = Repository::discover(solo.path(), &cancel)
        .await
        .expect("discover solo");
    let solo_branches = solo_repo.branches(&cancel).await.expect("solo branches");
    assert_eq!(solo_branches.default.as_deref(), Some("main"));

    // Repo with remote origin and linked worktree.
    let origin = tempdir().expect("origin");
    git(origin.path(), &["init", "--bare", "-b", "trunk"]);
    let work = tempdir().expect("work");
    git(
        work.path(),
        &["clone", origin.path().to_str().expect("origin path"), "."],
    );
    git(work.path(), &["config", "user.name", "Test"]);
    git(work.path(), &["config", "user.email", "test@example.com"]);
    git(work.path(), &["checkout", "-b", "trunk"]);
    fs::write(work.path().join("readme.md"), "hello\n").expect("write");
    commit_all(work.path(), "init");
    git(work.path(), &["push", "-u", "origin", "trunk"]);
    git(work.path(), &["remote", "set-head", "origin", "trunk"]);

    let repo = Repository::discover(work.path(), &cancel)
        .await
        .expect("discover work");
    let wt_parent = tempdir().expect("wt parent");
    let wt_path = wt_parent.path().join("topic");
    repo.add_worktree_from(&wt_path, "topic", "trunk", &cancel)
        .await
        .expect("add wt");

    let branches = repo.branches(&cancel).await.expect("branches");
    assert_eq!(branches.default.as_deref(), Some("trunk"));

    let trunk = branches
        .entries
        .iter()
        .find(|b| !b.remote && b.name == "trunk")
        .expect("local trunk");
    assert_eq!(trunk.upstream.as_deref(), Some("origin/trunk"));
    assert!(!trunk.checked_out_elsewhere);

    let topic = branches
        .entries
        .iter()
        .find(|b| !b.remote && b.name == "topic")
        .expect("local topic");
    assert_eq!(
        topic.upstream, None,
        "worktree branch must not set upstream"
    );
    assert!(topic.checked_out_elsewhere);

    assert!(
        branches
            .entries
            .iter()
            .any(|b| b.remote && b.name == "origin/trunk")
    );
    assert!(
        !branches.entries.iter().any(|b| b.name == "origin/HEAD"),
        "symbolic remote HEAD must be skipped"
    );
}

#[tokio::test]
async fn worktree_add_list_remove_lock_and_discard_branch() {
    let cancel = CancellationToken::new();
    let dir = tempdir().expect("repo");
    init_repo(dir.path());
    fs::write(dir.path().join("file.txt"), "hello\n").expect("write");
    commit_all(dir.path(), "initial");

    let repo = Repository::discover(dir.path(), &cancel)
        .await
        .expect("discover");
    let wt_parent = tempdir().expect("wt parent");
    let wt_path = wt_parent.path().join("wt1");

    repo.add_worktree_from(&wt_path, "feature/one", "HEAD", &cancel)
        .await
        .expect("add worktree");

    // Verify git agrees on status, worktree list, and no upstream.
    assert_eq!(git(&wt_path, &["status", "--porcelain"]), "");
    assert!(
        !git_output(&wt_path, &["config", "branch.feature/one.remote"])
            .status
            .success()
    );
    let gix_wts = repo.worktrees(&cancel).await.expect("worktrees");
    assert_eq!(gix_wts.len(), 2);
    assert_eq!(gix_wts[0].branch.as_deref(), Some("main"));
    assert_eq!(gix_wts[1].branch.as_deref(), Some("feature/one"));
    assert!(!gix_wts[1].locked);
    assert!(!gix_wts[1].prunable);

    // Reusing an existing checked-out branch must fail without removing it.
    let wt2 = wt_parent.path().join("wt2");
    assert!(
        repo.add_worktree_from(&wt2, "feature/one", "HEAD", &cancel)
            .await
            .is_err()
    );
    assert!(!wt2.exists());

    // Reusing an existing unchecked-out branch at the same commit must also
    // fail and leave the branch intact.
    git(dir.path(), &["branch", "existing", "HEAD"]);
    let wt_existing = wt_parent.path().join("wt-existing");
    let err = repo
        .add_worktree_from(&wt_existing, "existing", "HEAD", &cancel)
        .await
        .expect_err("existing branch at same commit must be refused");
    assert!(matches!(err, Error::Invalid(_)), "got {err:?}");
    assert!(!wt_existing.exists());
    assert!(
        !git(
            dir.path(),
            &["rev-parse", "--verify", "refs/heads/existing"]
        )
        .is_empty(),
        "existing branch must still exist"
    );

    // Discarding a checked-out branch must fail.
    let err = repo
        .discard_branch("feature/one", &cancel)
        .await
        .expect_err("checked out branch cannot be discarded");
    assert!(matches!(err, Error::Invalid(_)), "got {err:?}");

    // Dirty worktree is refused by Clean removal.
    fs::write(wt_path.join("untracked.txt"), "dirty\n").expect("dirty");
    let err = repo
        .remove_worktree(&wt_path, &cancel)
        .await
        .expect_err("dirty worktree must be refused");
    assert!(matches!(err, Error::Dirty), "got {err:?}");

    // Locked worktree is refused even by Discard removal.
    git(
        dir.path(),
        &["worktree", "lock", wt_path.to_str().expect("wt path")],
    );
    let locked_wts = repo.worktrees(&cancel).await.expect("worktrees");
    assert!(locked_wts[1].locked);
    assert!(
        repo.remove_worktree_with(&wt_path, WorktreeRemoval::Discard, &cancel)
            .await
            .is_err()
    );

    // Unlock, then Discard removal succeeds, then branch discard succeeds.
    git(
        dir.path(),
        &["worktree", "unlock", wt_path.to_str().expect("wt path")],
    );
    repo.remove_worktree_with(&wt_path, WorktreeRemoval::Discard, &cancel)
        .await
        .expect("discard worktree");
    assert!(!wt_path.exists());
    repo.discard_branch("feature/one", &cancel)
        .await
        .expect("discard branch");

    // Cross-check: git can remove a worktree created by gix, and fsck is clean.
    let wt3 = wt_parent.path().join("wt3");
    repo.add_worktree_from(&wt3, "feature/two", "HEAD", &cancel)
        .await
        .expect("add wt3");
    git(
        dir.path(),
        &["worktree", "remove", wt3.to_str().expect("wt3 path")],
    );
    repo.discard_branch("feature/two", &cancel)
        .await
        .expect("discard branch two");
    git(dir.path(), &["fsck", "--strict"]);
}

#[cfg(unix)]
#[tokio::test]
async fn post_checkout_hook_runs_and_rolls_back_on_failure() {
    let cancel = CancellationToken::new();
    let dir = tempdir().expect("repo");
    init_repo(dir.path());
    fs::write(dir.path().join("a.txt"), "hello\n").expect("write");
    commit_all(dir.path(), "initial");
    let head = git(dir.path(), &["rev-parse", "HEAD"]).trim().to_owned();

    // 1. Default .git/hooks/post-checkout succeeds and observes right args +
    //    cwd.
    let hooks_dir = dir.path().join(".git/hooks");
    fs::create_dir_all(&hooks_dir).expect("mkdir hooks");
    let hook = hooks_dir.join("post-checkout");
    fs::write(
        &hook,
        "#!/bin/sh\nprintf '%s|%s|%s|%s\n' \"$1\" \"$2\" \"$3\" \"$(git rev-parse --show-toplevel)\" > .hook-ran\n",
    )
    .expect("write hook");
    make_executable(&hook);

    let repo = Repository::discover(dir.path(), &cancel)
        .await
        .expect("discover");
    let wt_parent = tempdir().expect("wt parent");
    let wt1 = wt_parent.path().join("wt-ok");
    repo.add_worktree_from(&wt1, "hook-ok", "HEAD", &cancel)
        .await
        .expect("add wt with hook");
    let recorded = fs::read_to_string(wt1.join(".hook-ran")).expect("hook output");
    let canonical_wt1 = wt1.canonicalize().expect("canonical wt1");
    assert_eq!(
        recorded.trim(),
        format!(
            "0000000000000000000000000000000000000000|{head}|1|{}",
            canonical_wt1.display()
        )
    );

    // 2. Failing post-checkout hook rolls back both worktree and branch.
    fs::write(&hook, "#!/bin/sh\necho 'boom from hook' >&2\nexit 7\n").expect("write fail hook");
    make_executable(&hook);
    let wt2 = wt_parent.path().join("wt-fail");
    let err = repo
        .add_worktree_from(&wt2, "hook-fail", "HEAD", &cancel)
        .await
        .expect_err("failing hook must fail add_worktree_from");
    match err {
        Error::Hook { message, .. } => assert!(message.contains("boom from hook"), "got {message}"),
        other => panic!("expected Error::Hook, got {other:?}"),
    }
    assert!(!wt2.exists(), "failed hook must roll back worktree dir");
    let branches = repo.branches(&cancel).await.expect("branches");
    assert!(
        !branches.entries.iter().any(|b| b.name == "hook-fail"),
        "failed hook must roll back created branch"
    );

    // 3. Relative core.hooksPath is respected.
    fs::remove_file(&hook).expect("remove default hook");
    let custom_hooks = dir.path().join("custom-hooks");
    fs::create_dir_all(&custom_hooks).expect("mkdir custom hooks");
    let custom_hook = custom_hooks.join("post-checkout");
    fs::write(&custom_hook, "#!/bin/sh\necho custom > .custom-hook\n").expect("write custom hook");
    make_executable(&custom_hook);
    commit_all(dir.path(), "add custom hooks dir");
    git(dir.path(), &["config", "core.hooksPath", "custom-hooks"]);

    let wt3 = wt_parent.path().join("wt-custom");
    repo.add_worktree_from(&wt3, "hook-custom", "HEAD", &cancel)
        .await
        .expect("add wt with custom hooksPath");
    assert_eq!(
        fs::read_to_string(wt3.join(".custom-hook"))
            .expect("custom hook output")
            .trim(),
        "custom"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn attribute_filter_applied_on_worktree_add() {
    let cancel = CancellationToken::new();
    let dir = tempdir().expect("repo");
    init_repo(dir.path());
    git(
        dir.path(),
        &["config", "filter.rot.clean", "tr 'a-z' 'n-za-m'"],
    );
    git(
        dir.path(),
        &["config", "filter.rot.smudge", "tr 'a-z' 'n-za-m'"],
    );
    fs::write(dir.path().join(".gitattributes"), "*.enc filter=rot\n").expect("gitattributes");
    fs::write(dir.path().join("secret.enc"), "hello\n").expect("secret");
    commit_all(dir.path(), "filtered file");

    // Verify git stored the cleaned form in the object database.
    assert_eq!(git(dir.path(), &["show", "HEAD:secret.enc"]), "uryyb\n");

    let repo = Repository::discover(dir.path(), &cancel)
        .await
        .expect("discover");
    let wt_parent = tempdir().expect("wt parent");
    let wt_path = wt_parent.path().join("wt-filter");
    repo.add_worktree_from(&wt_path, "filtered", "HEAD", &cancel)
        .await
        .expect("add wt");
    assert_eq!(
        fs::read_to_string(wt_path.join("secret.enc")).expect("read smudged"),
        "hello\n"
    );
    assert_eq!(git(&wt_path, &["status", "--porcelain"]), "");
}

#[tokio::test]
async fn require_clean_checks_staged_unstaged_untracked_and_ignores_ignored() {
    let cancel = CancellationToken::new();
    let dir = tempdir().expect("repo");
    init_repo(dir.path());
    fs::write(dir.path().join(".gitignore"), "ignored.tmp\n").expect("gitignore");
    fs::write(dir.path().join("a.txt"), "one\n").expect("a");
    commit_all(dir.path(), "initial");

    let repo = Repository::discover(dir.path(), &cancel)
        .await
        .expect("discover");
    repo.require_clean(&cancel).await.expect("clean initially");

    // Ignored file leaves repo clean.
    fs::write(dir.path().join("ignored.tmp"), "skip\n").expect("ignored");
    repo.require_clean(&cancel)
        .await
        .expect("ignored file is clean");

    // Untracked file makes repo dirty.
    fs::write(dir.path().join("new.txt"), "untracked\n").expect("untracked");
    assert!(matches!(
        repo.require_clean(&cancel).await,
        Err(Error::Dirty)
    ));
    fs::remove_file(dir.path().join("new.txt")).expect("rm untracked");

    // Staged change makes repo dirty.
    fs::write(dir.path().join("a.txt"), "two\n").expect("modify");
    git(dir.path(), &["add", "a.txt"]);
    assert!(matches!(
        repo.require_clean(&cancel).await,
        Err(Error::Dirty)
    ));

    // Unstaged change (after reset) makes repo dirty.
    git(dir.path(), &["reset", "HEAD", "--", "a.txt"]);
    assert!(matches!(
        repo.require_clean(&cancel).await,
        Err(Error::Dirty)
    ));
}

#[tokio::test]
async fn find_files_matches_git_ls_files_in_root_subdir_and_non_git() {
    let cancel = CancellationToken::new();
    let dir = tempdir().expect("repo");
    init_repo(dir.path());
    fs::write(dir.path().join(".gitignore"), "*.ignored\nbuild/\n").expect("gitignore");
    fs::create_dir_all(dir.path().join("sub/deep")).expect("mkdir sub");
    fs::create_dir_all(dir.path().join("build")).expect("mkdir build");
    fs::write(dir.path().join("root.rs"), "fn main() {}\n").expect("root.rs");
    fs::write(dir.path().join("sub/tracked.rs"), "pub fn a() {}\n").expect("tracked");
    fs::write(dir.path().join("sub/deep/leaf.rs"), "pub fn b() {}\n").expect("leaf");
    commit_all(dir.path(), "initial");

    fs::write(dir.path().join("sub/untracked.rs"), "pub fn c() {}\n").expect("untracked");
    fs::write(dir.path().join("sub/skip.ignored"), "nope\n").expect("ignored");
    fs::write(dir.path().join("build/out.o"), "nope\n").expect("ignored dir");

    // Compare file list at repo root against `git ls-files`.
    let git_files: BTreeSet<PathBuf> = git(
        dir.path(),
        &["ls-files", "--cached", "--others", "--exclude-standard"],
    )
    .lines()
    .map(PathBuf::from)
    .collect();
    let matches = find_files(dir.path(), "", 100, &cancel)
        .await
        .expect("find_files root");
    let found_files: BTreeSet<PathBuf> = matches
        .iter()
        .filter(|m| m.kind == PathKind::File)
        .map(|m| m.path.clone())
        .collect();
    let found_dirs: BTreeSet<PathBuf> = matches
        .iter()
        .filter(|m| m.kind == PathKind::Directory)
        .map(|m| m.path.clone())
        .collect();
    assert_eq!(found_files, git_files);
    assert!(found_dirs.contains(Path::new("sub")));
    assert!(found_dirs.contains(Path::new("sub/deep")));
    assert!(!found_dirs.contains(Path::new("build")));

    // Subdirectory search returns paths relative to `sub/` including untracked.
    let sub_matches = find_files(&dir.path().join("sub"), "", 100, &cancel)
        .await
        .expect("find_files sub");
    let sub_files: BTreeSet<PathBuf> = sub_matches
        .iter()
        .filter(|m| m.kind == PathKind::File)
        .map(|m| m.path.clone())
        .collect();
    let expected_sub: BTreeSet<PathBuf> = ["tracked.rs", "deep/leaf.rs", "untracked.rs"]
        .into_iter()
        .map(PathBuf::from)
        .collect();
    assert_eq!(sub_files, expected_sub);

    // Non-git fallback still walks files and respects .gitignore.
    let plain = tempdir().expect("plain");
    fs::write(plain.path().join(".gitignore"), "*.tmp\n").expect("gitignore");
    fs::write(plain.path().join("keep.txt"), "ok\n").expect("keep");
    fs::write(plain.path().join("drop.tmp"), "no\n").expect("drop");
    let plain_matches = find_files(plain.path(), "", 100, &cancel)
        .await
        .expect("find_files plain");
    assert!(
        plain_matches
            .iter()
            .any(|m| m.path == Path::new("keep.txt"))
    );
    assert!(
        !plain_matches
            .iter()
            .any(|m| m.path == Path::new("drop.tmp"))
    );
}

#[tokio::test]
async fn watch_notifies_on_relevant_change_and_ignores_gitignored() {
    let cancel = CancellationToken::new();
    let dir = tempdir().expect("repo");
    init_repo(dir.path());
    fs::write(dir.path().join(".gitignore"), "*.log\n").expect("gitignore");
    fs::write(dir.path().join("tracked.txt"), "v1\n").expect("tracked");
    commit_all(dir.path(), "initial");

    let repo = Repository::discover(dir.path(), &cancel)
        .await
        .expect("discover");
    let mut watch = repo
        .watch(Duration::from_millis(50), &cancel)
        .await
        .expect("watch");

    // Writing an ignored file must not trigger a status change.
    fs::write(dir.path().join("noise.log"), "ignored\n").expect("write ignored");
    assert!(
        tokio::time::timeout(Duration::from_millis(250), watch.changed(&cancel))
            .await
            .is_err(),
        "ignored file should not notify watcher"
    );

    // Writing a tracked file must trigger a status change.
    fs::write(dir.path().join("tracked.txt"), "v2\n").expect("write tracked");
    tokio::time::timeout(Duration::from_secs(2), watch.changed(&cancel))
        .await
        .expect("watcher should notify within timeout")
        .expect("watch changed ok");
}
