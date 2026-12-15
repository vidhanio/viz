//! Bot configuration, names, homes, history, reminders, schedules, dreams, and
//! conflicts.

#![expect(
    clippy::too_many_lines,
    reason = "each test is one end-to-end workflow whose steps read in order; \
              splitting a scenario across helpers hides the sequence it proves"
)]

use sqlx::Connection as _;

use crate::support::*;

/// Edits and reverts survive removal of a declaration and reactivation.
#[tokio::test]
async fn a_bots_history_is_its_undo() -> Result<()> {
    let daemon = Daemon::new()?;
    let original = fs::read_to_string(&daemon.config)?;
    daemon.declare("[bots.reviewer]\nname = \"Reviewer\"")?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let (_, created) = daemon
            .cli_json(&["bot", "show", "--json", "reviewer"])
            .await?;
        ensure!(
            created["definition"]["valid"]["name"] == "Reviewer",
            "the new bot has no name: {created}"
        );
        let repo = PathBuf::from(created["path"].as_str().context("no bot path")?);
        let starter = fs::read_to_string(repo.join("MEMORY.md"))?;
        let (_, home) = daemon
            .cli_json(&["bot", "home", "--json", "reviewer"])
            .await?;
        let home: ThreadId = home["thread"].as_str().context("no home thread")?.parse()?;
        let run = send(&client, home, "remember terse").await?;
        wait_answer(&client, home, run).await?;
        let (_, history) = daemon
            .cli_json(&["bot", "history", "--json", "reviewer"])
            .await?;
        let summaries: Vec<_> = history
            .as_array()
            .context("history is not a list")?
            .iter()
            .map(|commit| commit["summary"].as_str().unwrap_or_default())
            .collect();
        ensure!(
            summaries == [format!("Run {run}"), "Create Reviewer".to_owned()],
            "the run's edit is not its own commit: {history}"
        );
        let edit = history[0]["revision"].as_str().context("no revision")?;
        daemon.cli(&["bot", "revert", "reviewer", edit]).await?;
        ensure!(
            fs::read_to_string(repo.join("MEMORY.md"))? == starter,
            "reverting the run's edit did not restore the file"
        );
        let (_, history) = daemon
            .cli_json(&["bot", "history", "--json", "reviewer"])
            .await?;
        ensure!(
            history.as_array().map(Vec::len) == Some(3),
            "the revert is not a commit of its own: {history}"
        );

        stop(&mut server).await?;
        fs::write(&daemon.config, original)?;
        server = daemon.spawn()?;
        let client = connect(&mut server, &daemon.endpoint()).await?;
        ensure!(
            client
                .hello()
                .bots
                .iter()
                .any(|bot| bot.handle.as_str() == "reviewer" && !bot.declared),
            "hello did not describe the retained undeclared bot: {:?}",
            client.hello().bots
        );
        let (_, listed) = daemon.cli_json(&["bot", "list", "--json"]).await?;
        ensure!(listed[0]["definition"] == "undeclared", "{listed}");
        ensure!(
            !daemon
                .cli_status(&["bot", "home", "reviewer"])
                .await?
                .status
                .success()
        );
        ensure!(fs::read_to_string(repo.join("MEMORY.md"))? == starter);
        stop(&mut server).await?;
        daemon.declare("[bots.reviewer]")?;
        server = daemon.spawn()?;
        connect(&mut server, &daemon.endpoint()).await?;
        let (_, restored) = daemon
            .cli_json(&["bot", "history", "--json", "reviewer"])
            .await?;
        ensure!(history == restored);
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("bot history test timed out")?
}

/// Oversized bot display names fail server startup with a clear configuration
/// error rather than blowing the `Hello` frame budget.
#[tokio::test]
async fn an_oversized_bot_name_fails_startup() -> Result<()> {
    let daemon = Daemon::new()?;
    let long_name = "a".repeat(300);
    daemon.declare(&format!("[bots.keeper]\nname = \"{long_name}\""))?;
    let output = daemon.command()?.output().await?;
    ensure!(
        !output.status.success(),
        "server unexpectedly accepted an oversized bot display name"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    ensure!(
        stderr.contains("display name") && stderr.contains("limit"),
        "expected bot display name limit error, got: {stderr}"
    );
    Ok(())
}

/// Reading a bot's history and rendering its home context never commit its
/// dirty working tree; only settling a run does.
#[tokio::test]
async fn a_bots_reads_never_commit_dirty_files() -> Result<()> {
    let daemon = Daemon::new()?;
    daemon.declare("[bots.reviewer]")?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let (_, created) = daemon
            .cli_json(&["bot", "show", "--json", "reviewer"])
            .await?;
        let repo = PathBuf::from(created["path"].as_str().context("no bot path")?);
        let (_, home) = daemon
            .cli_json(&["bot", "home", "--json", "reviewer"])
            .await?;
        let home: ThreadId = home["thread"].as_str().context("no home thread")?.parse()?;
        let dirty = "uncommitted\n";
        fs::write(repo.join("SOUL.md"), dirty)?;

        let (_, history) = daemon
            .cli_json(&["bot", "history", "--json", "reviewer"])
            .await?;
        ensure!(
            history.as_array().map(Vec::len) == Some(1),
            "reading history committed the dirty file: {history}"
        );
        ensure!(fs::read_to_string(repo.join("SOUL.md"))? == dirty);

        // The held turn has already rendered the bot context from `HEAD`;
        // settling it, not reading it, is what commits the dirty file.
        let release = daemon.root.path().join("release-read");
        let run = send(&client, home, &format!("hold {}", release.display())).await?;
        wait_started(std::slice::from_ref(&release)).await?;
        let (_, during) = daemon
            .cli_json(&["bot", "history", "--json", "reviewer"])
            .await?;
        ensure!(
            during == history,
            "reading history while rendering the context committed the edit: {during}"
        );
        ensure!(fs::read_to_string(repo.join("SOUL.md"))? == dirty);

        fs::write(&release, "")?;
        wait_answer(&client, home, run).await?;
        let (_, after) = daemon
            .cli_json(&["bot", "history", "--json", "reviewer"])
            .await?;
        ensure!(
            after.as_array().map(Vec::len) == Some(2)
                && after[0]["summary"] == format!("Run {run}"),
            "the settled run did not commit the dirty file: {after}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("bot read-only test timed out")?
}

/// A synchronous `bot revert` is a home `repo` run: it waits for the running
/// harness turn to settle instead of racing its working tree.
#[tokio::test]
async fn a_bot_revert_waits_for_the_running_home_turn() -> Result<()> {
    let daemon = Daemon::new()?;
    daemon.declare("[bots.keeper]")?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let (_, created) = daemon
            .cli_json(&["bot", "show", "--json", "keeper"])
            .await?;
        let repo = PathBuf::from(created["path"].as_str().context("no bot path")?);
        let (_, home) = daemon
            .cli_json(&["bot", "home", "--json", "keeper"])
            .await?;
        let home: ThreadId = home["thread"].as_str().context("no home thread")?.parse()?;

        let edit_run = send(&client, home, "remember terse").await?;
        wait_answer(&client, home, edit_run).await?;
        let (_, history) = daemon
            .cli_json(&["bot", "history", "--json", "keeper"])
            .await?;
        ensure!(
            history[0]["summary"] == format!("Run {edit_run}"),
            "the edit is not a commit: {history}"
        );
        let edit = history[0]["revision"].as_str().context("no revision")?;

        let release = daemon.root.path().join("release-repo");
        let held = send(&client, home, &format!("hold {}", release.display())).await?;
        wait_started(std::slice::from_ref(&release)).await?;
        let revert_args = ["bot", "revert", "keeper", edit];
        let revert = daemon.cli(&revert_args);
        tokio::pin!(revert);
        tokio::select! {
            result = &mut revert => {
                bail!("the revert finished while the home turn was running: {result:?}");
            }
            () = time::sleep(Duration::from_millis(300)) => {}
        }
        ensure!(
            fs::read_to_string(repo.join("MEMORY.md"))?.contains("terse"),
            "the revert changed the bot while the home turn ran"
        );

        fs::write(&release, "")?;
        wait_answer(&client, home, held).await?;
        revert.await?;
        ensure!(
            !fs::read_to_string(repo.join("MEMORY.md"))?.contains("terse"),
            "the queued revert did not run after the home turn settled"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("bot repo run serialization test timed out")?
}

/// A failed checked pre-settlement commit is recorded on the settled run and
/// visible to clients, rather than swallowed.
#[tokio::test]
async fn a_failed_bot_commit_is_visible_in_the_run_end() -> Result<()> {
    let daemon = Daemon::new()?;
    daemon.declare("[bots.keeper]")?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let (_, created) = daemon
            .cli_json(&["bot", "show", "--json", "keeper"])
            .await?;
        let repo = PathBuf::from(created["path"].as_str().context("no bot path")?);
        let (_, home) = daemon
            .cli_json(&["bot", "home", "--json", "keeper"])
            .await?;
        let home: ThreadId = home["thread"].as_str().context("no home thread")?.parse()?;
        complete(&client, home, "hello").await?;

        fs::write(repo.join(".git/index.lock"), "")?;
        let run = send(&client, home, "remember locked").await?;
        wait_answer(&client, home, run).await?;
        let end = latest_run_end(&client, home).await?;
        let Some(RunCheckpoint::Failed { error }) = end.checkpoint else {
            fs::remove_file(repo.join(".git/index.lock"))?;
            bail!("the failed commit was swallowed: {end:?}");
        };
        ensure!(
            error.contains("index.lock") || error.to_lowercase().contains("lock"),
            "the checkpoint does not say why the commit failed: {error}"
        );
        fs::remove_file(repo.join(".git/index.lock"))?;
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("bot failed checkpoint test timed out")?
}

/// Reading history stays read-only across a restart while the working tree
/// is dirty.
#[tokio::test]
async fn a_bots_history_is_read_only_across_restart() -> Result<()> {
    let daemon = Daemon::new()?;
    daemon.declare("[bots.reviewer]")?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let (_, created) = {
            let _client = connect(&mut server, &daemon.endpoint()).await?;
            daemon
                .cli_json(&["bot", "show", "--json", "reviewer"])
                .await?
        };
        let repo = PathBuf::from(created["path"].as_str().context("no bot path")?);
        let dirty = "uncommitted\n";
        fs::write(repo.join("SOUL.md"), dirty)?;
        let (_, before) = daemon
            .cli_json(&["bot", "history", "--json", "reviewer"])
            .await?;
        ensure!(before.as_array().map(Vec::len) == Some(1), "{before}");

        stop(&mut server).await?;
        server = daemon.spawn()?;
        connect(&mut server, &daemon.endpoint()).await?;
        let (_, after) = daemon
            .cli_json(&["bot", "history", "--json", "reviewer"])
            .await?;
        ensure!(
            after == before,
            "restarting committed the dirty file: {after} != {before}"
        );
        ensure!(fs::read_to_string(repo.join("SOUL.md"))? == dirty);
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("bot read-only restart test timed out")?
}

/// A repo run between queued prompts keeps them separate and in exact FIFO
/// order.
#[tokio::test]
async fn a_repo_run_is_a_prompt_coalescing_barrier() -> Result<()> {
    let daemon = Daemon::new()?;
    daemon.declare("[bots.keeper]")?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let (_, created) = daemon
            .cli_json(&["bot", "show", "--json", "keeper"])
            .await?;
        let repo = PathBuf::from(created["path"].as_str().context("no bot path")?);
        let (_, home) = daemon
            .cli_json(&["bot", "home", "--json", "keeper"])
            .await?;
        let home: ThreadId = home["thread"].as_str().context("no home thread")?.parse()?;
        complete(&client, home, "hello").await?;
        let starter = fs::read_to_string(repo.join("SOUL.md"))?;
        fs::write(repo.join("SOUL.md"), "operator edit\n")?;
        commit_files(&repo, "operator edit", &["SOUL.md"])?;
        let (_, history) = daemon
            .cli_json(&["bot", "history", "--json", "keeper"])
            .await?;
        let edit = history[0]["revision"]
            .as_str()
            .context("no revision")?
            .to_owned();

        let release = daemon.root.path().join("release-barrier");
        let _held = send(&client, home, &format!("hold {}", release.display())).await?;
        wait_started(std::slice::from_ref(&release)).await?;
        let first = send(&client, home, "first queued").await?;
        let revert_args = ["bot", "revert", "keeper", edit.as_str()];
        let revert = daemon.cli(&revert_args);
        tokio::pin!(revert);
        let url = format!("sqlite://{}", daemon.database.display());
        let mut db = sqlx::SqliteConnection::connect(&url).await?;
        let home_key = home.as_uuid().as_bytes().to_vec();
        loop {
            let queued: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM runs
                 WHERE thread = ?1 AND kind = 'repo'
                   AND json_extract(repo_op, '$.revert') IS NOT NULL",
            )
            .bind(&home_key)
            .fetch_one(&mut db)
            .await?;
            if queued != 0 {
                break;
            }
            tokio::select! {
                result = &mut revert => {
                    bail!("the revert finished before the barrier could be tested: {result:?}");
                }
                () = time::sleep(Duration::from_millis(10)) => {}
            }
        }
        let second = send(&client, home, "second queued").await?;
        ensure!(
            first != second,
            "prompts coalesced across the repository run"
        );
        let labels: Vec<String> = sqlx::query_as::<_, (String, Option<String>)>(
            "SELECT kind, json_extract(prompt_json, '$.text') FROM runs
             WHERE thread = ?1
               AND ((kind = 'repo' AND json_extract(repo_op, '$.revert') IS NOT NULL)
                    OR json_extract(prompt_json, '$.text') IN ('first queued', 'second queued'))
             ORDER BY seq",
        )
        .bind(&home_key)
        .fetch_all(&mut db)
        .await?
        .into_iter()
        .map(|(kind, text)| {
            if kind == "repo" {
                "repo".to_owned()
            } else {
                text.unwrap_or_default()
            }
        })
        .collect();
        ensure!(
            labels == ["first queued", "repo", "second queued"],
            "the home FIFO order changed: {labels:?}"
        );

        // The first queued prompt steers the held turn, as new input does.
        // The barrier still keeps it separate from the second prompt.
        fs::write(&release, "")?;
        revert.await?;
        ensure!(
            wait_answer(&client, home, first)
                .await?
                .ends_with("first queued")
        );
        ensure!(wait_answer(&client, home, second).await? == "echo: second queued");
        ensure!(
            fs::read_to_string(repo.join("SOUL.md"))? == starter,
            "the revert did not undo the edit"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("prompt barrier test timed out")?
}

/// A home created before a default harness was configured picks it up when
/// its session next opens.
#[tokio::test]
async fn a_harnessless_home_resolves_a_later_default_harness() -> Result<()> {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/echo_acp.py");
    let other = format!(
        "[server.harnesses.other]\ncommand = \"python3\"\nargs = [ {} ]\n",
        toml_string(&fixture)?
    );
    let daemon = Daemon::configured("smoke", "", &other)?;
    daemon.declare("[bots.keeper]")?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let _client = connect(&mut server, &daemon.endpoint()).await?;
        let (_, created) = daemon
            .cli_json(&["bot", "show", "--json", "keeper"])
            .await?;
        let repo = PathBuf::from(created["path"].as_str().context("no bot path")?);
        let (_, home) = daemon
            .cli_json(&["bot", "home", "--json", "keeper"])
            .await?;
        let home: ThreadId = home["thread"].as_str().context("no home thread")?.parse()?;
        fs::write(repo.join("SOUL.md"), "operator edit\n")?;
        commit_files(&repo, "operator edit", &["SOUL.md"])?;
        let (_, history) = daemon
            .cli_json(&["bot", "history", "--json", "keeper"])
            .await?;
        let edit = history[0]["revision"].as_str().context("no revision")?;
        daemon.cli(&["bot", "revert", "keeper", edit]).await?;
        let url = format!("sqlite://{}", daemon.database.display());
        let mut db = sqlx::SqliteConnection::connect(&url).await?;
        let harness: Option<String> =
            sqlx::query_scalar("SELECT harness FROM threads WHERE bot = 'keeper'")
                .fetch_one(&mut db)
                .await?;
        let segment: Option<String> = sqlx::query_scalar(
            "SELECT s.harness FROM segments s JOIN threads t ON t.id = s.thread
             WHERE t.bot = 'keeper' AND s.closed_at IS NULL",
        )
        .fetch_one(&mut db)
        .await?;
        ensure!(
            harness.is_none() && segment.is_none(),
            "the home harness was not unresolved: thread={harness:?} segment={segment:?}"
        );
        drop(db);
        stop(&mut server).await?;

        let config = fs::read_to_string(&daemon.config)?;
        fs::write(
            &daemon.config,
            config.replacen("[server]\n", "[server]\ndefault_harness = \"echo\"\n", 1),
        )?;
        server = daemon.spawn()?;
        let client = connect(&mut server, &daemon.endpoint()).await?;
        complete(&client, home, "hello").await?;
        let url = format!("sqlite://{}", daemon.database.display());
        let mut db = sqlx::SqliteConnection::connect(&url).await?;
        let home_uuid = home.as_uuid();
        let key = home_uuid.as_bytes();
        let harness: Option<String> =
            sqlx::query_scalar("SELECT harness FROM threads WHERE id = ?1")
                .bind(key)
                .fetch_one(&mut db)
                .await?;
        let segment: Option<String> = sqlx::query_scalar(
            "SELECT harness FROM segments WHERE thread = ?1 AND closed_at IS NULL",
        )
        .bind(key)
        .fetch_one(&mut db)
        .await?;
        ensure!(
            harness.as_deref() == Some("echo") && segment.as_deref() == Some("echo"),
            "the home harness did not resolve everywhere: thread={harness:?} segment={segment:?}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("unconfigured harness resolution test timed out")?
}

/// A revert needs neither a configured harness nor a home session.
#[tokio::test]
async fn a_bot_revert_needs_no_harness_or_session() -> Result<()> {
    let daemon = Daemon::new()?;
    daemon.declare("[bots.keeper]\nharness = \"missing\"")?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let _client = connect(&mut server, &daemon.endpoint()).await?;
        let (_, created) = daemon
            .cli_json(&["bot", "show", "--json", "keeper"])
            .await?;
        let repo = PathBuf::from(created["path"].as_str().context("no bot path")?);
        let starter = fs::read_to_string(repo.join("SOUL.md"))?;
        fs::write(repo.join("SOUL.md"), "operator edit\n")?;
        commit_files(&repo, "operator edit", &["SOUL.md"])?;
        let (_, history) = daemon
            .cli_json(&["bot", "history", "--json", "keeper"])
            .await?;
        let edit = history[0]["revision"].as_str().context("no revision")?;
        daemon.cli(&["bot", "revert", "keeper", edit]).await?;
        ensure!(
            fs::read_to_string(repo.join("SOUL.md"))? == starter,
            "the revert did not need a harness"
        );

        let url = format!("sqlite://{}", daemon.database.display());
        let mut db = sqlx::SqliteConnection::connect(&url).await?;
        let opened: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM runs r JOIN threads t ON t.id = r.thread
             WHERE t.bot = 'keeper' AND r.kind = 'open'",
        )
        .fetch_one(&mut db)
        .await?;
        let prompted: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM runs r JOIN threads t ON t.id = r.thread
             WHERE t.bot = 'keeper' AND r.kind IN ('prompt', 'resume')",
        )
        .fetch_one(&mut db)
        .await?;
        ensure!(
            opened == 0 && prompted == 0,
            "a repository run opened or prompted a harness: open={opened} prompt={prompted}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("harness-free revert test timed out")?
}

/// A dream integration queued behind one bot's held home turn does not block
/// another bot's schedules.
#[tokio::test]
async fn a_queued_dream_integration_does_not_block_timers() -> Result<()> {
    let daemon = Daemon::new()?;
    daemon.declare(
        r#"[bots.keeper.dream]
after_idle = "never"

[[bots.clock.schedule]]
name = "tick"
cron = "* * * * * *"
tz = "UTC"
prompt = "tick""#,
    )?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let (_, keeper_home) = daemon
            .cli_json(&["bot", "home", "--json", "keeper"])
            .await?;
        let keeper_home: ThreadId = keeper_home["thread"]
            .as_str()
            .context("no keeper home")?
            .parse()?;
        complete(&client, keeper_home, "remember keeper").await?;
        let (_, clock_home) = daemon.cli_json(&["bot", "home", "--json", "clock"]).await?;
        let clock_home: ThreadId = clock_home["thread"]
            .as_str()
            .context("no clock home")?
            .parse()?;

        let release = daemon.root.path().join("release-dream-timer");
        let held = send(&client, keeper_home, &format!("hold {}", release.display())).await?;
        wait_started(std::slice::from_ref(&release)).await?;
        let dream = dream(&daemon).await?;

        let url = format!("sqlite://{}", daemon.database.display());
        let mut db = sqlx::SqliteConnection::connect(&url).await?;
        let deadline = time::Instant::now() + Duration::from_secs(10);
        loop {
            let integrating: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM dreams
                 WHERE bot = 'keeper' AND state = 'dreaming'
                   AND integration_run IS NOT NULL)",
            )
            .fetch_one(&mut db)
            .await?;
            if integrating {
                break;
            }
            ensure!(
                time::Instant::now() < deadline,
                "the dream never queued its integration"
            );
            time::sleep(Duration::from_millis(25)).await;
        }

        // Count from after the integration is observed, so only a firing
        // while the other home is held proves timers were not blocked.
        let baseline = occurrences(&client, clock_home).await?.len();
        let deadline = time::Instant::now() + Duration::from_secs(10);
        while occurrences(&client, clock_home).await?.len() <= baseline {
            ensure!(
                time::Instant::now() < deadline,
                "the clock schedule did not fire while the other home was held"
            );
            time::sleep(Duration::from_millis(25)).await;
        }
        let integrating: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM dreams
             WHERE bot = 'keeper' AND state = 'dreaming'
               AND integration_run IS NOT NULL)",
        )
        .fetch_one(&mut db)
        .await?;
        ensure!(
            integrating,
            "the integration ran while its home was still held"
        );

        fs::write(&release, "")?;
        wait_answer(&client, keeper_home, held).await?;
        let _ = settled_dream(&daemon, &dream).await?;
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("non-blocking timer test timed out")?
}

