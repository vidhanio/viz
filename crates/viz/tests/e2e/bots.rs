//! Bot configuration, names, homes, history, reminders, schedules, dreams, and
//! conflicts.

#![expect(
    clippy::too_many_lines,
    reason = "each test is one end-to-end workflow whose steps read in order; \
              splitting a scenario across helpers hides the sequence it proves"
)]

use crate::support::*;

/// Edits and reverts survive removal of a declaration and reactivation.
#[tokio::test]
async fn a_bots_history_is_its_undo() -> Result<()> {
    let daemon = Daemon::new()?;
    let original = fs::read_to_string(&daemon.config)?;
    daemon.declare("[bots.reviewer]\nname = \"Reviewer\"")?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        connect(&mut server, &daemon.endpoint()).await?;
        let (_, created) = daemon
            .cli_json(&["bot", "show", "--json", "reviewer"])
            .await?;
        ensure!(
            created["definition"]["valid"]["name"] == "Reviewer",
            "the new bot has no name: {created}"
        );
        let repo = PathBuf::from(created["path"].as_str().context("no bot path")?);
        let starter = fs::read_to_string(repo.join("SOUL.md"))?;
        fs::write(repo.join("SOUL.md"), "You are terse.\n")?;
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
            summaries == ["Save edits", "Create Reviewer"],
            "the edit is not in the history: {history}"
        );
        let edit = history[0]["revision"].as_str().context("no revision")?;
        daemon.cli(&["bot", "revert", "reviewer", edit]).await?;
        ensure!(
            fs::read_to_string(repo.join("SOUL.md"))? == starter,
            "reverting the edit did not restore the file"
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
        ensure!(fs::read_to_string(repo.join("SOUL.md"))? == starter);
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
                | EntryData::ToolUpdate { .. }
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
            use sqlx::Connection as _;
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
            use sqlx::Connection as _;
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
            use sqlx::Connection as _;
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