/// A queued integration cancelled by removing a bot runs again after the bot
/// is restored, instead of stranding the dream.
#[tokio::test]
async fn a_restored_bot_reintegrates_its_cancelled_dream() -> Result<()> {
    let daemon = Daemon::new()?;
    let original = fs::read_to_string(&daemon.config)?;
    daemon.declare(
        r#"[bots.keeper]

[bots.keeper.dream]
after_idle = "never""#,
    )?;
    let declared = fs::read_to_string(&daemon.config)?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(45), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let (_, home) = daemon
            .cli_json(&["bot", "home", "--json", "keeper"])
            .await?;
        let home: ThreadId = home["thread"].as_str().context("no home thread")?.parse()?;
        complete(&client, home, "remember keeper").await?;
        let release = daemon.root.path().join("release-restored-dream");
        let _held = send(&client, home, &format!("hold {}", release.display())).await?;
        wait_started(std::slice::from_ref(&release)).await?;
        let dream = dream(&daemon).await?;

        let url = format!("sqlite://{}", daemon.database.display());
        let mut db = sqlx::SqliteConnection::connect(&url).await?;
        let deadline = time::Instant::now() + Duration::from_secs(10);
        let first_run = loop {
            let row = sqlx::query_as::<_, (Option<Vec<u8>>,)>(
                "SELECT integration_run FROM dreams WHERE bot = 'keeper' AND state = 'dreaming'",
            )
            .fetch_optional(&mut db)
            .await?;
            if let Some((Some(run),)) = row {
                break run;
            }
            ensure!(
                time::Instant::now() < deadline,
                "the dream never queued its integration"
            );
            time::sleep(Duration::from_millis(25)).await;
        };
        drop(db);
        stop(&mut server).await?;

        fs::write(&daemon.config, &original)?;
        server = daemon.spawn()?;
        let _client = connect(&mut server, &daemon.endpoint()).await?;
        let url = format!("sqlite://{}", daemon.database.display());
        let mut db = sqlx::SqliteConnection::connect(&url).await?;
        let deadline = time::Instant::now() + Duration::from_secs(10);
        loop {
            let status: String = sqlx::query_scalar("SELECT status FROM runs WHERE id = ?1")
                .bind(&first_run)
                .fetch_one(&mut db)
                .await?;
            if status == "cancelled" {
                break;
            }
            ensure!(
                time::Instant::now() < deadline,
                "removing the bot did not cancel its queued integration"
            );
            time::sleep(Duration::from_millis(25)).await;
        }
        drop(db);
        stop(&mut server).await?;

        fs::write(&daemon.config, &declared)?;
        server = daemon.spawn()?;
        let _client = connect(&mut server, &daemon.endpoint()).await?;
        let state = settled_dream(&daemon, &dream).await?;
        ensure!(
            state.get("integrated").is_some(),
            "the restored bot did not reintegrate its dream: {state}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("restored bot dream integration test timed out")?
}

/// A failed dream integration stays linked for its retry cooldown instead of
/// spawning another integration run immediately.
#[tokio::test]
async fn a_failed_dream_integration_waits_for_its_retry() -> Result<()> {
    let daemon = Daemon::new()?;
    daemon.declare(
        r#"[bots.keeper]

[bots.keeper.dream]
after_idle = "never""#,
    )?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let (_, created) = daemon
            .cli_json(&["bot", "show", "--json", "keeper"])
            .await?;
        let repo = PathBuf::from(created["path"].as_str().context("no bot path")?);
        let (_, home) = daemon
            .cli_json(&["bot", "home", "--json", "keeper"])
            .await?;
        let home: ThreadId = home["thread"].as_str().context("no home thread")?.parse()?;
        complete(&client, home, "remember keeper").await?;

        let release = daemon.root.path().join("release-failed-dream");
        let held = send(&client, home, &format!("hold {}", release.display())).await?;
        wait_started(std::slice::from_ref(&release)).await?;
        let _dream = dream(&daemon).await?;

        let url = format!("sqlite://{}", daemon.database.display());
        let mut db = sqlx::SqliteConnection::connect(&url).await?;
        let deadline = time::Instant::now() + Duration::from_secs(10);
        let run = loop {
            let row = sqlx::query_as::<_, (Option<Vec<u8>>,)>(
                "SELECT integration_run FROM dreams WHERE bot = 'keeper' AND state = 'dreaming'",
            )
            .fetch_optional(&mut db)
            .await?;
            if let Some((Some(run),)) = row {
                break run;
            }
            ensure!(
                time::Instant::now() < deadline,
                "the dream never queued its integration"
            );
            time::sleep(Duration::from_millis(25)).await;
        };
        fs::write(repo.join(".git/index.lock"), "")?;
        fs::write(&release, "")?;
        wait_answer(&client, home, held).await?;

        let deadline = time::Instant::now() + Duration::from_secs(10);
        loop {
            let row = sqlx::query_as::<_, (String, Option<i64>)>(
                "SELECT status, integration_retry_at FROM runs r
                 JOIN dreams d ON d.integration_run = r.id
                 WHERE r.id = ?1",
            )
            .bind(&run)
            .fetch_one(&mut db)
            .await?;
            if row.0 == "failed" {
                ensure!(row.1.is_some(), "a failed integration had no retry time");
                break;
            }
            ensure!(
                time::Instant::now() < deadline,
                "the locked integration did not fail"
            );
            time::sleep(Duration::from_millis(25)).await;
        }
        let runs: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM runs r JOIN threads t ON t.id = r.thread
             WHERE t.bot = 'keeper' AND r.kind = 'repo'
               AND json_extract(r.repo_op, '$.integrate_dream') IS NOT NULL",
        )
        .fetch_one(&mut db)
        .await?;
        time::sleep(Duration::from_millis(750)).await;
        let later: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM runs r JOIN threads t ON t.id = r.thread
             WHERE t.bot = 'keeper' AND r.kind = 'repo'
               AND json_extract(r.repo_op, '$.integrate_dream') IS NOT NULL",
        )
        .fetch_one(&mut db)
        .await?;
        ensure!(
            runs == 1 && later == 1,
            "a failed integration retried before its cooldown: {runs} then {later}"
        );
        fs::remove_file(repo.join(".git/index.lock"))?;
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("failed dream integration retry test timed out")?
}

/// A malformed stored repository operation settles its run as failed instead
/// of stranding the thread's FIFO head.
#[tokio::test]
async fn a_malformed_repo_run_settles_failed() -> Result<()> {
    let daemon = Daemon::new()?;
    daemon.declare("[bots.keeper]")?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let _client = connect(&mut server, &daemon.endpoint()).await?;
        let (_, home) = daemon
            .cli_json(&["bot", "home", "--json", "keeper"])
            .await?;
        let home: ThreadId = home["thread"].as_str().context("no home thread")?.parse()?;
        stop(&mut server).await?;

        let run = RunId::new();
        let url = format!("sqlite://{}", daemon.database.display());
        let mut db = sqlx::SqliteConnection::connect(&url).await?;
        sqlx::query("PRAGMA ignore_check_constraints = ON")
            .execute(&mut db)
            .await?;
        sqlx::query("DROP TRIGGER runs_repo_op_valid")
            .execute(&mut db)
            .await?;
        sqlx::query(
            "INSERT INTO runs (id, thread, kind, status, repo_op, prompt_json)
             VALUES (?1, ?2, 'repo', 'queued', ?3, '{\"text\":\"\",\"refs\":[]}')",
        )
        .bind(run.as_uuid().as_bytes().as_slice())
        .bind(home.as_uuid().as_bytes().as_slice())
        .bind(r#"{"revert":{}}"#)
        .execute(&mut db)
        .await?;
        drop(db);

        server = daemon.spawn()?;
        let _client = connect(&mut server, &daemon.endpoint()).await?;
        let url = format!("sqlite://{}", daemon.database.display());
        let mut db = sqlx::SqliteConnection::connect(&url).await?;
        let deadline = time::Instant::now() + Duration::from_secs(10);
        loop {
            let status: String = sqlx::query_scalar("SELECT status FROM runs WHERE id = ?1")
                .bind(run.as_uuid().as_bytes().as_slice())
                .fetch_one(&mut db)
                .await?;
            if status == "failed" {
                break;
            }
            ensure!(
                time::Instant::now() < deadline,
                "the malformed repo run did not settle failed"
            );
            time::sleep(Duration::from_millis(25)).await;
        }
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("malformed repo run test timed out")?
}

/// A dream whose branch is already merged settles without inventing a
/// checkpoint and still releases its worktree and branch.
#[tokio::test]
async fn an_already_merged_dream_settles_without_a_checkpoint() -> Result<()> {
    let daemon = Daemon::new()?;
    daemon.declare(
        r#"[bots.keeper]

[bots.keeper.dream]
after_idle = "never""#,
    )?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let (_, created) = daemon
            .cli_json(&["bot", "show", "--json", "keeper"])
            .await?;
        let repo = PathBuf::from(created["path"].as_str().context("no bot path")?);
        let (_, home) = daemon
            .cli_json(&["bot", "home", "--json", "keeper"])
            .await?;
        let home: ThreadId = home["thread"].as_str().context("no home thread")?.parse()?;
        complete(&client, home, "remember keeper").await?;

        let release = daemon.root.path().join("release-noop-dream");
        let held = send(&client, home, &format!("hold {}", release.display())).await?;
        wait_started(std::slice::from_ref(&release)).await?;
        let dream = dream(&daemon).await?;

        let url = format!("sqlite://{}", daemon.database.display());
        let mut db = sqlx::SqliteConnection::connect(&url).await?;
        let deadline = time::Instant::now() + Duration::from_secs(10);
        let run = loop {
            let row = sqlx::query_as::<_, (Option<Vec<u8>>,)>(
                "SELECT integration_run FROM dreams WHERE bot = 'keeper' AND state = 'dreaming'",
            )
            .fetch_optional(&mut db)
            .await?;
            if let Some((Some(run),)) = row {
                break run;
            }
            ensure!(
                time::Instant::now() < deadline,
                "the dream never queued its integration"
            );
            time::sleep(Duration::from_millis(25)).await;
        };

        let dream_path = daemon
            .root
            .path()
            .join("state/smoke/bots/.dreams/keeper")
            .join(&dream);
        git(&dream_path, &["add", "-A"])?;
        git(
            &dream_path,
            &[
                "-c",
                "user.name=viz",
                "-c",
                "user.email=viz@example.invalid",
                "commit",
                "-q",
                "-m",
                "Dream manually committed",
            ],
        )?;
        let branch = format!("dream/{dream}");
        git(
            &repo,
            &[
                "-c",
                "user.name=viz",
                "-c",
                "user.email=viz@example.invalid",
                "merge",
                "--no-ff",
                "-q",
                "-m",
                "Manual integration",
                &branch,
            ],
        )?;

        fs::write(&release, "")?;
        wait_answer(&client, home, held).await?;
        let deadline = time::Instant::now() + Duration::from_secs(10);
        let (status, checkpoint) = loop {
            let row = sqlx::query_as::<_, (String, Option<String>)>(
                "SELECT status, checkpoint FROM runs WHERE id = ?1",
            )
            .bind(&run)
            .fetch_one(&mut db)
            .await?;
            if row.0 == "completed" {
                break row;
            }
            ensure!(
                time::Instant::now() < deadline,
                "the already-merged integration did not settle"
            );
            time::sleep(Duration::from_millis(25)).await;
        };
        ensure!(status == "completed");
        ensure!(
            checkpoint.is_none(),
            "an already-merged dream invented a checkpoint: {checkpoint:?}"
        );
        let state: String = sqlx::query_scalar(
            "SELECT state FROM dreams WHERE bot = 'keeper' ORDER BY id DESC LIMIT 1",
        )
        .fetch_one(&mut db)
        .await?;
        ensure!(state == "integrated", "the dream did not settle: {state}");
        wait_dream_cleanup(&repo, &dream_path, &branch).await?;
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("already-merged dream test timed out")?
}

/// A repository run whose `Viz-Run` commit already exists settles from that
/// commit without applying its symbolic `HEAD` revert a second time.
#[tokio::test]
async fn an_already_applied_repo_run_settles_without_repeating_it() -> Result<()> {
    let daemon = Daemon::new()?;
    daemon.declare("[bots.keeper]")?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let (_, created) = daemon
            .cli_json(&["bot", "show", "--json", "keeper"])
            .await?;
        let repo = PathBuf::from(created["path"].as_str().context("no bot path")?);
        let (_, home) = daemon
            .cli_json(&["bot", "home", "--json", "keeper"])
            .await?;
        let home: ThreadId = home["thread"].as_str().context("no home thread")?.parse()?;
        complete(&client, home, "hello").await?;
        let starter = fs::read_to_string(repo.join("SOUL.md"))?;
        fs::write(repo.join("SOUL.md"), "operator edit\n")?;
        commit_files(&repo, "operator edit", &["SOUL.md"])?;
        let (_, history) = daemon
            .cli_json(&["bot", "history", "--json", "keeper"])
            .await?;
        let edit = history[0]["revision"]
            .as_str()
            .context("no revision")?
            .to_owned();
        stop(&mut server).await?;

        let run = RunId::new();
        let url = format!("sqlite://{}", daemon.database.display());
        let mut db = sqlx::SqliteConnection::connect(&url).await?;
        sqlx::query(
            "INSERT INTO runs (id, thread, kind, status, repo_op, prompt_json)
             VALUES (?1, ?2, 'repo', 'running', ?3, '{\"text\":\"\",\"refs\":[]}')",
        )
        .bind(run.as_uuid().as_bytes().as_slice())
        .bind(home.as_uuid().as_bytes().as_slice())
        .bind(r#"{"revert":{"revision":"HEAD"}}"#)
        .execute(&mut db)
        .await?;
        git(&repo, &["revert", "--no-commit", &edit])?;
        let message = format!("Revert HEAD\n\nViz-Run: {run}");
        git(
            &repo,
            &[
                "-c",
                "user.name=viz",
                "-c",
                "user.email=viz@example.invalid",
                "commit",
                "-q",
                "-m",
                &message,
            ],
        )?;
        let head = std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&repo)
            .output()?;
        ensure!(head.status.success(), "reading the simulated commit");
        let applied = String::from_utf8(head.stdout)?.trim().to_owned();
        ensure!(fs::read_to_string(repo.join("SOUL.md"))? == starter);
        drop(db);

        server = daemon.spawn()?;
        let _client = connect(&mut server, &daemon.endpoint()).await?;
        let url = format!("sqlite://{}", daemon.database.display());
        let mut db = sqlx::SqliteConnection::connect(&url).await?;
        let deadline = time::Instant::now() + Duration::from_secs(10);
        let checkpoint = loop {
            let row = sqlx::query_as::<_, (String, Option<String>)>(
                "SELECT status, checkpoint FROM runs WHERE id = ?1",
            )
            .bind(run.as_uuid().as_bytes().as_slice())
            .fetch_one(&mut db)
            .await?;
            if let Some(checkpoint) = row.1 {
                break serde_json::from_str::<RunCheckpoint>(&checkpoint)?;
            }
            ensure!(
                time::Instant::now() < deadline,
                "the already-applied run did not settle"
            );
            time::sleep(Duration::from_millis(25)).await;
        };
        ensure!(
            checkpoint
                == RunCheckpoint::Committed {
                    commit: applied.clone()
                },
            "the run did not keep the applied checkpoint: {checkpoint:?}"
        );
        let (_, history) = daemon
            .cli_json(&["bot", "history", "--json", "keeper"])
            .await?;
        ensure!(
            history.as_array().map(Vec::len) == Some(3) && history[0]["revision"] == applied,
            "the run reverted its own commit again: {history}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("idempotent repository recovery test timed out")?
}

/// Startup recovery keeps a home run's checked commit even though SQLite
/// never recorded its checkpoint.
#[tokio::test]
async fn startup_recovery_keeps_a_home_checkpoint() -> Result<()> {
    let daemon = Daemon::new()?;
    daemon.declare("[bots.keeper]")?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let (_, created) = daemon
            .cli_json(&["bot", "show", "--json", "keeper"])
            .await?;
        let repo = PathBuf::from(created["path"].as_str().context("no bot path")?);
        let (_, home) = daemon
            .cli_json(&["bot", "home", "--json", "keeper"])
            .await?;
        let home: ThreadId = home["thread"].as_str().context("no home thread")?.parse()?;
        complete(&client, home, "hello").await?;
        stop(&mut server).await?;

        let run = RunId::new();
        let url = format!("sqlite://{}", daemon.database.display());
        let mut db = sqlx::SqliteConnection::connect(&url).await?;
        let segment: Vec<u8> =
            sqlx::query_scalar("SELECT id FROM segments WHERE thread = ?1 AND closed_at IS NULL")
                .bind(home.as_uuid().as_bytes().as_slice())
                .fetch_one(&mut db)
                .await?;
        sqlx::query(
            "INSERT INTO runs (id, thread, kind, status, prompt_json, segment)
             VALUES (?1, ?2, 'unprompted', 'running', ?3, ?4)",
        )
        .bind(run.as_uuid().as_bytes().as_slice())
        .bind(home.as_uuid().as_bytes().as_slice())
        .bind(r#"{"text":"","refs":[]}"#)
        .bind(segment)
        .execute(&mut db)
        .await?;
        let message = format!("Run {run}\n\nViz-Run: {run}");
        git(
            &repo,
            &[
                "-c",
                "user.name=viz",
                "-c",
                "user.email=viz@example.invalid",
                "commit",
                "--allow-empty",
                "-q",
                "-m",
                &message,
            ],
        )?;
        let head = std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&repo)
            .output()?;
        ensure!(head.status.success(), "reading the checkpoint commit");
        let applied = String::from_utf8(head.stdout)?.trim().to_owned();
        drop(db);

        server = daemon.spawn()?;
        let _client = connect(&mut server, &daemon.endpoint()).await?;
        let url = format!("sqlite://{}", daemon.database.display());
        let mut db = sqlx::SqliteConnection::connect(&url).await?;
        let deadline = time::Instant::now() + Duration::from_secs(10);
        let checkpoint = loop {
            let row = sqlx::query_as::<_, (String, Option<String>)>(
                "SELECT status, checkpoint FROM runs WHERE id = ?1",
            )
            .bind(run.as_uuid().as_bytes().as_slice())
            .fetch_one(&mut db)
            .await?;
            if let Some(checkpoint) = row.1 {
                ensure!(row.0 == "interrupted", "recovery status: {}", row.0);
                break serde_json::from_str::<RunCheckpoint>(&checkpoint)?;
            }
            ensure!(
                time::Instant::now() < deadline,
                "recovery dropped the home checkpoint"
            );
            time::sleep(Duration::from_millis(25)).await;
        };
        ensure!(
            checkpoint == RunCheckpoint::Committed { commit: applied },
            "recovery did not keep the checked commit: {checkpoint:?}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("home checkpoint recovery test timed out")?
}

/// A revert refuses a dirty tracked tree and leaves every operator edit alone.
#[tokio::test]
async fn a_dirty_bot_revert_preserves_operator_edits() -> Result<()> {
    let daemon = Daemon::new()?;
    daemon.declare("[bots.keeper]")?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let _client = connect(&mut server, &daemon.endpoint()).await?;
        let (_, created) = daemon
            .cli_json(&["bot", "show", "--json", "keeper"])
            .await?;
        let repo = PathBuf::from(created["path"].as_str().context("no bot path")?);
        fs::write(repo.join("SOUL.md"), "committed edit\n")?;
        commit_files(&repo, "edit", &["SOUL.md"])?;
        let (_, history) = daemon
            .cli_json(&["bot", "history", "--json", "keeper"])
            .await?;
        let edit = history[0]["revision"]
            .as_str()
            .context("no revision")?
            .to_owned();

        fs::write(repo.join("MEMORY.md"), "staged\n")?;
        git(&repo, &["add", "MEMORY.md"])?;
        fs::write(repo.join("DREAMS.md"), "unstaged\n")?;
        let refused = daemon
            .cli_status(&["bot", "revert", "keeper", &edit])
            .await?;
        ensure!(
            !refused.status.success()
                && String::from_utf8_lossy(&refused.stderr)
                    .contains("cannot revert while tracked or staged changes are uncommitted"),
            "a dirty revert was not refused cleanly: {refused:?}"
        );
        ensure!(fs::read_to_string(repo.join("MEMORY.md"))? == "staged\n");
        ensure!(fs::read_to_string(repo.join("DREAMS.md"))? == "unstaged\n");
        ensure!(fs::read_to_string(repo.join("SOUL.md"))? == "committed edit\n");
        let status = String::from_utf8(
            std::process::Command::new("git")
                .args(["status", "--porcelain"])
                .current_dir(&repo)
                .output()?
                .stdout,
        )?;
        ensure!(
            status.contains("M  MEMORY.md") && status.contains(" M DREAMS.md"),
            "the operator's staged and unstaged edits changed: {status}"
        );
        let (_, after) = daemon
            .cli_json(&["bot", "history", "--json", "keeper"])
            .await?;
        ensure!(
            after == history,
            "the refused revert changed history: {after}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("dirty bot revert test timed out")?
}

/// A bot's home thread is made the first time it is asked for, once, in the
/// bot's repository. Its session is told the bot's files and its owner's
/// profile once, then only what changed. What a run changes in the bot's
/// files is committed under the run's ID by the time the run is seen to end.
#[tokio::test]
async fn a_bot_home_keeps_and_is_told_its_files() -> Result<()> {
    let logs = tempfile::tempdir()?;
    let log = logs.path().join("prompts");
    let harness = env_secret_file(
        logs.path(),
        "ECHO_ACP_PROMPT_LOG",
        log.to_str().context("the prompt log path is UTF-8")?,
    )?;
    let mut daemon = Daemon::configured("local", "", &harness)?;
    let store = daemon.root.path().join("store");
    let config = daemon.root.path().join("config");
    fs::create_dir(&store)?;
    fs::create_dir(&config)?;
    fs::create_dir(store.join("avatars"))?;
    fs::create_dir(store.join("bots"))?;
    fs::write(store.join("avatars/keeper.png"), [1, 2, 3])?;
    fs::write(store.join("bots/base.md"), "Respect deadlines.")?;
    fs::write(store.join("USER.md"), "Prefers brevity.")?;
    daemon.declare(
        r#"[bots.keeper]
avatar = "keeper.png"
instructions = { file = "base.md" }"#,
    )?;
    fs::rename(&daemon.config, store.join("config.toml"))?;
    daemon.config = config.join("config.toml");
    for name in ["config.toml", "USER.md", "avatars", "bots"] {
        std::os::unix::fs::symlink(store.join(name), config.join(name))?;
    }
    for name in [
        "config.toml",
        "USER.md",
        "avatars/keeper.png",
        "bots/base.md",
    ] {
        fs::set_permissions(store.join(name), fs::Permissions::from_mode(0o444))?;
    }
    for dir in [&config, &store, &store.join("avatars"), &store.join("bots")] {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o555))?;
    }
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        connect(&mut server, &daemon.endpoint()).await?;
        let (_, created) = daemon
            .cli_json(&["bot", "show", "--json", "keeper"])
            .await?;
        let repo = PathBuf::from(created["path"].as_str().context("no bot path")?);
        ensure!(repo == daemon.database.with_file_name("bots/keeper"));
        ensure!(created["definition"]["valid"]["avatar"] == serde_json::json!([1, 2, 3]));
        let (_, home) = daemon
            .cli_json(&["bot", "home", "--json", "keeper"])
            .await?;
        let (_, again) = daemon
            .cli_json(&["bot", "home", "--json", "keeper"])
            .await?;
        ensure!(home == again, "a second home was made: {home} then {again}");
        let home = home["thread"].as_str().context("no home thread")?;
        let turn = async |text: &str| -> Result<String> {
            let (_, sent) = daemon
                .cli_json(&["thread", "send", "--json", home, text])
                .await?;
            let run = sent["run"].as_str().context("no run")?.to_owned();
            daemon.cli(&["thread", "wait", home, "--run", &run]).await?;
            Ok(run)
        };

        turn("hello").await?;
        turn("again").await?;
        let run = turn("remember likes tea").await?;
        ensure!(
            fs::read_to_string(repo.join("MEMORY.md"))?.ends_with("likes tea\n"),
            "the run did not write in the bot's repository"
        );
        let (_, history) = daemon
            .cli_json(&["bot", "history", "--json", "keeper"])
            .await?;
        ensure!(
            history[0]["summary"] == format!("Run {run}"),
            "the run's edit is not its own commit: {history}"
        );
        turn("later").await?;

        let prompts: Vec<String> = fs::read_to_string(&log)?
            .lines()
            .map(|line| {
                let logged: serde_json::Value = serde_json::from_str(line)?;
                Ok(logged["prompt"].as_str().unwrap_or_default().to_owned())
            })
            .collect::<Result<_>>()?;
        let [first, second, third, fourth] = prompts.as_slice() else {
            bail!("expected four prompts: {prompts:?}");
        };
        // Each message is named for the bot's tools, after anything it is
        // told of its files.
        let introduced = |prompt: &str, text: &str| {
            prompt
                .rsplit_once("The message below is [m")
                .and_then(|(_, rest)| rest.split_once("], from your owner in viz.\n\n"))
                .is_some_and(|(seq, rest)| seq.parse::<u64>().is_ok() && rest == text)
        };
        ensure!(
            [
                "## SOUL.md",
                "Respect deadlines.",
                "Prefers brevity.",
                "## MEMORY.md"
            ]
            .iter()
            .all(|part| first.contains(part))
                && introduced(first, "hello"),
            "the first prompt was not told the bot's files: {first:?}"
        );
        ensure!(
            second.starts_with("The message below")
                && introduced(second, "again")
                && third.starts_with("The message below")
                && introduced(third, "remember likes tea"),
            "an unchanged bot was told its files again: {second:?}, {third:?}"
        );
        ensure!(
            fourth.contains("## MEMORY.md")
                && fourth.contains("likes tea")
                && !fourth.contains("## SOUL.md")
                && introduced(fourth, "later"),
            "the prompt after an edit was not told only what changed: {fourth:?}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    for dir in [&config, &store, &store.join("avatars"), &store.join("bots")] {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o755))?;
    }
    result.context("bot home test timed out")?
}

fn has_pending_thought(live: Option<&LiveTurn>) -> bool {
    let Some(live) = live else {
        return false;
    };
    live.entries.iter().any(|entry| {
        matches!(
            &entry.body,
            Body::Thought(segment) if segment.text.contains("pending interleaved thought")
        )
    })
}

/// A pending thought and an independently committed bot reply keep commit
/// order across watched and freshly paginated history even when the reply's
/// `EntryId` sorts after the earlier-minted thought's id.
#[tokio::test]
async fn a_watched_reply_after_a_pending_thought_matches_fresh_pagination() -> Result<()> {
    let daemon = Daemon::new()?;
    daemon.declare("[bots.keeper]")?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let writer = connect(&mut server, &daemon.endpoint()).await?;
        let mut viewer = connect(&mut server, &daemon.endpoint()).await?;
        let (_, home) = daemon
            .cli_json(&["bot", "home", "--json", "keeper"])
            .await?;
        let home: ThreadId = home["thread"].as_str().context("no home thread")?.parse()?;
        let Some(Change::ThreadSnapshot { state, .. }) = viewer.watch_thread(home).await? else {
            bail!("missing home baseline");
        };
        let mut watched = viz_transcript::Transcript::from_entries(
            &state.page.entries,
            state.page.before,
        );
        let gate = daemon.root.path().join("interleave");
        let thought_gate = daemon.root.path().join("interleave-thought");
        let reply_gate = daemon.root.path().join("interleave-reply");
        send(
            &writer,
            home,
            &format!("interleave-reply {}", gate.display()),
        )
        .await?;
        wait_file(&thought_gate.with_extension("started")).await?;
        wait_for_state(&writer, home, Duration::from_secs(10), |state| {
            has_pending_thought(state.live.as_ref())
        })
        .await?;
        fs::write(&thought_gate, "")?;
        let mut committed_ids = Vec::new();
        let mut released_reply = false;
        loop {
            let change = time::timeout(Duration::from_secs(10), viewer.recv())
                .await
                .context("timed out waiting for the interleaved reply")?
                .context("home watch closed before the turn ended")?;
            let Change::Thread {
                change: ThreadChange::Upsert(entries),
                ..
            } = change
            else {
                continue;
            };
            record_entry_ids(&mut committed_ids, &entries);
            watched.append(&entries);
            if !released_reply
                && entries
                    .iter()
                    .any(|entry| matches!(entry.data, EntryData::Reply { .. }))
            {
                fs::write(&reply_gate, "")?;
                released_reply = true;
            }
            if entries
                .iter()
                .any(|entry| matches!(entry.data, EntryData::Run(_)))
            {
                break;
            }
        }
        ensure!(released_reply, "the independent bot reply never committed");
        let fresh_entries = paginated_entries(&writer, home, 2).await?;
        let fresh = viz_transcript::Transcript::from_entries(&fresh_entries, None);
        let fresh_ids: Vec<EntryId> = fresh_entries.iter().map(|entry| entry.id).collect();
        ensure!(
            committed_ids == fresh_ids,
            "watch order {committed_ids:?} differed from fresh pagination order {fresh_ids:?}"
        );
        ensure!(
            watched.items == fresh.items,
            "watched transcript {:?} differed from fresh fold {:?}",
            watched.items,
            fresh.items
        );
        let reply = fresh_entries
            .iter()
            .find(|entry| matches!(entry.data, EntryData::Reply { .. }))
            .context("fresh history lost the independent reply")?;
        let thought = fresh_entries
            .iter()
            .find(|entry| {
                matches!(
                    &entry.data,
                    EntryData::Transcript(TranscriptEntry {
                        body: Body::Thought(segment),
                        ..
                    }) if segment.text.contains("pending interleaved thought")
                )
            })
            .context("fresh history lost the pending thought")?;
        ensure!(
            thought.id < reply.id && reply.seq < thought.seq,
            "the reply did not commit before the earlier-minted thought: thought={thought:?}, reply={reply:?}"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await;
    stop(&mut server).await?;
    result.context("bot reply interleaving test timed out")?
}

/// A bot's reminder is its own: only its home's agent can set one. It fires
/// once into the home as a prompt sent by the reminder, unless a cancel
/// commits first, and one that came due while the server was down fires
/// when it is back.
#[tokio::test]
async fn a_bots_reminder_fires_once_in_its_home_unless_cancelled_first() -> Result<()> {
    let logs = tempfile::tempdir()?;
    let log = logs.path().join("prompts");
    let harness = env_secret_file(
        logs.path(),
        "ECHO_ACP_PROMPT_LOG",
        log.to_str().context("the prompt log path is UTF-8")?,
    )?;
    let daemon = Daemon::configured("local", "", &harness)?;
    let endpoint = daemon.endpoint();
    daemon.declare("[bots.keeper]")?;
    let mut server = daemon.spawn()?;
    let soon = |millis: i64| -> String {
        (jiff::Timestamp::now() + jiff::SignedDuration::from_millis(millis)).to_string()
    };
    let result = time::timeout(Duration::from_secs(60), async {
        let client = connect(&mut server, &endpoint).await?;

        let (_, home) = daemon
            .cli_json(&["bot", "home", "--json", "keeper"])
            .await?;
        let home: ThreadId = home["thread"].as_str().context("no home thread")?.parse()?;
        // The home's first prompt carries the bot's files; later ones are
        // the fixture's commands alone.
        complete(&client, home, "hello").await?;

        let plain = client.request(&LaunchThread::default()).await?.thread;
        let arguments = json!({ "at": soon(0), "text": "nothing" });
        let refused = complete(&client, plain, &format!("mcp remind {arguments}")).await?;
        ensure!(
            refused.contains("unknown tool"),
            "a thread that is no bot's home set a reminder: {refused:?}"
        );

        let tea = tool(
            &client,
            home,
            "remind",
            json!({ "at": soon(5_500), "text": "tea" }),
        )
        .await?;
        // Walk falls due before tea, so tea firing proves a cancelled walk
        // never fires. Both are seconds away so the cancel wins under load.
        let walk = tool(
            &client,
            home,
            "remind",
            json!({ "at": soon(5_000), "text": "walk" }),
        )
        .await?;
        let walk_id = walk["id"].as_str().context("no reminder id")?;
        let cancelled = tool(
            &client,
            home,
            "reminders_cancel",
            json!({ "reminder": walk_id }),
        )
        .await?;
        ensure!(
            cancelled["state"] == "cancelled",
            "the cancel did not win: {cancelled}"
        );

        let tea_id = tea["id"].as_str().context("no reminder id")?;
        let run = fired(&daemon, tea_id).await?;
        let run_id: RunId = run.parse()?;
        wait_answer(&client, home, run_id).await?;
        let entries = client
            .request(&ListEntries {
                thread: home,
                anchor: EntryAnchor::Latest,
                limit: Some(50),
            })
            .await?
            .entries;
        let reminded: Vec<_> = entries
            .iter()
            .filter_map(|entry| {
                if let EntryData::Prompt {
                    prompt,
                    cause: PromptCause::Reminder { reminder },
                } = &entry.data
                {
                    Some((reminder.to_string(), prompt.text.clone()))
                } else {
                    None
                }
            })
            .collect();
        ensure!(
            reminded == [(tea_id.to_owned(), "Your reminder is due: tea".to_owned())],
            "the home was not reminded once, by the reminder: {reminded:?}"
        );
        let cancelled = tool(
            &client,
            home,
            "reminders_cancel",
            json!({ "reminder": tea_id }),
        )
        .await?;
        ensure!(
            cancelled["state"]["fired"]["run"] == run.as_str(),
            "a cancel after firing changed the reminder: {cancelled}"
        );

        let stretch = tool(
            &client,
            home,
            "remind",
            json!({ "at": soon(1_000), "text": "stretch" }),
        )
        .await?;
        stop(&mut server).await?;
        time::sleep(Duration::from_millis(1_500)).await;
        server = daemon.spawn()?;
        connect(&mut server, &endpoint).await?;
        fired(&daemon, stretch["id"].as_str().context("no reminder id")?).await?;

        let (_, listed) = daemon
            .cli_json(&["bot", "reminders", "--json", "keeper"])
            .await?;
        let walk = listed
            .as_array()
            .and_then(|listed| listed.iter().find(|reminder| reminder["id"] == walk_id))
            .context("the cancelled reminder is not listed")?;
        ensure!(
            walk["state"] == "cancelled" && !fs::read_to_string(&log)?.contains("due: walk"),
            "a cancelled reminder fired: {walk}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("reminder test timed out")?
}

/// A malformed schedule is reported
/// and skipped, and a readable one fires into the bot's home, each
/// occurrence once. After downtime only the latest missed occurrence fires.
#[tokio::test]
async fn a_bots_schedule_fires_each_occurrence_once_and_only_the_latest_missed() -> Result<()> {
    let daemon = Daemon::new()?;
    let endpoint = daemon.endpoint();
    daemon.declare(
        r#"[[bots.clock.schedule]]
name = "tick"
cron = "* * * * * *"
tz = "UTC"
prompt = "tick"

[[bots.clock.schedule]]
name = "broken"
cron = "not a cron"
prompt = "never""#,
    )?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(60), async {
        connect(&mut server, &endpoint).await?;
        let (_, shown) = daemon.cli_json(&["bot", "show", "--json", "clock"]).await?;
        let schedules = &shown["definition"]["valid"]["schedules"];
        ensure!(
            schedules[0]["timing"]["cron"]["cron"] == "* * * * * *"
                && schedules[1]["timing"]["invalid"]["error"].is_string(),
            "the schedules were not read as written: {shown}"
        );
        // The timer task reads schedules when it starts.
        stop(&mut server).await?;
        server = daemon.spawn()?;
        let client = connect(&mut server, &endpoint).await?;
        let (_, home) = daemon.cli_json(&["bot", "home", "--json", "clock"]).await?;
        let home: ThreadId = home["thread"].as_str().context("no home thread")?.parse()?;
        while occurrences(&client, home).await?.len() < 2 {
            time::sleep(Duration::from_millis(100)).await;
        }

        let stopped = jiff::Timestamp::now();
        stop(&mut server).await?;
        time::sleep(Duration::from_secs(4)).await;
        let restarted = jiff::Timestamp::now();
        server = daemon.spawn()?;
        let client = connect(&mut server, &endpoint).await?;
        // Wait until the schedule has caught up with the restart.
        let fired = loop {
            let fired = occurrences(&client, home).await?;
            if fired.iter().any(|instant| *instant >= restarted) {
                break fired;
            }
            time::sleep(Duration::from_millis(100)).await;
        };
        let distinct: std::collections::BTreeSet<_> = fired.iter().collect();
        ensure!(
            distinct.len() == fired.len(),
            "an occurrence fired twice: {fired:?}"
        );
        let missed = fired
            .iter()
            .filter(|instant| (stopped..restarted).contains(instant))
            .count();
        ensure!(
            missed <= 2,
            "{missed} occurrences of the downtime fired: {fired:?}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("schedule test timed out")?
}

/// Waits until bot `keeper`'s `reminder` fires, and returns its run.
/// A dream works in a worktree of its bot and is merged back once, as one
/// commit of the bot's history, and its worktree is released. Each dream is
/// told what the home did since the last dream that was merged, not before.
#[tokio::test]
async fn a_bots_dream_merges_back_and_retells_only_what_is_new() -> Result<()> {
    let logs = tempfile::tempdir()?;
    let log = logs.path().join("prompts");
    let harness = env_secret_file(
        logs.path(),
        "ECHO_ACP_PROMPT_LOG",
        log.to_str().context("the prompt log path is UTF-8")?,
    )?;
    let daemon = Daemon::configured("local", "", &harness)?;
    let endpoint = daemon.endpoint();
    daemon.declare("[bots.keeper]")?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(60), async {
        let client = connect(&mut server, &endpoint).await?;
        let (_, created) = daemon
            .cli_json(&["bot", "show", "--json", "keeper"])
            .await?;
        let repo = PathBuf::from(created["path"].as_str().context("no bot path")?);
        let (_, home) = daemon
            .cli_json(&["bot", "home", "--json", "keeper"])
            .await?;
        let home: ThreadId = home["thread"].as_str().context("no home thread")?.parse()?;
        // The home's first prompt carries the bot's files; later ones are
        // the fixture's commands alone.
        complete(&client, home, "hello").await?;
        complete(&client, home, "remember first").await?;

        let first = dream(&daemon).await?;
        let state = settled_dream(&daemon, &first).await?;
        ensure!(
            state["integrated"]["revision"].is_string(),
            "the dream was not merged: {state}"
        );
        let memory = fs::read_to_string(repo.join("MEMORY.md"))?;
        ensure!(
            memory.contains("first") && memory.contains("dreamt"),
            "the dream's edit did not reach the bot: {memory:?}"
        );
        let (_, history) = daemon
            .cli_json(&["bot", "history", "--json", "keeper"])
            .await?;
        let merges = history
            .as_array()
            .context("history is not a list")?
            .iter()
            .filter(|commit| commit["summary"] == format!("Integrate dream {first}"))
            .count();
        ensure!(merges == 1, "the dream was not merged once: {history}");
        let worktree = repo
            .parent()
            .context("no bots directory")?
            .join(".dreams/keeper")
            .join(&first);
        ensure!(!worktree.exists(), "the merged dream's worktree remains");

        complete(&client, home, "remember second").await?;
        let second = dream(&daemon).await?;
        let state = settled_dream(&daemon, &second).await?;
        ensure!(
            state["integrated"]["revision"].is_string(),
            "the second dream was not merged: {state}"
        );
        let told: Vec<String> = fs::read_to_string(&log)?
            .lines()
            .map(serde_json::from_str::<serde_json::Value>)
            .filter_map(|line| line.ok()?["prompt"].as_str().map(str::to_owned))
            .filter(|prompt| prompt.starts_with("You are dreaming"))
            .collect();
        ensure!(told.len() == 2, "{} dream prompts were sent", told.len());
        ensure!(
            told[0].contains("remember first"),
            "the first dream was not told the home's work: {:?}",
            told[0]
        );
        ensure!(
            told[1].contains("remember second") && !told[1].contains("remember first"),
            "the second dream was not told only what is new: {:?}",
            told[1]
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("dream merge test timed out")?
}

/// A bot dreams one dream at a time. A dream that conflicts with what the
/// bot changed while it dreamt leaves the bot's edit in place, keeps its own
/// work on its branch, and says so once in `DREAMS.md`.
#[tokio::test]
async fn a_conflicting_dream_keeps_both_sides_and_notes_it() -> Result<()> {
    let daemon = Daemon::new()?;
    let endpoint = daemon.endpoint();
    daemon.declare("[bots.keeper]")?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(60), async {
        let client = connect(&mut server, &endpoint).await?;
        let (_, created) = daemon
            .cli_json(&["bot", "show", "--json", "keeper"])
            .await?;
        let repo = PathBuf::from(created["path"].as_str().context("no bot path")?);
        let (_, home) = daemon
            .cli_json(&["bot", "home", "--json", "keeper"])
            .await?;
        let home: ThreadId = home["thread"].as_str().context("no home thread")?.parse()?;
        let release = daemon.root.path().join("release");
        let started = daemon.root.path().join("release.started");
        complete(&client, home, "hello").await?;
        complete(&client, home, &format!("dream-hold {}", release.display())).await?;

        let held = dream(&daemon).await?;
        while !started.exists() {
            time::sleep(Duration::from_millis(10)).await;
        }
        let again = daemon.cli_status(&["bot", "dream", "keeper"]).await?;
        ensure!(
            !again.status.success(),
            "a second dream started beside the first"
        );
        complete(&client, home, "remember mine").await?;
        fs::write(&release, "")?;

        let state = settled_dream(&daemon, &held).await?;
        let kept = state["conflicted"]["path"]
            .as_str()
            .with_context(|| format!("the dream did not conflict: {state}"))?;
        let memory = fs::read_to_string(repo.join("MEMORY.md"))?;
        ensure!(
            memory.contains("mine") && !memory.contains("dreamt"),
            "the bot's own edit did not win: {memory:?}"
        );
        let dreamt = fs::read_to_string(Path::new(kept).join("MEMORY.md"))?;
        ensure!(dreamt.contains("dreamt"), "the dream's work was not kept");
        let diary = fs::read_to_string(repo.join("DREAMS.md"))?;
        let marker = format!("<!-- viz:dream {held} -->");
        ensure!(
            diary.matches(&marker).count() == 1,
            "the conflict is not noted once: {diary:?}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("dream conflict test timed out")?
}

/// A bot dreams on its own: once its home has been idle long enough after
/// activity no dream was told of, and at each occurrence of its dream cron.
#[tokio::test]
async fn a_bot_dreams_after_untold_activity_and_on_its_cron() -> Result<()> {
    let daemon = Daemon::new()?;
    let endpoint = daemon.endpoint();
    daemon.declare(
        r#"[bots.keeper.dream]
after_idle = "1s"
[bots.sleeper.dream]
after_idle = "never"
cron = "* * * * * *"
tz = "UTC""#,
    )?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(60), async {
        let client = connect(&mut server, &endpoint).await?;
        let (_, home) = daemon
            .cli_json(&["bot", "home", "--json", "keeper"])
            .await?;
        let home: ThreadId = home["thread"].as_str().context("no home thread")?.parse()?;
        complete(&client, home, "hello").await?;
        settled_dreams(&daemon, "keeper", 1).await?;
        // New activity that a dream is told of before the home is idle long
        // enough needs no idle dream of its own.
        complete(&client, home, "remember again").await?;
        let told = dream(&daemon).await?;
        settled_dream(&daemon, &told).await?;
        // Long enough for either to dream again, were it to.
        time::sleep(Duration::from_secs(2)).await;
        let (_, listed) = daemon
            .cli_json(&["bot", "dreams", "--json", "keeper"])
            .await?;
        ensure!(
            listed.as_array().map(Vec::len) == Some(2),
            "activity a dream was told of dreamt again: {listed}"
        );

        daemon.cli(&["bot", "home", "sleeper"]).await?;
        let scheduled = settled_dreams(&daemon, "sleeper", 2).await?;
        ensure!(
            scheduled
                .iter()
                .all(|state| state["integrated"].is_object()),
            "a scheduled dream was not merged: {scheduled:?}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("dream trigger test timed out")?
}

/// A bot whose home compacts its context dreams once of it, though it
/// never dreams on idle and has no dream cron.
#[tokio::test]
async fn a_bot_dreams_once_after_its_home_compacts() -> Result<()> {
    let daemon = Daemon::new()?;
    let endpoint = daemon.endpoint();
    daemon.declare(
        r#"[bots.keeper.dream]
after_idle = "never""#,
    )?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &endpoint).await?;
        let (_, home) = daemon
            .cli_json(&["bot", "home", "--json", "keeper"])
            .await?;
        let home: ThreadId = home["thread"].as_str().context("no home thread")?.parse()?;
        complete(&client, home, "hello").await?;
        complete(&client, home, "compact").await?;
        settled_dreams(&daemon, "keeper", 1).await?;
        // Long enough for the timer to look again, were it to dream twice.
        time::sleep(Duration::from_secs(2)).await;
        let (_, listed) = daemon
            .cli_json(&["bot", "dreams", "--json", "keeper"])
            .await?;
        ensure!(
            listed.as_array().map(Vec::len) == Some(1),
            "one compaction dreamt other than once: {listed}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("compaction dream test timed out")?
}

/// A harness switch opens a new home segment. Restarting the server
/// must not dream again for that segment.
#[tokio::test]
async fn a_bot_dreams_once_after_its_home_rotates() -> Result<()> {
    let daemon = Daemon::with_other_harness()?;
    let endpoint = daemon.endpoint();
    daemon.declare(
        r#"[bots.keeper.dream]
after_idle = "never""#,
    )?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &endpoint).await?;
        let (_, home) = daemon
            .cli_json(&["bot", "home", "--json", "keeper"])
            .await?;
        let home: ThreadId = home["thread"].as_str().context("no home thread")?.parse()?;
        complete(&client, home, "hello").await?;
        let (_, initial) = daemon
            .cli_json(&["bot", "dreams", "--json", "keeper"])
            .await?;
        ensure!(
            initial.as_array().is_some_and(Vec::is_empty),
            "first segment triggered a dream: {initial}"
        );
        client
            .request(&ConfigureThread {
                thread: home,
                harness: Some("other".to_owned()),
                changes: Vec::new(),
            })
            .await?;
        settled_dreams(&daemon, "keeper", 1).await?;
        drop(client);
        stop(&mut server).await?;
        server = daemon.spawn()?;
        let _client = connect(&mut server, &endpoint).await?;
        time::sleep(Duration::from_secs(2)).await;
        let (_, listed) = daemon
            .cli_json(&["bot", "dreams", "--json", "keeper"])
            .await?;
        ensure!(
            listed.as_array().map(Vec::len) == Some(1),
            "one rotation dreamt other than once: {listed}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("rotation dream test timed out")?
}

/// A prompt rejected before execution does not consume pending owner
/// reactions or mark them told; the next successful turn is told of them.
#[tokio::test]
async fn a_rejected_prompt_keeps_pending_owner_reactions_for_the_next_turn() -> Result<()> {
    let daemon = Daemon::v2()?;
    daemon.declare(
        "[bots.keeper]\nname = \"Keeper\"\n\n[bots.keeper.dream]\nafter_idle = \"never\"\n",
    )?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let (_, shown) = daemon
            .cli_json(&["bot", "show", "--json", "keeper"])
            .await?;
        let repo = PathBuf::from(shown["path"].as_str().context("no bot path")?);
        let (_, home) = daemon
            .cli_json(&["bot", "home", "--json", "keeper"])
            .await?;
        let home: ThreadId = home["thread"].as_str().context("no home thread")?.parse()?;
        complete(&client, home, "hello").await?;
        let entries = all_entries(&client, home).await?;
        let prompt_entry = entries
            .iter()
            .rev()
            .find_map(|entry| match &entry.data {
                EntryData::Prompt { .. } => Some(entry.id),
                EntryData::Transcript(_)
                | EntryData::Run(_)
                | EntryData::Continued
                | EntryData::Resumed
                | EntryData::TaskResult { .. }
                | EntryData::Reply { .. } => None,
            })
            .context("no prompt entry to react to")?;
        let url = format!("sqlite://{}", daemon.database.display());
        let emoji = "👍";
        {
            let mut db = sqlx::SqliteConnection::connect(&url).await?;
            sqlx::query("INSERT INTO reactions (entry, author, emoji) VALUES (?1, 'owner', ?2)")
                .bind(prompt_entry.as_uuid().as_bytes().as_slice())
                .bind(emoji)
                .execute(&mut db)
                .await?;
        }

        let rejected = send(&client, home, "reject-before-run").await?;
        let (_, end) = wait_failed(&client, home, rejected).await?;
        ensure!(
            end.failure.as_ref().is_some_and(|failure| {
                failure.certainty == RunFailureCertainty::RejectedBeforeExecution
            }) && end
                .error
                .as_deref()
                .is_some_and(|error| error.contains("rejected before execution")),
            "expected pre-execution rejection from reject-before-run, got: {end:?}"
        );
        let told: Option<Vec<u8>> = {
            let mut db = sqlx::SqliteConnection::connect(&url).await?;
            sqlx::query_scalar(
                "SELECT told FROM reactions
                 WHERE entry = ?1 AND author = 'owner' AND emoji = ?2",
            )
            .bind(prompt_entry.as_uuid().as_bytes().as_slice())
            .bind(emoji)
            .fetch_one(&mut db)
            .await?
        };
        ensure!(
            told.is_none(),
            "a rejected prompt marked the owner reaction told"
        );

        complete(&client, home, "after rejection").await?;
        let told: Option<Vec<u8>> = {
            let mut db = sqlx::SqliteConnection::connect(&url).await?;
            sqlx::query_scalar(
                "SELECT told FROM reactions
                 WHERE entry = ?1 AND author = 'owner' AND emoji = ?2",
            )
            .bind(prompt_entry.as_uuid().as_bytes().as_slice())
            .bind(emoji)
            .fetch_one(&mut db)
            .await?
        };
        ensure!(
            told.is_some(),
            "the next successful turn did not mark the reaction told"
        );
        let blocks = Daemon::v2_blocks(&repo)?;
        let last = blocks.last().context("no executed prompt blocks logged")?;
        let text = last["blocks"].to_string();
        ensure!(
            text.contains("Your owner reacted") && text.contains(emoji),
            "the next successful turn was not told the pending reaction: {text}"
        );
        anyhow::Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("owner reaction rejection test timed out")?
}
/// Startup removes worktrees and branches left by an already-integrated dream.
#[tokio::test]
async fn startup_cleanup_removes_integrated_dream_leftovers() -> Result<()> {
    let daemon = Daemon::new()?;
    daemon.declare(
        r#"[bots.keeper]

[bots.keeper.dream]
after_idle = "never""#,
    )?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let (_, created) = daemon
            .cli_json(&["bot", "show", "--json", "keeper"])
            .await?;
        let repo = PathBuf::from(created["path"].as_str().context("no bot path")?);
        let (_, home) = daemon
            .cli_json(&["bot", "home", "--json", "keeper"])
            .await?;
        let home: ThreadId = home["thread"].as_str().context("no home thread")?.parse()?;
        complete(&client, home, "remember keeper").await?;
        let dream = dream(&daemon).await?;
        let state = settled_dream(&daemon, &dream).await?;
        ensure!(
            state.get("integrated").is_some(),
            "the dream did not integrate: {state}"
        );
        let dream_path = daemon
            .root
            .path()
            .join("state/smoke/bots/.dreams/keeper")
            .join(&dream);
        let branch = format!("dream/{dream}");
        wait_dream_cleanup(&repo, &dream_path, &branch).await?;
        if let Some(parent) = dream_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let path_text = dream_path.to_str().context("dream path is not UTF-8")?;
        git(
            &repo,
            &["worktree", "add", "-q", "-b", &branch, path_text, "HEAD"],
        )?;
        fs::write(dream_path.join("NOTES.md"), "leftover\n")?;
        stop(&mut server).await?;
        server = daemon.spawn()?;
        let _client = connect(&mut server, &daemon.endpoint()).await?;
        wait_dream_cleanup(&repo, &dream_path, &branch).await?;
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("integrated dream startup cleanup test timed out")?
}

/// Restart recovery finishes a revert whose inverse was staged before its
/// tagged commit existed.
#[tokio::test]
async fn startup_recovery_finishes_a_staged_revert() -> Result<()> {
    let daemon = Daemon::new()?;
    daemon.declare("[bots.keeper]")?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let (_, created) = daemon
            .cli_json(&["bot", "show", "--json", "keeper"])
            .await?;
        let repo = PathBuf::from(created["path"].as_str().context("no bot path")?);
        let (_, home) = daemon
            .cli_json(&["bot", "home", "--json", "keeper"])
            .await?;
        let home: ThreadId = home["thread"].as_str().context("no home thread")?.parse()?;
        complete(&client, home, "hello").await?;
        let base = fs::read_to_string(repo.join("SOUL.md"))?;
        fs::write(repo.join("SOUL.md"), "edited\n")?;
        commit_files(&repo, "edit", &["SOUL.md"])?;
        let (_, history) = daemon
            .cli_json(&["bot", "history", "--json", "keeper"])
            .await?;
        let edit = history[0]["revision"]
            .as_str()
            .context("no revision")?
            .to_owned();
        stop(&mut server).await?;

        let run = RunId::new();
        git(&repo, &["revert", "--no-commit", &edit])?;
        ensure!(
            repo.join(".git/REVERT_HEAD").exists(),
            "the interrupted revert did not leave REVERT_HEAD"
        );
        fs::write(repo.join(".git/VIZ_REVERT_RUN"), format!("{run}\n{edit}\n"))?;
        let url = format!("sqlite://{}", daemon.database.display());
        let mut db = sqlx::SqliteConnection::connect(&url).await?;
        let op = serde_json::json!({"revert": {"revision": edit}}).to_string();
        sqlx::query(
            "INSERT INTO runs (id, thread, kind, status, repo_op, prompt_json)
             VALUES (?1, ?2, 'repo', 'running', ?3, '{\"text\":\"\",\"refs\":[]}')",
        )
        .bind(run.as_uuid().as_bytes().as_slice())
        .bind(home.as_uuid().as_bytes().as_slice())
        .bind(op)
        .execute(&mut db)
        .await?;
        drop(db);

        server = daemon.spawn()?;
        let _client = connect(&mut server, &daemon.endpoint()).await?;
        let url = format!("sqlite://{}", daemon.database.display());
        let mut db = sqlx::SqliteConnection::connect(&url).await?;
        let deadline = time::Instant::now() + Duration::from_secs(10);
        loop {
            let row = sqlx::query_as::<_, (String, Option<String>)>(
                "SELECT status, checkpoint FROM runs WHERE id = ?1",
            )
            .bind(run.as_uuid().as_bytes().as_slice())
            .fetch_one(&mut db)
            .await?;
            if row.0 == "completed" {
                ensure!(
                    row.1.as_deref().is_some_and(|cp| cp.contains("committed")),
                    "the recovered revert had no committed checkpoint: {row:?}"
                );
                break;
            }
            ensure!(
                time::Instant::now() < deadline,
                "the recovered revert did not settle: {row:?}"
            );
            time::sleep(Duration::from_millis(25)).await;
        }
        ensure!(fs::read_to_string(repo.join("SOUL.md"))? == base);
        ensure!(!repo.join(".git/REVERT_HEAD").exists());
        ensure!(!repo.join(".git/VIZ_REVERT_RUN").exists());
        let message = String::from_utf8(
            std::process::Command::new("git")
                .args(["show", "-s", "--format=%B", "HEAD"])
                .current_dir(&repo)
                .output()?
                .stdout,
        )?;
        ensure!(
            message
                .lines()
                .any(|line| line.trim() == format!("Viz-Run: {run}")),
            "the recovered revert has no tagged commit: {message}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("staged revert recovery test timed out")?
}

/// A revert whose repo run already claimed `running` cannot be cancelled by
/// the caller's timeout.
#[tokio::test]
async fn timeout_cannot_cancel_a_running_revert() -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let daemon = Daemon::new()?;
    daemon.declare("[bots.keeper]")?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(50), async {
        let _client = connect(&mut server, &daemon.endpoint()).await?;
        let (_, created) = daemon
            .cli_json(&["bot", "show", "--json", "keeper"])
            .await?;
        let repo = PathBuf::from(created["path"].as_str().context("no bot path")?);
        fs::write(repo.join("SOUL.md"), "edited\n")?;
        commit_files(&repo, "edit", &["SOUL.md"])?;
        let (_, history) = daemon
            .cli_json(&["bot", "history", "--json", "keeper"])
            .await?;
        let edit = history[0]["revision"]
            .as_str()
            .context("no revision")?
            .to_owned();

        let started = daemon.root.path().join("revert-hook-started");
        let release = daemon.root.path().join("revert-hook-release");
        let hook = repo.join(".git/hooks/post-commit");
        fs::write(
            &hook,
            format!(
                "#!/bin/sh\ntouch '{}'\nwhile [ ! -e '{}' ]; do sleep 0.05; done\n",
                started.display(),
                release.display()
            ),
        )?;
        let mut permissions = fs::metadata(&hook)?.permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&hook, permissions)?;

        let args = ["bot", "revert", "keeper", edit.as_str()];
        let mut revert = Box::pin(daemon.cli_status(&args));
        let deadline = time::Instant::now() + Duration::from_secs(10);
        while !started.exists() {
            tokio::select! {
                output = revert.as_mut() => {
                    let output = output?;
                    return Err(anyhow::anyhow!(
                        "the revert settled before its post-commit hook blocked: {output:?}"
                    ));
                }
                () = time::sleep(Duration::from_millis(25)) => {}
            }
            ensure!(
                time::Instant::now() < deadline,
                "the revert never reached its post-commit hook"
            );
        }

        let url = format!("sqlite://{}", daemon.database.display());
        let mut db = sqlx::SqliteConnection::connect(&url).await?;
        let (run, status): (Vec<u8>, String) = sqlx::query_as(
            "SELECT id, status FROM runs WHERE kind = 'repo' ORDER BY seq DESC LIMIT 1",
        )
        .fetch_one(&mut db)
        .await?;
        ensure!(
            status == "running",
            "the revert was not claimed running before its Git operation: {status}"
        );

        let output = time::timeout(Duration::from_secs(40), revert.as_mut())
            .await
            .context("the revert did not time out while its repo run was running")??;
        ensure!(
            !output.status.success(),
            "a timed-out revert reported success: {output:?}"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        ensure!(
            stderr.contains("timed out waiting for bot repository run"),
            "the timeout did not report the in-flight repo run: {stderr}"
        );
        let (status, checkpoint): (String, Option<String>) =
            sqlx::query_as("SELECT status, checkpoint FROM runs WHERE id = ?1")
                .bind(&run)
                .fetch_one(&mut db)
                .await?;
        ensure!(
            status == "running" && checkpoint.is_none(),
            "the timeout cancelled or settled the running revert: {status} {checkpoint:?}"
        );

        fs::write(&release, "")?;
        let deadline = time::Instant::now() + Duration::from_secs(10);
        loop {
            let status: String = sqlx::query_scalar("SELECT status FROM runs WHERE id = ?1")
                .bind(&run)
                .fetch_one(&mut db)
                .await?;
            if status == "completed" {
                break;
            }
            ensure!(
                time::Instant::now() < deadline,
                "the released revert did not complete: {status}"
            );
            time::sleep(Duration::from_millis(25)).await;
        }
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("running revert timeout test timed out")?
}

/// Stopping the daemon while a revert is blocked after committing leaves the
/// run recoverable; restart settles it without a second revert commit.
#[tokio::test]
async fn graceful_shutdown_keeps_a_committed_revert_for_recovery() -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let daemon = Daemon::new()?;
    daemon.declare("[bots.keeper]")?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let _client = connect(&mut server, &daemon.endpoint()).await?;
        let (_, created) = daemon
            .cli_json(&["bot", "show", "--json", "keeper"])
            .await?;
        let repo = PathBuf::from(created["path"].as_str().context("no bot path")?);
        fs::write(repo.join("SOUL.md"), "edited\n")?;
        commit_files(&repo, "edit", &["SOUL.md"])?;
        let (_, history) = daemon
            .cli_json(&["bot", "history", "--json", "keeper"])
            .await?;
        let edit = history[0]["revision"]
            .as_str()
            .context("no revision")?
            .to_owned();
        let before: usize = git_text(&repo, &["rev-list", "--count", "HEAD"])?
            .trim()
            .parse()?;

        let started = daemon.root.path().join("shutdown-hook-started");
        let release = daemon.root.path().join("shutdown-hook-release");
        let hook = repo.join(".git/hooks/post-commit");
        fs::write(
            &hook,
            format!(
                "#!/bin/sh\ntouch '{}'\nwhile [ ! -e '{}' ]; do sleep 0.05; done\n",
                started.display(),
                release.display()
            ),
        )?;
        let mut permissions = fs::metadata(&hook)?.permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&hook, permissions)?;

        let args = ["bot", "revert", "keeper", edit.as_str()];
        let mut revert = Box::pin(daemon.cli_status(&args));
        let deadline = time::Instant::now() + Duration::from_secs(10);
        while !started.exists() {
            tokio::select! {
                output = revert.as_mut() => {
                    let output = output?;
                    return Err(anyhow::anyhow!(
                        "the revert finished before its post-commit hook blocked: {output:?}"
                    ));
                }
                () = time::sleep(Duration::from_millis(25)) => {}
            }
            ensure!(
                time::Instant::now() < deadline,
                "the revert never reached its post-commit hook"
            );
        }
        let marker = fs::read_to_string(repo.join(".git/VIZ_REVERT_RUN"))?;
        let run = marker
            .lines()
            .next()
            .context("no run in revert marker")?
            .to_owned();
        let url = format!("sqlite://{}", daemon.database.display());
        let mut db = sqlx::SqliteConnection::connect(&url).await?;
        let status: String = sqlx::query_scalar(
            "SELECT status FROM runs WHERE kind = 'repo' ORDER BY seq DESC LIMIT 1",
        )
        .fetch_one(&mut db)
        .await?;
        ensure!(
            status == "running",
            "the revert did not claim running: {status}"
        );
        drop(db);

        let pid = server.id().context("server has no pid")?;
        let pid = i32::try_from(pid).context("server pid is out of range")?;
        let pid = rustix::process::Pid::from_raw(pid).context("invalid server pid")?;
        rustix::process::kill_process(pid, rustix::process::Signal::TERM)?;
        let status = time::timeout(Duration::from_secs(5), server.wait())
            .await
            .context("daemon did not exit after SIGTERM")??;
        ensure!(
            status.success(),
            "daemon did not exit cleanly after SIGTERM: {status}"
        );
        match time::timeout(Duration::from_secs(5), revert.as_mut()).await {
            Ok(_) | Err(_) => {}
        }
        drop(revert);
        fs::write(&release, "")?;
        server = daemon.spawn()?;
        let _client = connect(&mut server, &daemon.endpoint()).await?;
        let url = format!("sqlite://{}", daemon.database.display());
        let mut db = sqlx::SqliteConnection::connect(&url).await?;
        let deadline = time::Instant::now() + Duration::from_secs(10);
        loop {
            let (status, checkpoint): (String, Option<String>) = sqlx::query_as(
                "SELECT status, checkpoint FROM runs
                 WHERE kind = 'repo' ORDER BY seq DESC LIMIT 1",
            )
            .fetch_one(&mut db)
            .await?;
            if status == "completed" {
                ensure!(
                    checkpoint
                        .as_deref()
                        .is_some_and(|cp| cp.contains("committed")),
                    "the recovered revert had no committed checkpoint: {checkpoint:?}"
                );
                break;
            }
            ensure!(
                status != "failed",
                "graceful shutdown failed the revert: {status} {checkpoint:?}"
            );
            ensure!(
                time::Instant::now() < deadline,
                "the committed revert did not recover: {status}"
            );
            time::sleep(Duration::from_millis(25)).await;
        }
        let after: usize = git_text(&repo, &["rev-list", "--count", "HEAD"])?
            .trim()
            .parse()?;
        ensure!(
            after == before + 1,
            "recovery created a second revert commit: {before} -> {after}"
        );
        let message = git_text(&repo, &["show", "-s", "--format=%B", "HEAD"])?;
        ensure!(
            message
                .lines()
                .any(|line| line.trim() == format!("Viz-Run: {run}")),
            "the recovered commit is not the blocked revert: {message}"
        );
        ensure!(
            !repo.join(".git/VIZ_REVERT_RUN").exists(),
            "recovery left the revert ownership marker behind"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("graceful shutdown revert recovery test timed out")?
}

/// A settlement failure leaves the claimed repo run running; the live
/// supervisor retries recovery on the next idle step without a restart and
/// without wedging the thread's FIFO.
#[tokio::test]
async fn settlement_failure_recovers_on_the_live_worker() -> Result<()> {
    let daemon = Daemon::new()?;
    daemon.declare("[bots.keeper]")?;
    let (mut server, logs) = spawn_with_logs(&daemon)?;
    let result = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let (_, created) = daemon
            .cli_json(&["bot", "show", "--json", "keeper"])
            .await?;
        let repo = PathBuf::from(created["path"].as_str().context("no bot path")?);
        let (_, home) = daemon
            .cli_json(&["bot", "home", "--json", "keeper"])
            .await?;
        let home: ThreadId = home["thread"].as_str().context("no home thread")?.parse()?;
        complete(&client, home, "hello").await?;
        fs::write(repo.join("SOUL.md"), "edited\n")?;
        commit_files(&repo, "edit", &["SOUL.md"])?;
        let (_, history) = daemon
            .cli_json(&["bot", "history", "--json", "keeper"])
            .await?;
        let edit = history[0]["revision"]
            .as_str()
            .context("no revision")?
            .to_owned();
        let before: usize = git_text(&repo, &["rev-list", "--count", "HEAD"])?
            .trim()
            .parse()?;
        let head_before = git_text(&repo, &["rev-parse", "HEAD"])?.trim().to_owned();

        let url = format!("sqlite://{}", daemon.database.display());
        let mut db = sqlx::SqliteConnection::connect(&url).await?;
        sqlx::query(
            "CREATE TRIGGER fail_repo_settlement
             BEFORE UPDATE OF status ON runs
             WHEN old.kind = 'repo' AND old.status = 'running' AND new.status = 'completed'
             BEGIN
                 SELECT RAISE(ABORT, 'injected repo settlement failure');
             END",
        )
        .execute(&mut db)
        .await?;

        let args = ["bot", "revert", "keeper", edit.as_str()];
        let mut revert = Box::pin(daemon.cli_status(&args));
        let deadline = time::Instant::now() + Duration::from_secs(10);
        loop {
            let status: Option<String> = sqlx::query_scalar(
                "SELECT status FROM runs WHERE kind = 'repo' ORDER BY seq DESC LIMIT 1",
            )
            .fetch_optional(&mut db)
            .await?;
            let head = git_text(&repo, &["rev-parse", "HEAD"])?.trim().to_owned();
            if status.as_deref() == Some("running") && head != head_before {
                break;
            }
            tokio::select! {
                output = revert.as_mut() => {
                    let output = output?;
                    return Err(anyhow::anyhow!(
                        "the revert finished before settlement failed: {output:?}"
                    ));
                }
                () = time::sleep(Duration::from_millis(25)) => {}
            }
            ensure!(
                time::Instant::now() < deadline,
                "the repo run never committed while leaving settlement open"
            );
        }
        wait_for_log(&logs, "injected repo settlement failure").await?;
        sqlx::query("DROP TRIGGER fail_repo_settlement")
            .execute(&mut db)
            .await?;

        let output = time::timeout(Duration::from_secs(10), revert.as_mut())
            .await
            .context("the live supervisor did not retry the repo settlement")??;
        ensure!(
            output.status.success(),
            "the retried revert did not succeed: {output:?}"
        );
        let (status, checkpoint): (String, Option<String>) = sqlx::query_as(
            "SELECT status, checkpoint FROM runs
             WHERE kind = 'repo' ORDER BY seq DESC LIMIT 1",
        )
        .fetch_one(&mut db)
        .await?;
        ensure!(
            status == "completed"
                && checkpoint
                    .as_deref()
                    .is_some_and(|cp| cp.contains("committed")),
            "the live retry did not settle the run: {status} {checkpoint:?}"
        );
        let after: usize = git_text(&repo, &["rev-list", "--count", "HEAD"])?
            .trim()
            .parse()?;
        ensure!(
            after == before + 1,
            "live recovery created a second revert commit: {before} -> {after}"
        );

        complete(&client, home, "after recovered revert").await?;
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("live settlement recovery test timed out")?
}

/// Live repo settlement recovery runs before idle ACP output is drained, so
/// buffered autonomous output cannot repeatedly hit the running-run constraint
/// and wedge the thread.
#[tokio::test]
async fn buffered_idle_output_does_not_block_live_repo_recovery() -> Result<()> {
    let secrets = tempfile::tempdir()?;
    let harness = env_secret_file(secrets.path(), "ECHO_ACP_TITLE", "1")?;
    let daemon = Daemon::configured("idle-repo-recovery", "", &harness)?;
    daemon.declare("[bots.keeper]")?;
    let (mut server, logs) = spawn_with_logs(&daemon)?;
    let result = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let (_, created) = daemon
            .cli_json(&["bot", "show", "--json", "keeper"])
            .await?;
        let repo = PathBuf::from(created["path"].as_str().context("no bot path")?);
        let (_, home) = daemon
            .cli_json(&["bot", "home", "--json", "keeper"])
            .await?;
        let home: ThreadId = home["thread"].as_str().context("no home thread")?.parse()?;
        complete(&client, home, "hello").await?;
        fs::write(repo.join("SOUL.md"), "edited\n")?;
        commit_files(&repo, "edit", &["SOUL.md"])?;
        let (_, history) = daemon
            .cli_json(&["bot", "history", "--json", "keeper"])
            .await?;
        let edit = history[0]["revision"]
            .as_str()
            .context("no revision")?
            .to_owned();
        let before: usize = git_text(&repo, &["rev-list", "--count", "HEAD"])?
            .trim()
            .parse()?;
        let head_before = git_text(&repo, &["rev-parse", "HEAD"])?.trim().to_owned();

        let url = format!("sqlite://{}", daemon.database.display());
        let mut db = sqlx::SqliteConnection::connect(&url).await?;
        sqlx::query(
            "CREATE TRIGGER fail_repo_settlement
             BEFORE UPDATE OF status ON runs
             WHEN old.kind = 'repo' AND old.status = 'running' AND new.status = 'completed'
             BEGIN
                 SELECT RAISE(ABORT, 'injected repo settlement failure');
             END",
        )
        .execute(&mut db)
        .await?;

        let title_hold = daemon.root.path().join("idle-title");
        client
            .request(&UpdateThread {
                thread: home,
                title: Patch::Set(format!("before-prompt:{}", title_hold.display())),
                project: Patch::Keep,
            })
            .await?;
        wait_file(&title_hold.with_extension("started")).await?;

        let args = ["bot", "revert", "keeper", edit.as_str()];
        let mut revert = Box::pin(daemon.cli_status(&args));
        let deadline = time::Instant::now() + Duration::from_secs(10);
        loop {
            let status: Option<String> = sqlx::query_scalar(
                "SELECT status FROM runs WHERE kind = 'repo' ORDER BY seq DESC LIMIT 1",
            )
            .fetch_optional(&mut db)
            .await?;
            if status.as_deref() == Some("queued") {
                break;
            }
            tokio::select! {
                output = revert.as_mut() => {
                    let output = output?;
                    return Err(anyhow::anyhow!(
                        "the revert finished while its title update was held: {output:?}"
                    ));
                }
                () = time::sleep(Duration::from_millis(25)) => {}
            }
            ensure!(
                time::Instant::now() < deadline,
                "the revert never queued behind the held title update"
            );
        }

        fs::write(&title_hold, "")?;
        let deadline = time::Instant::now() + Duration::from_secs(10);
        loop {
            let status: Option<String> = sqlx::query_scalar(
                "SELECT status FROM runs WHERE kind = 'repo' ORDER BY seq DESC LIMIT 1",
            )
            .fetch_optional(&mut db)
            .await?;
            let head = git_text(&repo, &["rev-parse", "HEAD"])?.trim().to_owned();
            let failed = logs.borrow().contains("injected repo settlement failure");
            if status.as_deref() == Some("running") && head != head_before && failed {
                break;
            }
            tokio::select! {
                output = revert.as_mut() => {
                    let output = output?;
                    return Err(anyhow::anyhow!(
                        "the revert finished before its settlement failed: {output:?}"
                    ));
                }
                () = time::sleep(Duration::from_millis(25)) => {}
            }
            ensure!(
                time::Instant::now() < deadline,
                "the revert did not commit and fail settlement with idle output buffered"
            );
        }
        sqlx::query("DROP TRIGGER fail_repo_settlement")
            .execute(&mut db)
            .await?;

        let output = time::timeout(Duration::from_secs(10), revert.as_mut())
            .await
            .context("buffered idle output blocked live repo recovery")??;
        ensure!(
            output.status.success(),
            "the recovered revert did not succeed: {output:?}"
        );
        let (status, checkpoint): (String, Option<String>) = sqlx::query_as(
            "SELECT status, checkpoint FROM runs
             WHERE kind = 'repo' ORDER BY seq DESC LIMIT 1",
        )
        .fetch_one(&mut db)
        .await?;
        ensure!(
            status == "completed"
                && checkpoint
                    .as_deref()
                    .is_some_and(|cp| cp.contains("committed")),
            "the run did not settle after buffered idle output: {status} {checkpoint:?}"
        );
        let after: usize = git_text(&repo, &["rev-list", "--count", "HEAD"])?
            .trim()
            .parse()?;
        ensure!(
            after == before + 1,
            "recovery created a second revert commit: {before} -> {after}"
        );

        let deadline = time::Instant::now() + Duration::from_secs(10);
        loop {
            let entries = all_entries(&client, home).await?;
            if tool_calls(&entries, "idle-before-prompt")
                .first()
                .is_some_and(|tool| tool.status == viz_client::protocol::ToolCallStatus::Completed)
            {
                break;
            }
            ensure!(
                time::Instant::now() < deadline,
                "buffered idle output was not saved after repo recovery"
            );
            time::sleep(Duration::from_millis(25)).await;
        }
        complete(&client, home, "after buffered idle recovery").await?;
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("buffered idle repo recovery test timed out")?
}

/// An invalid UTF-8 dream diary fails the conflict report before any commit,
/// settles the repo run failed, and leaves the home FIFO usable.
#[tokio::test]
async fn invalid_utf8_dream_diary_fails_before_commit_and_unblocks_fifo() -> Result<()> {
    let daemon = Daemon::new()?;
    daemon.declare("[bots.keeper]")?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let (_, created) = daemon
            .cli_json(&["bot", "show", "--json", "keeper"])
            .await?;
        let repo = PathBuf::from(created["path"].as_str().context("no bot path")?);
        let (_, home) = daemon
            .cli_json(&["bot", "home", "--json", "keeper"])
            .await?;
        let home: ThreadId = home["thread"].as_str().context("no home thread")?.parse()?;
        let release = daemon.root.path().join("utf8-release");
        let started = release.with_extension("started");
        complete(&client, home, "hello").await?;
        fs::write(repo.join("DREAMS.md"), [0xff, 0xfe, 0xfd])?;
        complete(&client, home, &format!("dream-hold {}", release.display())).await?;

        let _held = dream(&daemon).await?;
        while !started.exists() {
            time::sleep(Duration::from_millis(10)).await;
        }
        complete(&client, home, "remember mine").await?;
        fs::write(&release, "")?;

        let url = format!("sqlite://{}", daemon.database.display());
        let mut db = sqlx::SqliteConnection::connect(&url).await?;
        let deadline = time::Instant::now() + Duration::from_secs(10);
        let error = loop {
            let row: Option<(String, Option<String>)> = sqlx::query_as(
                "SELECT status, error FROM runs
                 WHERE kind = 'repo' ORDER BY seq DESC LIMIT 1",
            )
            .fetch_optional(&mut db)
            .await?;
            match row {
                Some((status, error)) if status == "failed" => {
                    break error.context("the failed repo run had no error")?;
                }
                other => ensure!(
                    time::Instant::now() < deadline,
                    "the invalid diary conflict did not fail the repo run: {other:?}"
                ),
            }
            time::sleep(Duration::from_millis(25)).await;
        };
        ensure!(
            error.to_lowercase().contains("utf-8"),
            "the failure was not the invalid diary encoding: {error}"
        );
        complete(&client, home, "after failed conflict").await?;
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("invalid UTF-8 dream diary test timed out")?
}

/// A transiently failing `git revert --abort` leaves the run running with its
/// marker and `REVERT_HEAD` intact; retry recovers once the blocker clears.
#[tokio::test]
async fn failed_revert_abort_keeps_run_running_for_retry() -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let daemon = Daemon::new()?;
    daemon.declare("[bots.keeper]")?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let (_, created) = daemon
            .cli_json(&["bot", "show", "--json", "keeper"])
            .await?;
        let repo = PathBuf::from(created["path"].as_str().context("no bot path")?);
        let (_, home) = daemon.cli_json(&["bot", "home", "--json", "keeper"]).await?;
        let home: ThreadId = home["thread"].as_str().context("no home thread")?.parse()?;
        complete(&client, home, "hello").await?;
        let base = fs::read_to_string(repo.join("SOUL.md"))?;
        fs::write(repo.join("SOUL.md"), "edited\n")?;
        commit_files(&repo, "edit", &["SOUL.md"])?;
        let (_, history) = daemon
            .cli_json(&["bot", "history", "--json", "keeper"])
            .await?;
        let edit = history[0]["revision"]
            .as_str()
            .context("no revision")?
            .to_owned();
        stop(&mut server).await?;

        let run = RunId::new();
        git(&repo, &["revert", "--no-commit", &edit])?;
        ensure!(repo.join(".git/REVERT_HEAD").exists());
        fs::write(
            repo.join(".git/VIZ_REVERT_RUN"),
            format!("{run}\n{edit}\n"),
        )?;
        let url = format!("sqlite://{}", daemon.database.display());
        let mut db = sqlx::SqliteConnection::connect(&url).await?;
        let op = serde_json::json!({"revert": {"revision": edit}}).to_string();
        sqlx::query(
            "INSERT INTO runs (id, thread, kind, status, repo_op, prompt_json)
             VALUES (?1, ?2, 'repo', 'running', ?3, '{\"text\":\"\",\"refs\":[]}')",
        )
        .bind(run.as_uuid().as_bytes().as_slice())
        .bind(home.as_uuid().as_bytes().as_slice())
        .bind(op)
        .execute(&mut db)
        .await?;
        drop(db);

        let real_git = env::var_os("PATH")
            .and_then(|paths| {
                env::split_paths(&paths)
                    .map(|dir| dir.join("git"))
                    .find(|path| path.is_file())
            })
            .context("no git on PATH")?;
        let wrapper = daemon.root.path().join("git-wrapper");
        fs::create_dir_all(&wrapper)?;
        let blocker = daemon.root.path().join("block-revert-abort");
        fs::write(&blocker, "")?;
        let script = wrapper.join("git");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\nif [ \"$3\" = \"revert\" ] && [ \"$4\" = \"--abort\" ] && [ -e '{}' ]; then\n  echo 'injected revert abort failure' >&2\n  exit 1\nfi\nexec '{}' \"$@\"\n",
                blocker.display(),
                real_git.display()
            ),
        )?;
        let mut permissions = fs::metadata(&script)?.permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&script, permissions)?;
        let path = format!(
            "{}:{}",
            wrapper.display(),
            env::var("PATH").context("missing test PATH")?
        );
        let (next_server, logs) = spawn_with_logs_path(&daemon, Some(&path))?;
        server = next_server;
        wait_for_log(&logs, "injected revert abort failure").await?;

        let url = format!("sqlite://{}", daemon.database.display());
        let mut db = sqlx::SqliteConnection::connect(&url).await?;
        let (status, checkpoint): (String, Option<String>) =
            sqlx::query_as("SELECT status, checkpoint FROM runs WHERE id = ?1")
                .bind(run.as_uuid().as_bytes().as_slice())
                .fetch_one(&mut db)
                .await?;
        ensure!(
            status == "running" && checkpoint.is_none(),
            "a failed abort did not leave the run running: {status} {checkpoint:?}"
        );
        ensure!(repo.join(".git/REVERT_HEAD").exists());
        ensure!(repo.join(".git/VIZ_REVERT_RUN").exists());

        fs::remove_file(&blocker)?;
        let deadline = time::Instant::now() + Duration::from_secs(10);
        loop {
            let (status, checkpoint): (String, Option<String>) =
                sqlx::query_as("SELECT status, checkpoint FROM runs WHERE id = ?1")
                    .bind(run.as_uuid().as_bytes().as_slice())
                    .fetch_one(&mut db)
                    .await?;
            if status == "completed" {
                ensure!(
                    checkpoint
                        .as_deref()
                        .is_some_and(|cp| cp.contains("committed")),
                    "the recovered revert had no committed checkpoint: {checkpoint:?}"
                );
                break;
            }
            ensure!(
                status != "failed",
                "the failed abort failed the run instead of retrying: {status} {checkpoint:?}"
            );
            ensure!(
                time::Instant::now() < deadline,
                "the retried revert abort did not settle: {status}"
            );
            time::sleep(Duration::from_millis(25)).await;
        }
        ensure!(fs::read_to_string(repo.join("SOUL.md"))? == base);
        ensure!(!repo.join(".git/REVERT_HEAD").exists());
        ensure!(!repo.join(".git/VIZ_REVERT_RUN").exists());
        let message = git_text(&repo, &["show", "-s", "--format=%B", "HEAD"])?;
        ensure!(
            message
                .lines()
                .any(|line| line.trim() == format!("Viz-Run: {run}")),
            "the recovered revert has no tagged commit: {message}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("failed revert abort recovery test timed out")?
}

/// Reverting a merge commit fails before Git creates `REVERT_HEAD`, settles
/// the repo run failed, and leaves the home FIFO usable.
#[tokio::test]
async fn reverting_a_merge_commit_fails_cleanly_and_unblocks_home() -> Result<()> {
    let daemon = Daemon::new()?;
    daemon.declare("[bots.keeper]")?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let (_, created) = daemon
            .cli_json(&["bot", "show", "--json", "keeper"])
            .await?;
        let repo = PathBuf::from(created["path"].as_str().context("no bot path")?);
        let (_, home) = daemon
            .cli_json(&["bot", "home", "--json", "keeper"])
            .await?;
        let home: ThreadId = home["thread"].as_str().context("no home thread")?.parse()?;
        complete(&client, home, "hello").await?;

        git(&repo, &["checkout", "-q", "-b", "side"])?;
        fs::write(repo.join("side.txt"), "side\n")?;
        commit_files(&repo, "side", &["side.txt"])?;
        git(&repo, &["checkout", "-q", "main"])?;
        fs::write(repo.join("main.txt"), "main\n")?;
        commit_files(&repo, "main", &["main.txt"])?;
        git(
            &repo,
            &[
                "-c",
                "user.name=viz",
                "-c",
                "user.email=viz@example.invalid",
                "merge",
                "--no-ff",
                "-q",
                "-m",
                "merge side",
                "side",
            ],
        )?;
        let merge_commit = git_text(&repo, &["rev-parse", "HEAD"])?.trim().to_owned();
        let before: usize = git_text(&repo, &["rev-list", "--count", "HEAD"])?
            .trim()
            .parse()?;

        let refused = daemon
            .cli_status(&["bot", "revert", "keeper", &merge_commit])
            .await?;
        ensure!(
            !refused.status.success(),
            "reverting a merge commit unexpectedly succeeded: {refused:?}"
        );
        ensure!(
            !repo.join(".git/REVERT_HEAD").exists(),
            "the refused merge revert left REVERT_HEAD"
        );
        ensure!(
            !repo.join(".git/VIZ_REVERT_RUN").exists(),
            "the refused merge revert left its ownership marker"
        );
        let url = format!("sqlite://{}", daemon.database.display());
        let mut db = sqlx::SqliteConnection::connect(&url).await?;
        let (status, error): (String, Option<String>) = sqlx::query_as(
            "SELECT status, error FROM runs
             WHERE kind = 'repo' ORDER BY seq DESC LIMIT 1",
        )
        .fetch_one(&mut db)
        .await?;
        ensure!(
            status == "failed"
                && error
                    .as_deref()
                    .is_some_and(|error| error.to_lowercase().contains("merge")),
            "the merge revert did not settle failed: {status} {error:?}"
        );
        let after: usize = git_text(&repo, &["rev-list", "--count", "HEAD"])?
            .trim()
            .parse()?;
        ensure!(
            after == before,
            "the refused merge revert changed history: {before} -> {after}"
        );
        complete(&client, home, "after merge revert failure").await?;
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("merge revert failure test timed out")?
}

/// A post-commit metadata lookup failure after a conflict commit is
/// recoverable: the run stays running until retry finds the original conflict
/// commit and dream outcome.
#[tokio::test]
async fn post_commit_lookup_failure_after_conflict_commit_recovers() -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let daemon = Daemon::new()?;
    daemon.declare("[bots.keeper]")?;
    let real_git = env::var_os("PATH")
        .and_then(|paths| {
            env::split_paths(&paths)
                .map(|dir| dir.join("git"))
                .find(|path| path.is_file())
        })
        .context("no git on PATH")?;
    let wrapper = daemon.root.path().join("git-wrapper");
    fs::create_dir_all(&wrapper)?;
    let blocker = daemon.root.path().join("block-commit-all-log");
    let script = wrapper.join("git");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\nif [ \"$3\" = \"log\" ] && [ \"$4\" = \"-z\" ] && [ -e '{}' ]; then\n  case \"$2\" in\n    */bots/keeper) echo 'injected post-commit log failure' >&2; exit 1 ;;\n  esac\nfi\nexec '{}' \"$@\"\n",
            blocker.display(),
            real_git.display()
        ),
    )?;
    let mut permissions = fs::metadata(&script)?.permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&script, permissions)?;
    let path = format!(
        "{}:{}",
        wrapper.display(),
        env::var("PATH").context("missing test PATH")?
    );
    let (mut server, logs) = spawn_with_logs_path(&daemon, Some(&path))?;
    let result = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let (_, created) = daemon
            .cli_json(&["bot", "show", "--json", "keeper"])
            .await?;
        let repo = PathBuf::from(created["path"].as_str().context("no bot path")?);
        let (_, home) = daemon
            .cli_json(&["bot", "home", "--json", "keeper"])
            .await?;
        let home: ThreadId = home["thread"].as_str().context("no home thread")?.parse()?;
        let release = daemon.root.path().join("conflict-release");
        let started = release.with_extension("started");
        complete(&client, home, "hello").await?;
        complete(&client, home, &format!("dream-hold {}", release.display())).await?;
        let held = dream(&daemon).await?;
        while !started.exists() {
            time::sleep(Duration::from_millis(10)).await;
        }
        complete(&client, home, "remember mine").await?;
        fs::write(&blocker, "")?;
        fs::write(&release, "")?;
        wait_for_log(&logs, "injected post-commit log failure").await?;
        fs::remove_file(&blocker)?;

        let state = settled_dream(&daemon, &held).await?;
        let kept = state["conflicted"]["path"]
            .as_str()
            .with_context(|| format!("the dream did not recover as conflicted: {state}"))?;
        let memory = fs::read_to_string(repo.join("MEMORY.md"))?;
        ensure!(
            memory.contains("mine") && !memory.contains("dreamt"),
            "the bot's own edit did not win: {memory:?}"
        );
        let dreamt = fs::read_to_string(Path::new(kept).join("MEMORY.md"))?;
        ensure!(dreamt.contains("dreamt"), "the dream's work was not kept");
        let diary = fs::read_to_string(repo.join("DREAMS.md"))?;
        let marker = format!("<!-- viz:dream {held} -->");
        ensure!(
            diary.matches(&marker).count() == 1,
            "the conflict is not noted once: {diary:?}"
        );
        let log = git_text(&repo, &["log", "--format=%s"])?;
        let subject = format!("Dream {held} conflicted");
        ensure!(
            log.lines().filter(|line| *line == subject).count() == 1,
            "recovery duplicated or lost the conflict commit: {log}"
        );
        let conflict_sha = git_text(&repo, &["rev-parse", "HEAD"])?.trim().to_owned();
        let url = format!("sqlite://{}", daemon.database.display());
        let mut db = sqlx::SqliteConnection::connect(&url).await?;
        let checkpoint: Option<String> = sqlx::query_scalar(
            "SELECT checkpoint FROM runs WHERE kind = 'repo' AND status = 'completed' ORDER BY seq DESC LIMIT 1",
        )
        .fetch_one(&mut db)
        .await?;
        let checkpoint: RunCheckpoint =
            serde_json::from_str(checkpoint.as_deref().context("missing conflict checkpoint")?)?;
        ensure!(
            checkpoint
                == RunCheckpoint::Committed {
                    commit: conflict_sha.clone(),
                },
            "recovered conflict checkpoint did not match original commit {conflict_sha}: {checkpoint:?}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("post-commit conflict recovery test timed out")?
}

/// Waits for an integrated dream's worktree and branch to be cleaned up.
async fn wait_dream_cleanup(repo: &Path, worktree: &Path, branch: &str) -> Result<()> {
    let deadline = time::Instant::now() + Duration::from_secs(10);
    loop {
        let branch_exists = std::process::Command::new("git")
            .args(["rev-parse", "--verify", "--quiet", branch])
            .current_dir(repo)
            .status()?
            .success();
        if !worktree.exists() && !branch_exists {
            return Ok(());
        }
        ensure!(
            time::Instant::now() < deadline,
            "the integrated dream's worktree or branch remains: {} branch={branch}",
            worktree.display()
        );
        time::sleep(Duration::from_millis(25)).await;
    }
}

/// Captured stderr of a test daemon, pushed as it is read.
type ServerLogs = tokio::sync::watch::Receiver<String>;

/// Spawns a daemon with its stderr captured into a watch channel.
fn spawn_with_logs(daemon: &Daemon) -> Result<(Child, ServerLogs)> {
    spawn_with_logs_path(daemon, None)
}

/// Spawns a daemon with its stderr captured and an optional PATH override.
fn spawn_with_logs_path(daemon: &Daemon, path: Option<&str>) -> Result<(Child, ServerLogs)> {
    use tokio::io::AsyncBufReadExt as _;
    let mut command = daemon.command()?;
    if let Some(path) = path {
        command.env("PATH", path);
    }
    let mut server = command.stderr(Stdio::piped()).spawn()?;
    let stderr = server.stderr.take().context("missing server stderr")?;
    let (sender, logs) = tokio::sync::watch::channel(String::new());
    tokio::spawn(async move {
        let mut text = String::new();
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            text.push_str(&line);
            text.push('\n');
            if sender.send(text.clone()).is_err() {
                break;
            }
        }
    });
    Ok((server, logs))
}

/// Waits until the captured server log contains `needle`.
async fn wait_for_log(logs: &ServerLogs, needle: &str) -> Result<()> {
    let deadline = time::Instant::now() + Duration::from_secs(10);
    loop {
        if logs.borrow().contains(needle) {
            return Ok(());
        }
        ensure!(
            time::Instant::now() < deadline,
            "server log never contained {needle:?}"
        );
        time::sleep(Duration::from_millis(25)).await;
    }
}

/// Runs Git in `repo` and returns its trimmed-or-raw stdout as UTF-8.
fn git_text(repo: &Path, args: &[&str]) -> Result<String> {
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(repo)
        .output()?;
    ensure!(
        output.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?)
}
