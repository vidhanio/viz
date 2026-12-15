//! ACP v1/v2 turns, streaming, tools, diffs, cancel/steer, provider failures,
//! harness catalog probes, crash recovery, and native subagent state.

#![expect(
    clippy::too_many_lines,
    reason = "each test is one end-to-end workflow whose steps read in order; \
              splitting a scenario across helpers hides the sequence it proves"
)]

use crate::support::*;

/// ACP failures keep the harness's structured reason and reset time, and viz
/// never resends the prompt after one: the fixture records one invocation.
#[tokio::test]
async fn provider_failures_settle_without_resending_the_prompt() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;

        // claude-agent-acp gives up on a rate limit after retrying the model
        // request. viz records the reset time and presents it as waiting.
        let started = unix_ms();
        let run = send(&client, thread, "rate-limit-reject").await?;
        let (settled, end) = wait_failed(&client, thread, run).await?;
        let failure = settled
            .failure
            .as_ref()
            .context("the rate-limited run had no structured failure")?;
        ensure!(
            failure.reason == RunFailureReason::RateLimited
                && failure.certainty == RunFailureCertainty::PossiblyExecuted,
            "claude rate limit was classified as {failure:?}"
        );
        let retry_at = failure
            .retry_at
            .context("the rate-limited run lost its reset time")?;
        ensure!(
            (retry_at - (started + 3_600_000)).abs() < 120_000,
            "reset time {retry_at} is not near one hour from {started}"
        );
        ensure!(
            attempt_count(&daemon, "rate-limit-reject")? == 1,
            "the prompt was resent after a rate limit: {end:?}"
        );
        ensure!(
            viz_transcript::present::run_error_heading(end.failure.as_ref())
                .starts_with("Waiting until "),
            "a known reset did not read as waiting"
        );

        // A tool call before the failure means the prompt may already have
        // done work. Claude's post-tool error still carries a reset time;
        // codex's categories carry none.
        for (prompt, reason, certainty, has_reset) in [
            (
                "codex-reject",
                RunFailureReason::Transient,
                RunFailureCertainty::PossiblyExecuted,
                false,
            ),
            (
                "rate-limit-tool",
                RunFailureReason::RateLimited,
                RunFailureCertainty::PossiblyExecuted,
                true,
            ),
            (
                "codex-tool",
                RunFailureReason::RateLimited,
                RunFailureCertainty::PossiblyExecuted,
                false,
            ),
        ] {
            // A failed turn can make the next prompt reopen the session with
            // recovery context; each shape gets its own thread.
            let thread = client.request(&LaunchThread::default()).await?.thread;
            let run = send(&client, thread, prompt).await?;
            let (settled, end) = wait_failed(&client, thread, run).await?;
            let failure = settled
                .failure
                .as_ref()
                .with_context(|| format!("{prompt} had no structured failure: {end:?}"))?;
            ensure!(
                failure.reason == reason,
                "{prompt} was classified as {failure:?}"
            );
            ensure!(
                failure.certainty == certainty,
                "{prompt} certainty was {:?}",
                failure.certainty
            );
            ensure!(
                failure.retry_at.is_some() == has_reset,
                "{prompt} reset time was {:?}",
                failure.retry_at
            );
            ensure!(
                attempt_count(&daemon, prompt)? == 1,
                "{prompt} did not fail on exactly one invocation: {end:?}"
            );
            if prompt.ends_with("-tool") {
                let entries = all_entries(&client, thread).await?;
                ensure!(
                    !tool_calls(&entries, "failure-tool").is_empty(),
                    "{prompt} discarded the output committed before its failure"
                );
            }
        }
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("failure classification test timed out")?
}

/// A harness refusal settles failed with its structured failure while keeping
/// its answer and stop reason.
#[tokio::test]
async fn a_refusal_keeps_its_answer_and_structured_failure() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        let run = send(&client, thread, "refuse").await?;
        let (settled, end) = wait_failed(&client, thread, run).await?;
        ensure!(
            settled.failure == end.failure,
            "the refused run and its end entry disagree"
        );
        let failure = end
            .failure
            .as_ref()
            .context("the refusal had no structured failure")?;
        ensure!(
            failure.reason == RunFailureReason::Refused
                && failure.certainty == RunFailureCertainty::Completed,
            "the refusal was classified as {failure:?}"
        );
        ensure!(
            end.stop_reason == Some(StopReason::Refusal),
            "the refusal lost its stop reason: {end:?}"
        );
        ensure!(
            end.answer.as_deref() == Some("I can't help with that."),
            "the refusal lost its answer: {end:?}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("refusal test timed out")?
}

/// Steering a followed turn waits until its open tools finish before the
/// queued prompt starts; the followed turn then settles and the next prompt
/// answers as usual.
#[tokio::test]
async fn steering_a_followed_turn_waits_for_its_tools_to_close() -> Result<()> {
    use viz_client::protocol::ToolCallStatus;

    let secrets = tempfile::tempdir()?;
    let harness = env_secret_file(secrets.path(), "ECHO_ACP_TITLE", "1")?;
    let daemon = Daemon::configured("followed-tool", "", &harness)?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        let hold = daemon.root.path().join("hold");
        let first = send(&client, thread, &format!("hold {}", hold.display())).await?;
        wait_file(&hold.with_extension("started")).await?;
        let release = daemon.root.path().join("release");
        client
            .request(&UpdateThread {
                thread,
                title: Patch::Set(format!("followed-tool:{}", release.display())),
                project: Patch::Keep,
            })
            .await?;
        fs::write(&hold, "")?;
        ensure!(
            wait_answer(&client, thread, first).await? == format!("echo: hold {}", hold.display()),
            "the first prompt did not finish"
        );
        wait_file(&release.with_extension("started")).await?;

        let deadline = time::Instant::now() + Duration::from_secs(10);
        loop {
            let entries = all_entries(&client, thread).await?;
            let state = client.request(&ReadThreadState { thread }).await?.state;
            let begun = entries
                .iter()
                .any(|entry| matches!(entry.data, EntryData::Continued));
            let open = live_tool(state.live.as_ref(), "background-tool")
                .is_some_and(|tool| tool.status == ToolCallStatus::InProgress);
            if begun && open {
                break;
            }
            ensure!(
                time::Instant::now() < deadline,
                "the followed turn did not show its open tool: {state:?}"
            );
            time::sleep(Duration::from_millis(20)).await;
        }

        let second = send(&client, thread, "follow up").await?;
        let steering_grace = time::Instant::now() + Duration::from_millis(600);
        loop {
            let waited = client
                .request(&WaitThread {
                    until: WaitUntil::Done,
                    thread,
                    run: Some(second),
                    timeout_ms: Some(100),
                })
                .await?;
            ensure!(
                waited.run.as_ref().map(|run| &run.state) == Some(&RunState::Queued),
                "the steering prompt started while the followed turn's tool was open: {waited:?}"
            );
            if time::Instant::now() >= steering_grace {
                break;
            }
            time::sleep(Duration::from_millis(50)).await;
        }

        fs::write(&release, "")?;
        ensure!(
            wait_answer(&client, thread, second).await? == "echo: follow up",
            "the steered prompt did not answer"
        );
        let entries = all_entries(&client, thread).await?;
        let status = tool_calls(&entries, "background-tool")
            .first()
            .map(|tool| tool.status);
        ensure!(
            status == Some(ToolCallStatus::Completed),
            "the followed turn's tool ended {status:?}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("steered followed turn test timed out")?
}

/// Output the harness sends after its turn ended is saved as a turn of its
/// own, through the same loop as a prompt: a tool call it reports there gets
/// its terminal's output, which an autonomous turn used to drop.
#[tokio::test]
async fn autonomous_output_fills_terminal_output() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;

    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        let answer = complete(&client, thread, "background").await?;
        ensure!(
            answer == "echo: background",
            "the prompt answered {answer:?}"
        );
        loop {
            let page = client
                .request(&ListEntries {
                    thread,
                    anchor: EntryAnchor::Latest,
                    limit: Some(50),
                })
                .await?;
            let output = page.entries.iter().find_map(|entry| match &entry.data {
                EntryData::Transcript(entry) => match &entry.body {
                    Body::Tool(call) if call.id == "fixture-background" => call
                        .terminals
                        .first()
                        .map(|terminal| terminal.output.clone()),
                    Body::Text(_)
                    | Body::Thought(_)
                    | Body::Media(_)
                    | Body::Tool(_)
                    | Body::Plan(_)
                    | Body::Compaction(_)
                    | Body::SessionMessage(_) => None,
                },
                EntryData::Prompt { .. }
                | EntryData::Run(_)
                | EntryData::Continued
                | EntryData::Resumed
                | EntryData::TaskResult { .. }
                | EntryData::Reply { .. } => None,
            });
            if output
                .as_deref()
                .is_some_and(|output| output.contains("from-terminal"))
            {
                return Ok(());
            }
            time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    stop(&mut server).await?;
    result.context("the autonomous tool call never showed its terminal output")?
}

/// Autonomous output buffered while no turn runs joins the next prompt's turn
/// when that prompt starts before a followed turn claims it, rather than
/// becoming a separate turn of its own.
#[tokio::test]
async fn idle_output_joins_the_prompt_whose_start_it_races() -> Result<()> {
    let secrets = tempfile::tempdir()?;
    let harness = env_secret_file(secrets.path(), "ECHO_ACP_TITLE", "1")?;
    let daemon = Daemon::configured("idle-before-prompt", "", &harness)?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        let hold = daemon.root.path().join("hold");
        let first = send(&client, thread, &format!("hold {}", hold.display())).await?;
        wait_file(&hold.with_extension("started")).await?;

        let title = daemon.root.path().join("idle-title");
        client
            .request(&UpdateThread {
                thread,
                title: Patch::Set(format!("before-prompt:{}", title.display())),
                project: Patch::Keep,
            })
            .await?;
        fs::write(&hold, "")?;
        ensure!(
            wait_answer(&client, thread, first).await?
                == format!("echo: hold {}", hold.display()),
            "the first prompt did not finish"
        );
        // The title update is sent by the server between its idle check and
        // the queued prompt; the fixture emits autonomous output before
        // answering it, while no turn is running.
        wait_file(&title.with_extension("started")).await?;
        let second_release = daemon.root.path().join("second");
        let second_prompt = format!("hold {}", second_release.display());
        let second = send(&client, thread, &second_prompt).await?;
        fs::write(&title, "")?;
        wait_file(&second_release.with_extension("started")).await?;
        let running = client
            .request(&WaitThread {
                until: WaitUntil::Done,
                thread,
                run: Some(second),
                timeout_ms: Some(100),
            })
            .await?;
        ensure!(
            running.end == WaitEnd::TimedOut
                && running.run.as_ref().map(|run| &run.state) == Some(&RunState::Running),
            "the second prompt was not running while its batch was due: {running:?}"
        );
        let deadline = time::Instant::now() + Duration::from_secs(10);
        loop {
            let entries = all_entries(&client, thread).await?;
            if tool_calls(&entries, "idle-before-prompt")
                .first()
                .is_some_and(|tool| {
                    tool.status == viz_client::protocol::ToolCallStatus::Completed
                })
            {
                break;
            }
            ensure!(
                time::Instant::now() < deadline,
                "idle output was not published while the second prompt ran"
            );
            time::sleep(Duration::from_millis(20)).await;
        }
        fs::write(&second_release, "")?;
        ensure!(
            wait_answer(&client, thread, second).await? == format!("echo: {second_prompt}"),
            "the second prompt did not answer"
        );

        let entries = all_entries(&client, thread).await?;
        let runs: Vec<usize> = entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                matches!(entry.data, EntryData::Run(_)).then_some(index)
            })
            .collect();
        ensure!(
            runs.len() == 2,
            "idle output became a separate turn: {} runs",
            runs.len()
        );
        let idle = entries
            .iter()
            .position(|entry| {
                matches!(
                    &entry.data,
                    EntryData::Transcript(entry)
                        if matches!(&entry.body, Body::Tool(tool) if tool.id == "idle-before-prompt")
                )
            })
            .context("the idle output was not stored")?;
        ensure!(
            runs[0] < idle && idle < runs[1],
            "idle output was not folded into the second prompt's turn: idle at {idle}, runs at {runs:?}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("idle output prompt-race test timed out")?
}

/// The handshake carries the configured harnesses and bots, and a background
/// harness catalog probe pushes its updated catalog as `harnesses.changed`.
#[tokio::test]
async fn hello_carries_catalogs_and_harness_probe_pushes_its_update() -> Result<()> {
    let (daemon, release) = Daemon::gated()?;
    daemon.declare("[bots.reviewer]\nname = \"Reviewer\"")?;
    let mut server = daemon.spawn()?;

    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let mut client = connect(&mut server, &endpoint).await?;
        let hello = client.hello();
        let echo = hello
            .harnesses
            .iter()
            .find(|harness| harness.id == "echo")
            .context("hello did not list the configured harness")?;
        ensure!(
            echo.options.is_empty(),
            "the gated harness was probed before release: {echo:?}"
        );
        let bot = hello
            .bots
            .iter()
            .find(|bot| bot.handle.as_str() == "reviewer")
            .context("hello did not list the configured bot")?;
        ensure!(
            bot.name == "Reviewer" && bot.declared,
            "unexpected bot descriptor in hello: {bot:?}"
        );

        // Subscribe to the workspace so the server pushes catalog changes.
        client.start_session(None).await?;
        let _ = client.watch_workspace().await?;
        fs::write(&release, "")?;
        loop {
            let change = time::timeout(Duration::from_secs(10), client.recv())
                .await
                .context("timed out waiting for the harness update")?
                .context("closed before the harness update arrived")?;
            let Change::Harnesses(harnesses) = change else {
                continue;
            };
            let echo = harnesses
                .iter()
                .find(|harness| harness.id == "echo")
                .context("the pushed harness list dropped the echo harness")?;
            if !echo.options.is_empty() {
                return Ok(());
            }
        }
    })
    .await;
    stop(&mut server).await?;
    result.context("hello catalog push test timed out")?
}

/// A catalog probe that finished between the handshake and the workspace
/// watch subscription still reaches the session once its watch is live.
#[tokio::test]
async fn harness_probe_completed_before_watch_subscription_is_not_missed() -> Result<()> {
    let (daemon, release) = Daemon::gated()?;
    let mut server = daemon.spawn()?;

    let result = time::timeout(Duration::from_secs(30), async {
        connect(&mut server, &daemon.endpoint()).await?;
        let WatchHold {
            endpoint,
            held,
            release: release_watch,
        } = WatchHold::start(
            daemon.root.path().join("gated-watch.sock"),
            daemon.socket.as_path().to_owned(),
        )?;
        let (events, mut received) = tokio::sync::mpsc::unbounded_channel();
        let _session = SessionHandle::start(Ok(endpoint), None, move |event| {
            if events.send(event).is_err() {
                eprintln!("a session event arrived after the test stopped reading");
            }
        });
        held.await
            .context("the session never asked for the workspace baseline")?;

        fs::write(&release, "")?;
        loop {
            let fresh = TestClient::connect(&daemon.endpoint(), None).await?;
            if fresh
                .hello()
                .harnesses
                .iter()
                .any(|harness| harness.id == "echo" && !harness.options.is_empty())
            {
                break;
            }
            time::sleep(Duration::from_millis(20)).await;
        }
        ensure!(
            release_watch.send(()).is_ok(),
            "the workspace watch hold stopped"
        );
        wait_for_probed_echo(&mut received).await
    })
    .await;
    stop(&mut server).await?;
    result.context("harness watch race test timed out")?
}

/// Probing a model returns the harness a new connection's `Hello` lists
/// afterwards, with the model's thinking levels, so a client can replace its
/// copy outright.
#[tokio::test]
async fn a_model_probe_returns_the_listed_harness() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;

    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let probed = client
            .request(&HarnessOptions {
                harness: "echo".to_owned(),
                model: "deep".to_owned(),
            })
            .await?
            .harness;
        let levels = |harness: &Harness| {
            harness
                .options
                .iter()
                .filter(|option| option.role() == OptionRole::Model)
                .flat_map(ConfigOption::choices)
                .find(|choice| choice.value == "deep")
                .and_then(|choice| choice.thinking.as_ref())
                .map(|thinking| {
                    thinking
                        .choices
                        .iter()
                        .map(|choice| choice.value.clone())
                        .collect::<Vec<_>>()
                })
        };
        ensure!(
            levels(&probed).as_deref() == Some(&["low".to_owned(), "high".to_owned()][..]),
            "the probed harness lacks the model's levels: {probed:?}"
        );
        let fresh = TestClient::connect(&daemon.endpoint(), None).await?;
        let listed = &fresh.hello().harnesses;
        ensure!(
            listed.iter().find(|harness| harness.id == "echo") == Some(&probed),
            "the probe returned {probed:?}, but the list holds {listed:?}"
        );
        check_model_configuration(&client, daemon.root.path()).await
    })
    .await;
    stop(&mut server).await?;
    result.context("model probe test timed out")?
}

/// A thread that continues in a new session, after a move or a harness
/// switch, seeds it once with its history and what changed; the prompt after
/// that goes out alone. A switch launches the new harness with its changes.
#[tokio::test]
async fn a_continued_thread_seeds_its_next_session_once() -> Result<()> {
    let daemon = Daemon::with_other_harness()?;
    let repo = daemon.root.path().join("repo");
    init_repo(&repo)?;
    let feature = daemon.root.path().join("feature");
    let feature = feature.to_str().context("UTF-8 path")?.to_owned();
    git(&repo, &["worktree", "add", "-q", "-b", "feature", &feature])?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let project = client
            .request(&CreateProject {
                path: repo.to_str().context("UTF-8 path")?.to_owned(),
                name: None,
            })
            .await?
            .project
            .path;
        let launched = client
            .request(&LaunchThread {
                prompt: Some(Prompt::new("remember gamma")),
                placement: Placement::Existing(project),
                ..LaunchThread::default()
            })
            .await?;
        let thread = launched.thread;
        let run = launched.run.context("expected run")?;
        ensure!(wait_answer(&client, thread, run).await? == "echo: remember gamma");
        let from = client.request(&ReadThreadState { thread }).await?.state.cwd;
        let to = client
            .request(&viz_client::protocol::MoveThread {
                thread,
                worktree: WorktreeTarget::Existing {
                    path: feature.clone(),
                },
            })
            .await?
            .cwd;
        let send = async |text: &str| {
            let sent = client
                .request(&SendInput {
                    thread,
                    prompt: Some(Prompt::new(text)),
                    request_id: None,
                })
                .await?;
            wait_answer(&client, thread, sent.run).await
        };
        let seeded = send("after the move").await?;
        ensure!(
            seeded.contains(&format!("changed from {from} to {to}"))
                && seeded.contains("]\nremember gamma\n")
                && seeded.ends_with("after the move"),
            "the moved thread's first prompt was not seeded: {seeded:?}"
        );
        ensure!(send("and again").await? == "echo: and again");

        client
            .request(&ConfigureThread {
                thread,
                harness: Some("other".to_owned()),
                changes: vec![OptionChange {
                    option: "model".to_owned(),
                    value: OptionValue::Select("deep".to_owned()),
                }],
            })
            .await?;
        let switched = send("after the switch").await?;
        ensure!(
            switched.contains("changed from echo to other")
                && switched.contains("]\nand again\n")
                && switched.ends_with("after the switch"),
            "the switched thread's first prompt was not seeded: {switched:?}"
        );
        let configured = send("configured").await?;
        ensure!(
            configured.starts_with("echo: deep/"),
            "the new harness did not launch with the switch's changes: {configured:?}"
        );
        ensure!(
            client
                .request(&ReadThreadState { thread })
                .await?
                .state
                .harness
                == "other"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("continued seed test timed out")?
}

/// A handoff seed stops at a completed compaction's `covered_through`, keeping
/// what happened after the covered entry, and when the cutoff is unknown it
/// keeps every earlier entry instead of silently dropping them.
#[tokio::test]
async fn handoff_seed_honors_compaction_covered_through() -> Result<()> {
    let daemon = Daemon::with_other_harness()?;
    let endpoint = daemon.endpoint();
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(60), async {
        let client = connect(&mut server, &endpoint).await?;
        let mut histories = Vec::new();
        for _ in 0..2 {
            let thread = client.request(&LaunchThread::default()).await?.thread;
            let mut prompts = BTreeMap::new();
            for text in ["alpha", "beta", "compact"] {
                let answer = complete(&client, thread, text).await?;
                ensure!(
                    answer.ends_with(text),
                    "unexpected answer for {text}: {answer:?}"
                );
                let entries = all_entries(&client, thread).await?;
                let id = entries
                    .iter()
                    .find_map(|entry| match &entry.data {
                        EntryData::Prompt { prompt, .. } if prompt.text == text => Some(entry.id),
                        EntryData::Prompt { .. }
                        | EntryData::Transcript(_)
                        | EntryData::Run(_)
                        | EntryData::Continued
                        | EntryData::Resumed
                        | EntryData::TaskResult { .. }
                        | EntryData::Reply { .. } => None,
                    })
                    .with_context(|| format!("no prompt entry for {text}"))?;
                prompts.insert(text, id);
            }
            let entries = all_entries(&client, thread).await?;
            let (compaction_id, compaction) = entries
                .iter()
                .find_map(|entry| match &entry.data {
                    EntryData::Transcript(TranscriptEntry {
                        body: Body::Compaction(compaction),
                        ..
                    }) => Some((entry.id, compaction)),
                    EntryData::Transcript(_)
                    | EntryData::Prompt { .. }
                    | EntryData::Run(_)
                    | EntryData::Continued
                    | EntryData::Resumed
                    | EntryData::TaskResult { .. }
                    | EntryData::Reply { .. } => None,
                })
                .context("the compact turn left no compaction entry")?;
            ensure!(
                compaction.status == viz_client::protocol::CompactionStatus::Completed
                    && compaction.summary == "kept the gist",
                "the compaction did not settle: {compaction:?}"
            );
            ensure!(
                compaction.covered_through == prompts.get("compact").copied(),
                "the compaction covered {:?} rather than its turn's prompt {:?}",
                compaction.covered_through,
                prompts.get("compact")
            );
            histories.push((
                thread,
                prompts["alpha"],
                prompts["beta"],
                prompts["compact"],
                compaction_id,
            ));
        }
        let [known, unknown] = histories.as_slice() else {
            bail!("expected two histories");
        };
        let (known_thread, known_alpha, known_beta, known_compact, known_compaction) = *known;
        let (unknown_thread, unknown_alpha, unknown_beta, unknown_compact, unknown_compaction) =
            *unknown;

        drop(client);
        stop(&mut server).await?;
        {
            use sqlx::Connection as _;
            let url = format!("sqlite://{}", daemon.database.display());
            let mut db = sqlx::SqliteConnection::connect(&url).await?;
            let updated = sqlx::query(
                "UPDATE entries
                    SET data = json_set(data, '$.transcript.body.compaction.covered_through', NULL)
                  WHERE id = ?1",
            )
            .bind(unknown_compaction.as_uuid().as_bytes().as_slice())
            .execute(&mut db)
            .await?;
            ensure!(
                updated.rows_affected() == 1,
                "the compaction entry was not updated"
            );
        }
        server = daemon.spawn()?;
        let client = connect(&mut server, &endpoint).await?;
        let entries = all_entries(&client, unknown_thread).await?;
        let cleared = entries
            .iter()
            .find_map(|entry| match &entry.data {
                EntryData::Transcript(TranscriptEntry {
                    body: Body::Compaction(compaction),
                    ..
                }) if entry.id == unknown_compaction => Some(compaction.covered_through),
                EntryData::Transcript(_)
                | EntryData::Prompt { .. }
                | EntryData::Run(_)
                | EntryData::Continued
                | EntryData::Resumed
                | EntryData::TaskResult { .. }
                | EntryData::Reply { .. } => None,
            })
            .context("the unknown compaction disappeared")?;
        ensure!(
            cleared.is_none(),
            "covered_through was not cleared: {cleared:?}"
        );

        let mut answers = Vec::new();
        for thread in [known_thread, unknown_thread] {
            client
                .request(&ConfigureThread {
                    thread,
                    harness: Some("other".to_owned()),
                    changes: Vec::new(),
                })
                .await?;
            answers.push(complete(&client, thread, "after the switch").await?);
        }
        let known_answer = &answers[0];
        ensure!(
            known_answer.contains(&format!(
                "[summary of everything earlier entry={known_compaction}]"
            )) && known_answer.contains("kept the gist"),
            "the known cutoff seed did not tell the summary: {known_answer}"
        );
        for (what, id) in [
            ("alpha", known_alpha),
            ("beta", known_beta),
            ("compact", known_compact),
        ] {
            ensure!(
                !known_answer.contains(&format!("entry={id}")),
                "the seed told {what} entry {id} that the compaction covers: {known_answer}"
            );
        }
        let unknown_answer = &answers[1];
        ensure!(
            unknown_answer.contains(&format!(
                "[summary of some earlier history entry={unknown_compaction}]"
            )) && unknown_answer.contains("kept the gist"),
            "the unknown cutoff seed did not tell the summary: {unknown_answer}"
        );
        for (what, id) in [
            ("alpha", unknown_alpha),
            ("beta", unknown_beta),
            ("compact", unknown_compact),
        ] {
            ensure!(
                unknown_answer.contains(&format!("[user entry={id}]")),
                "the seed silently dropped {what} entry {id} when covered_through was unknown: {unknown_answer}"
            );
        }
        anyhow::Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("handoff seed compaction cutoff test timed out")?
}

/// A setup failure stays durable across a daemon restart, and an explicit
/// retry opens the session without waiting for a prompt.
#[tokio::test]
async fn setup_failure_survives_restart_and_retry_opens_without_a_prompt() -> Result<()> {
    let daemon = Daemon::broken()?;
    let mut server = daemon.spawn()?;

    let result = time::timeout(Duration::from_secs(60), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let thread = client
            .request(&LaunchThread {
                placement: Placement::Unattached,
                harness: Some("broken".into()),
                ..LaunchThread::default()
            })
            .await?
            .thread;

        let state = wait_for_state(&client, thread, Duration::from_secs(20), |state| {
            state.setup_failure.is_some()
        })
        .await?;
        ensure!(
            state.status == ThreadStatus::Failed,
            "a failed setup must show as failed: {:?}",
            state.status
        );
        let failure = state
            .setup_failure
            .as_ref()
            .context("the failed state lost its setup failure")?;
        ensure!(
            failure.reason == SetupFailureReason::Spawn,
            "a harness that exits before initializing is a spawn failure: {failure:?}"
        );
        ensure!(
            failure.detail.contains("closed") || failure.detail.contains("exited"),
            "the failure detail does not name the harness exit: {failure:?}"
        );

        let attempts_path = daemon.root.path().join("attempts");
        wait_for_attempts(&attempts_path, 1).await?;
        ensure!(
            attempts(&attempts_path)? == 1,
            "setup is not retried automatically: {}",
            attempts(&attempts_path)?
        );

        stop(&mut server).await?;
        drop(client);
        server = daemon.spawn()?;
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let state = client.request(&ReadThreadState { thread }).await?.state;
        ensure!(
            state
                .setup_failure
                .as_ref()
                .is_some_and(|failure| failure.reason == SetupFailureReason::Spawn),
            "the restart lost the setup failure: {:?}",
            state.setup_failure
        );
        ensure!(
            state.status == ThreadStatus::Failed,
            "the restart lost the failed status: {:?}",
            state.status
        );

        fs::write(daemon.root.path().join("fixed"), "")?;
        client.request(&RetrySetup { thread }).await?;
        wait_for_attempts(&attempts_path, 2).await?;
        let state = wait_for_state(&client, thread, Duration::from_secs(20), |state| {
            state.setup_failure.is_none()
        })
        .await?;
        ensure!(
            state.status != ThreadStatus::Failed,
            "retrying setup left the thread failed: {:?}",
            state.status
        );
        ensure!(
            attempts(&attempts_path)? == 2,
            "the retry did not run setup again exactly once: {}",
            attempts(&attempts_path)?
        );
        let answer = complete(&client, thread, "after retry").await?;
        ensure!(
            answer == "echo: after retry",
            "the retried setup did not answer: {answer:?}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("setup failure restart test timed out")?
}

/// A prompt launch records its setup failure through the same boundary as
/// background preparation, and settling the failed run does not erase it.
#[tokio::test]
async fn prompt_launch_records_setup_failure() -> Result<()> {
    let daemon = Daemon::broken()?;
    let mut server = daemon.spawn()?;

    let result = time::timeout(Duration::from_secs(60), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let launched = client
            .request(&LaunchThread {
                prompt: Some(Prompt::new("hello")),
                placement: Placement::Unattached,
                harness: Some("broken".into()),
                ..LaunchThread::default()
            })
            .await?;
        let thread = launched.thread;
        let run = launched
            .run
            .context("a prompt launch did not start a run")?;
        let outcome = client
            .request(&WaitThread {
                until: WaitUntil::Done,
                thread,
                run: Some(run),
                timeout_ms: Some(10_000),
            })
            .await?;
        let failed = matches!(
            outcome.run.as_ref().map(|run| &run.state),
            Some(RunState::Failed { .. })
        );
        ensure!(
            failed,
            "the prompt did not fail when setup failed: {:?}",
            outcome.run
        );

        let state = client.request(&ReadThreadState { thread }).await?.state;
        let failure = state
            .setup_failure
            .as_ref()
            .context("the prompt path lost its setup failure after settlement")?;
        ensure!(
            failure.reason == SetupFailureReason::Spawn,
            "the prompt path misclassified its setup failure: {failure:?}"
        );
        let attempts_path = daemon.root.path().join("attempts");
        wait_for_attempts(&attempts_path, 1).await?;
        ensure!(
            attempts(&attempts_path)? == 1,
            "the prompt path retried setup automatically: {}",
            attempts(&attempts_path)?
        );

        fs::write(daemon.root.path().join("fixed"), "")?;
        client.request(&RetrySetup { thread }).await?;
        wait_for_attempts(&attempts_path, 2).await?;
        wait_for_state(&client, thread, Duration::from_secs(20), |state| {
            state.setup_failure.is_none()
        })
        .await?;
        let answer = complete(&client, thread, "after prompt retry").await?;
        ensure!(
            answer.ends_with("after prompt retry"),
            "the retried prompt setup did not answer: {answer:?}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("prompt setup failure test timed out")?
}

/// A retry killed while the harness is still opening leaves the failure
/// actionable for the restarted daemon.
#[tokio::test]
async fn setup_retry_survives_crash_before_the_session_opens() -> Result<()> {
    let daemon = Daemon::broken()?;
    let mut server = daemon.spawn()?;

    let result = time::timeout(Duration::from_secs(60), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let thread = client
            .request(&LaunchThread {
                placement: Placement::Unattached,
                harness: Some("broken".into()),
                ..LaunchThread::default()
            })
            .await?
            .thread;
        wait_for_state(&client, thread, Duration::from_secs(20), |state| {
            state.setup_failure.is_some()
        })
        .await?;
        let attempts_path = daemon.root.path().join("attempts");
        wait_for_attempts(&attempts_path, 1).await?;

        fs::write(daemon.root.path().join("stall"), "")?;
        client.request(&RetrySetup { thread }).await?;
        wait_for_attempts(&attempts_path, 2).await?;
        stop(&mut server).await?;
        drop(client);
        server = daemon.spawn()?;

        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        // The interrupted retry is still requested, so the restarted server
        // opens again on its own; it stalls too.
        wait_for_attempts(&attempts_path, 3).await?;
        let state = client.request(&ReadThreadState { thread }).await?.state;
        ensure!(
            state.setup_failure.is_some(),
            "the retry cleared the failure before the session opened: {:?}",
            state.setup_failure
        );
        ensure!(
            state.status == ThreadStatus::Failed,
            "the crash left the thread in the wrong status: {:?}",
            state.status
        );

        // A retry made while that open stalls is not lost when it fails.
        fs::remove_file(daemon.root.path().join("stall"))?;
        fs::write(daemon.root.path().join("fixed"), "")?;
        client.request(&RetrySetup { thread }).await?;
        wait_for_attempts(&attempts_path, 4).await?;
        let state = wait_for_state(&client, thread, Duration::from_secs(20), |state| {
            state.setup_failure.is_none()
        })
        .await?;
        ensure!(
            state.status != ThreadStatus::Failed,
            "the post-crash retry left the thread failed: {:?}",
            state.status
        );
        let answer = complete(&client, thread, "after crash retry").await?;
        ensure!(
            answer == "echo: after crash retry",
            "the post-crash retry did not answer: {answer:?}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("setup retry crash test timed out")?
}

/// A missing harness executable is a configuration error, not a transient
/// spawn failure.
#[tokio::test]
async fn permanent_spawn_failure_is_an_invalid_option() -> Result<()> {
    let daemon = Daemon::broken()?;
    let mut server = daemon.spawn()?;

    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let thread = client
            .request(&LaunchThread {
                placement: Placement::Unattached,
                harness: Some("missing".into()),
                ..LaunchThread::default()
            })
            .await?
            .thread;
        let state = wait_for_state(&client, thread, Duration::from_secs(20), |state| {
            state.setup_failure.is_some()
        })
        .await?;
        let failure = state
            .setup_failure
            .as_ref()
            .context("a missing harness did not record a setup failure")?;
        ensure!(
            failure.reason == SetupFailureReason::InvalidOption,
            "a missing executable must be an invalid option: {failure:?}"
        );
        ensure!(
            failure.detail.contains("viz-missing-harness"),
            "the failure detail does not name the missing executable: {failure:?}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("permanent spawn failure test timed out")?
}

/// Steering input merges into the queued prompt only if the merged prompt
/// keeps every reference: a queued prompt ending in an open code fence would
/// swallow the input's link, so that send is refused and the queued prompt
/// is left as it was.
#[tokio::test]
async fn a_merge_that_would_hide_a_reference_is_refused() -> Result<()> {
    use viz_client::protocol::PromptRef;

    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;

    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        let release = daemon.root.path().join("release");
        let started = daemon.root.path().join("release.started");
        send(&client, thread, &format!("hold {}", release.display())).await?;
        while !started.exists() {
            time::sleep(Duration::from_millis(10)).await;
        }

        let queued = send(&client, thread, "```\nfn main() {}").await?;
        let mut linked = Prompt::new("see ");
        let link = linked.reference(
            "a.rs",
            PromptRef::File {
                path: "a.rs".into(),
                directory: false,
            },
        );
        linked.text.push_str(&link);
        let refused = client
            .request(&SendInput {
                thread,
                prompt: Some(linked),
                request_id: None,
            })
            .await;
        ensure!(refused.is_err(), "the merge was accepted: {refused:?}");
        fs::write(&release, "")?;
        let answer = wait_answer(&client, thread, queued).await?;
        ensure!(
            answer.contains("fn main() {}") && !answer.contains("a.rs"),
            "the queued prompt changed: {answer:?}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("refused merge test timed out")?
}

/// A stop committed while the harness is still working wins the run. The
/// response that arrives afterwards stays in the transcript as evidence, and
/// the cancellation reaches the harness while that response is outstanding.
#[tokio::test]
async fn stop_wins_over_a_late_response() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;

    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        let path = daemon.root.path().join("slow");
        let run = send(&client, thread, &format!("slow {}", path.display())).await?;
        let started = daemon.root.path().join("slow.started");
        while !started.exists() {
            time::sleep(Duration::from_millis(10)).await;
        }

        let stopped = client
            .request(&StopThread {
                thread,
                scope: StopScope::Run { run },
            })
            .await?;
        ensure!(
            stopped
                .run
                .as_ref()
                .is_some_and(|stopped| stopped.id == run && stopped.state == RunState::Running),
            "the stop did not commit against the running attempt: {stopped:?}"
        );

        let outcome = client
            .request(&WaitThread {
                until: WaitUntil::Done,
                thread,
                run: Some(run),
                timeout_ms: Some(10_000),
            })
            .await?;
        ensure!(
            outcome.end == WaitEnd::Done,
            "the stopped attempt never ended"
        );
        let state = outcome.run.context("no run in the wait result")?.state;
        ensure!(
            state == RunState::Cancelled,
            "the late response reclassified the run as {state:?}"
        );

        let cancels = fs::read_to_string(daemon.root.path().join("slow.cancels"))?;
        ensure!(
            cancels.lines().count() >= 2,
            "the winning stop was not re-delivered while the response was outstanding: {cancels:?}"
        );

        let page = client
            .request(&ListEntries {
                thread,
                anchor: EntryAnchor::Latest,
                limit: Some(10),
            })
            .await?;
        let answer = page.entries.iter().any(|entry| {
            matches!(&entry.data, EntryData::Transcript(entry)
                if matches!(&entry.body, Body::Text(text)
                    if text.text.starts_with("echo: slow")))
        });
        ensure!(answer, "the late response was discarded instead of kept");
        let end = page
            .entries
            .iter()
            .find_map(|entry| match &entry.data {
                EntryData::Run(end) => Some(end),
                EntryData::Prompt { .. }
                | EntryData::Transcript(_)
                | EntryData::Continued
                | EntryData::Resumed
                | EntryData::TaskResult { .. }
                | EntryData::Reply { .. } => None,
            })
            .context("the stopped run has no end entry")?;
        ensure!(
            end.stop_reason == Some(StopReason::Cancelled) && end.answer.is_none(),
            "the late response settled the run: {end:?}"
        );

        let later = client
            .request(&StopThread {
                thread,
                scope: StopScope::Run { run },
            })
            .await?;
        ensure!(
            later
                .run
                .as_ref()
                .is_some_and(|later| later.state == RunState::Cancelled),
            "a later stop changed the settled outcome: {later:?}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("late-response stop test timed out")?
}

/// Stopping a thread withdraws the question its harness is waiting on, so the
/// pending request disappears from both thread state and the request list.
#[tokio::test]
async fn a_stop_withdraws_a_pending_question() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        let _run = send(&client, thread, "ask").await?;
        let _request = wait_pending_request(&client, thread).await?;
        let stopped = client
            .request(&StopThread {
                thread,
                scope: StopScope::Turn,
            })
            .await?;
        ensure!(
            stopped
                .run
                .as_ref()
                .is_some_and(|run| run.state == RunState::Running),
            "the stop did not address the running attempt: {stopped:?}"
        );
        let state = client.request(&ReadThreadState { thread }).await?.state;
        ensure!(
            state.requests.is_empty(),
            "the stopped question stayed pending: {:?}",
            state.requests
        );
        let page = client
            .request(&ListRequests {
                thread,
                after: None,
                limit: Some(10),
            })
            .await?;
        ensure!(
            page.requests.is_empty(),
            "the stopped question is still listed: {page:?}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("stop question withdrawal test timed out")?
}

/// A run stopped before its harness could settle recovers cancelled, not
/// interrupted, after a crash.
#[tokio::test]
async fn a_stopped_run_recovers_cancelled_after_a_crash() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let endpoint = daemon.endpoint();
    let client = connect(&mut server, &endpoint).await?;
    let thread = client.request(&LaunchThread::default()).await?.thread;
    let path = daemon.root.path().join("stubborn");
    let run = send(&client, thread, &format!("stubborn {}", path.display())).await?;
    wait_file(&path.with_extension("started")).await?;
    client
        .request(&StopThread {
            thread,
            scope: StopScope::Run { run },
        })
        .await?;
    server.kill().await?;
    server.wait().await?;
    let mut restarted = daemon.spawn()?;
    let client = connect(&mut restarted, &endpoint).await?;
    let outcome = client
        .request(&WaitThread {
            until: WaitUntil::Done,
            thread,
            run: Some(run),
            timeout_ms: Some(10_000),
        })
        .await?;
    ensure!(
        outcome
            .run
            .as_ref()
            .is_some_and(|run| run.state == RunState::Cancelled),
        "the stopped run recovered as {outcome:?}"
    );
    stop(&mut restarted).await?;
    Ok(())
}

/// A stop whose harness ignores cancellation re-delivers `session/cancel`
/// until the grace expires, then settles the turn cancelled and lets the
/// thread start a fresh session for its next prompt.
#[tokio::test]
async fn a_harness_ignoring_cancel_does_not_hold_a_stopped_turn_open() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        let path = daemon.root.path().join("stubborn");
        let run = send(&client, thread, &format!("stubborn {}", path.display())).await?;
        wait_file(&path.with_extension("started")).await?;

        let stopped = time::Instant::now();
        client
            .request(&StopThread {
                thread,
                scope: StopScope::Run { run },
            })
            .await?;
        let outcome = client
            .request(&WaitThread {
                until: WaitUntil::Done,
                thread,
                run: Some(run),
                timeout_ms: Some(10_000),
            })
            .await?;
        let state = outcome.run.context("no run in the wait result")?.state;
        ensure!(
            state == RunState::Cancelled,
            "the stopped turn settled as {state:?}"
        );
        ensure!(
            stopped.elapsed() >= Duration::from_secs(1),
            "the harness was not given its cancellation grace: {:?}",
            stopped.elapsed()
        );
        let cancels = fs::read_to_string(path.with_extension("cancels"))?;
        ensure!(
            cancels.lines().count() >= 2,
            "cancellation was not re-delivered before the grace expired: {cancels:?}"
        );
        let answer = complete(&client, thread, "again").await?;
        ensure!(
            answer.ends_with("again"),
            "the thread did not answer after the stopped turn: {answer:?}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("ignored-cancel stop test timed out")?
}

/// Force two separate publishes without a message boundary or a turn end.
#[tokio::test]
async fn partial_prose_survives_a_crash_once() -> Result<()> {
    let daemon = Daemon::named("partial-prose")?;
    let mut server = daemon.spawn()?;
    let endpoint = daemon.endpoint();
    let client = connect(&mut server, &endpoint).await?;
    let thread = client.request(&LaunchThread::default()).await?.thread;
    let gate = daemon.root.path().join("prose");
    let releases = hold_releases(daemon.root.path(), "prose", 2);
    let sent = client
        .request(&SendInput {
            thread,
            prompt: Some(Prompt::new(format!("partial-prose {}", gate.display()))),
            request_id: None,
        })
        .await?;
    let wait_for_text = async |expected: &str| -> Result<(EntryId, u64)> {
        loop {
            let entries = all_entries(&client, thread).await?;
            if let [(id, text)] = prose_segments(&entries).as_slice()
                && *text == expected
            {
                let rev = entries
                    .iter()
                    .find(|entry| entry.id == *id)
                    .map_or(0, |entry| entry.rev);
                return Ok((*id, rev));
            }
            time::sleep(Duration::from_millis(20)).await;
        }
    };
    let checkpoints = time::timeout(Duration::from_secs(10), async {
        let (id, rev) = wait_for_text("before ").await?;
        fs::write(&releases[0], "")?;
        let (same, later) = wait_for_text("before the crash").await?;
        ensure!(
            same == id && later > rev,
            "the prose checkpoint changed id or did not increment its revision: {id}@{rev} -> {same}@{later}"
        );
        Ok::<_, anyhow::Error>(id)
    })
    .await;
    server.kill().await?;
    for release in releases {
        fs::write(release, "")?;
    }
    let id = checkpoints.context("partial prose was never checkpointed")??;
    let mut restarted = daemon.spawn()?;
    let client = connect(&mut restarted, &endpoint).await?;
    ensure!(interrupted(&client, thread, sent.run).await?);
    let entries = all_entries(&client, thread).await?;
    stop(&mut restarted).await?;
    let prose = prose_segments(&entries);
    ensure!(
        prose == [(id, "before the crash")],
        "unexpected recovered prose: {prose:?}"
    );
    Ok(())
}

fn has_in_progress_compaction(entries: &[Entry]) -> bool {
    entries.iter().any(|entry| {
        matches!(
            &entry.data,
            EntryData::Transcript(TranscriptEntry {
                body: Body::Compaction(compaction),
                ..
            }) if compaction.status == viz_client::protocol::CompactionStatus::InProgress
        )
    })
}

fn overlap_has_tool(entries: &[Entry], title: &str) -> bool {
    entries.iter().any(|entry| {
        matches!(
            &entry.data,
            EntryData::Transcript(TranscriptEntry {
                body: Body::Tool(call),
                ..
            }) if call.title == title
        )
    })
}

fn overlap_has_prose(entries: &[Entry], needle: &str) -> bool {
    entries.iter().any(|entry| {
        matches!(
            &entry.data,
            EntryData::Transcript(TranscriptEntry {
                body: Body::Text(segment),
                ..
            }) if segment.text.contains(needle)
        )
    })
}

fn overlap_release_gate(
    gates: &mut [bool; 4],
    gate: &Path,
    index: usize,
    ready: bool,
) -> Result<()> {
    if ready && !gates[index] {
        gates[index] = true;
        fs::write(format!("{}.{index}", gate.display()), "")?;
    }
    Ok(())
}

/// A thought followed by an in-progress compaction commits in `EntryId` order,
/// the completed compaction updates the in-progress entry in place, and the
/// live overlay never duplicates it.
#[tokio::test]
async fn streamed_compaction_updates_in_place_without_a_live_duplicate() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let writer = connect(&mut server, &daemon.endpoint()).await?;
        let mut viewer = connect(&mut server, &daemon.endpoint()).await?;
        let thread = writer.request(&LaunchThread::default()).await?.thread;
        let Some(Change::ThreadSnapshot { state, .. }) = viewer.watch_thread(thread).await? else {
            bail!("missing thread baseline");
        };
        let mut watched = viz_transcript::Transcript::from_entries(
            &state.page.entries,
            state.page.before,
        );
        let gate = daemon.root.path().join("stream-compact");
        send(
            &writer,
            thread,
            &format!("stream-compact {}", gate.display()),
        )
        .await?;
        let mut committed_ids = Vec::new();
        let mut released = false;
        loop {
            let change = time::timeout(Duration::from_secs(10), viewer.recv())
                .await
                .context("timed out waiting for the streamed compaction")?
                .context("thread watch closed before the turn ended")?;
            let Change::Thread {
                change: ThreadChange::Upsert(entries),
                ..
            } = change
            else {
                continue;
            };
            record_entry_ids(&mut committed_ids, &entries);
            watched.append(&entries);
            if !released && has_in_progress_compaction(&entries) {
                let state = writer.request(&ReadThreadState { thread }).await?.state;
                ensure!(
                    state
                        .live
                        .as_ref()
                        .is_none_or(|live| !live.entries.iter().any(|entry| matches!(entry.body, Body::Compaction(_)))),
                    "the live overlay duplicated a committed compaction: {:?}",
                    state.live
                );
                fs::write(&gate, "")?;
                released = true;
            }
            if entries
                .iter()
                .any(|entry| matches!(entry.data, EntryData::Run(_)))
            {
                break;
            }
        }
        ensure!(released, "the in-progress compaction never committed");
        let fresh_entries = paginated_entries(&writer, thread, 2).await?;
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
        let compactions: Vec<_> = fresh
            .items
            .iter()
            .filter_map(|item| match item {
                viz_transcript::TimelineItem::Compaction(compaction) => Some(compaction),
                viz_transcript::TimelineItem::User(_)
                | viz_transcript::TimelineItem::Text { .. }
                | viz_transcript::TimelineItem::Thinking { .. }
                | viz_transcript::TimelineItem::Tool(_)
                | viz_transcript::TimelineItem::Plan(_)
                | viz_transcript::TimelineItem::Media(_)
                | viz_transcript::TimelineItem::SessionMessage(_)
                | viz_transcript::TimelineItem::Continued { .. }
                | viz_transcript::TimelineItem::TurnStatus { .. }
                | viz_transcript::TimelineItem::TaskResult(_)
                | viz_transcript::TimelineItem::Notice { .. }
                | viz_transcript::TimelineItem::TurnEnd(_) => None,
            })
            .collect();
        ensure!(
            compactions.len() == 1
                && compactions[0].status == viz_client::protocol::CompactionStatus::Completed
                && compactions[0].summary == "streamed gist",
            "the compaction was not updated in place: {compactions:?}"
        );
        let thought = fresh.items.iter().position(|item| {
            matches!(
                item,
                viz_transcript::TimelineItem::Thinking { text, .. }
                    if text.contains("thinking before compaction")
            )
        });
        let compaction = fresh
            .items
            .iter()
            .position(|item| matches!(item, viz_transcript::TimelineItem::Compaction(_)));
        ensure!(
            thought.is_some() && thought < compaction,
            "the thought did not commit before the compaction: thought={thought:?}, compaction={compaction:?}"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await;
    stop(&mut server).await?;
    result.context("streamed compaction test timed out")?
}

/// Overlapping long tools with prose between them commit in `EntryId` order:
/// a continuously watched transcript and freshly paginated history fold to
/// the exact same entry order.
#[tokio::test]
async fn overlapping_tools_keep_commit_order_and_paginated_order_identical() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let writer = connect(&mut server, &daemon.endpoint()).await?;
        let mut viewer = connect(&mut server, &daemon.endpoint()).await?;
        let thread = writer.request(&LaunchThread::default()).await?.thread;
        let Some(Change::ThreadSnapshot { state, .. }) = viewer.watch_thread(thread).await? else {
            bail!("missing thread baseline");
        };
        let mut watched = viz_transcript::Transcript::from_entries(
            &state.page.entries,
            state.page.before,
        );
        let gate = daemon.root.path().join("overlap");
        send(&writer, thread, &format!("overlap {}", gate.display())).await?;

        let mut gates = [false; 4];
        let mut committed_ids = Vec::new();
        loop {
            let change = time::timeout(Duration::from_secs(10), viewer.recv())
                .await
                .context("timed out waiting for overlapping output")?
                .context("thread watch closed before the turn ended")?;
            let Change::Thread {
                change: ThreadChange::Upsert(entries),
                ..
            } = change
            else {
                continue;
            };
            record_entry_ids(&mut committed_ids, &entries);
            watched.append(&entries);
            for (index, ready) in [
                (0, overlap_has_tool(&entries, "first long tool")),
                (1, overlap_has_prose(&entries, "between tools")),
                (2, overlap_has_tool(&entries, "second long tool")),
                (3, overlap_has_tool(&entries, "first long tool done")),
            ] {
                overlap_release_gate(&mut gates, &gate, index, ready)?;
            }
            if entries
                .iter()
                .any(|entry| matches!(entry.data, EntryData::Run(_)))
            {
                break;
            }
        }
        ensure!(
            gates.iter().all(|&released| released),
            "not all overlap gates were released: {gates:?}"
        );

        let fresh_entries = paginated_entries(&writer, thread, 2).await?;
        let fresh = viz_transcript::Transcript::from_entries(&fresh_entries, None);
        let fresh_ids: Vec<EntryId> = fresh_entries.iter().map(|entry| entry.id).collect();
        ensure!(
            committed_ids == fresh_ids,
            "watch commit order {committed_ids:?} differed from fresh pagination order {fresh_ids:?}"
        );
        ensure!(
            watched.items == fresh.items,
            "watched transcript {:?} differed from fresh fold {:?}",
            watched.items,
            fresh.items
        );
        let position = |matches: &dyn Fn(&viz_transcript::TimelineItem) -> bool| {
            fresh.items.iter().position(matches)
        };
        let first = position(&|item| {
            matches!(
                item,
                viz_transcript::TimelineItem::Tool(tool) if tool.record.id == "overlap-a"
            )
        })
        .context("the first overlapping tool is missing")?;
        let prose = position(&|item| {
            matches!(
                item,
                viz_transcript::TimelineItem::Text { text, .. } if text.contains("between tools")
            )
        })
        .context("the intervening prose is missing")?;
        let second = position(&|item| {
            matches!(
                item,
                viz_transcript::TimelineItem::Tool(tool) if tool.record.id == "overlap-b"
            )
        })
        .context("the second overlapping tool is missing")?;
        ensure!(
            first < prose && prose < second,
            "entries are not in start order: first={first}, prose={prose}, second={second}"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await;
    stop(&mut server).await?;
    result.context("overlapping tools test timed out")?
}

/// Threads run at once, while a thread's second input waits for its running
/// turn. A crash leaves the running attempts behind; restart settles them as
/// interrupted without re-running them, and the queued input then runs once.
#[tokio::test]
async fn threads_run_concurrently_and_a_crash_keeps_queued_input() -> Result<()> {
    let daemon = Daemon::named("concurrent-restart")?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(60), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let releases = hold_releases(daemon.root.path(), "restart", 3);
        let mut runs = Vec::with_capacity(releases.len());
        for release in &releases {
            let thread = client.request(&LaunchThread::default()).await?.thread;
            let sent = client
                .request(&SendInput {
                    thread,
                    prompt: Some(Prompt::new(format!("hold {}", release.display()))),
                    request_id: None,
                })
                .await?;
            runs.push((thread, sent.run));
        }
        wait_started(&releases).await?;
        let (first, _) = runs[0];
        let queued = client
            .request(&SendInput {
                thread: first,
                prompt: Some(Prompt::new("after the hold")),
                request_id: None,
            })
            .await?
            .run;
        let state = client.request(&ReadThreadState { thread: first }).await?;
        ensure!(
            state.state.status == ThreadStatus::Working,
            "the held thread stopped working: {:?}",
            state.state.status
        );

        // Kill mid-turn, without a shutdown settlement, and release the
        // orphaned fixture processes so none outlives this test.
        server.kill().await?;
        server.wait().await?;
        for release in &releases {
            fs::write(release, "")?;
        }

        let mut restarted = daemon.spawn()?;
        let client = connect(&mut restarted, &endpoint).await?;
        for (thread, run) in &runs {
            ensure!(
                interrupted(&client, *thread, *run).await?,
                "a run left running by the crash was not interrupted"
            );
        }
        let answer = wait_answer(&client, first, queued).await?;
        ensure!(
            answer.contains("after the hold"),
            "the queued input did not run: {answer:?}"
        );
        stop(&mut restarted).await?;
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("concurrent restart test timed out")??;
    Ok(())
}

/// A terminating daemon closes the connection, and a restart over the same
/// state restores the selected thread or falls back when it was deleted, and
/// continues the turn it interrupted without being asked.
#[tokio::test]
async fn daemon_restart_restores_selection() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;

    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let mut client = connect(&mut server, &endpoint).await?;
        let selected = client.request(&LaunchThread::default()).await?.thread;
        let deleted = client.request(&LaunchThread::default()).await?.thread;
        ensure!(
            complete(&client, selected, "durable").await? == "echo: durable",
            "echo ACP run did not answer before the restart"
        );
        client
            .request(&DeleteThread {
                thread: deleted,
                remove_worktree: false,
            })
            .await?;
        // A turn still running when the daemon stops.
        let release = daemon.root.path().join("release");
        let started = daemon.root.path().join("release.started");
        let run = send(&client, selected, &format!("hold {}", release.display())).await?;
        while !started.exists() {
            time::sleep(Duration::from_millis(25)).await;
        }
        let watches = client.restore_watches(Some(selected)).await?;
        ensure!(
            matches!(watches.thread, Some(viz_client::ConnectedThread { thread: id, .. }) if id == selected),
            "the selected thread was not watched before the restart"
        );
        let requests = client.requests();
        let wait = WaitThread {
            until: WaitUntil::Done,
            thread: selected,
            run: Some(run),
            timeout_ms: Some(60_000),
        };
        let waiting = requests.request(&wait);
        tokio::pin!(waiting);
        let list = ListThreads::default();
        // WaitThread stays pending while the harness is held. The next control
        // reply proves its request went out before shutdown.
        tokio::select! {
            biased;
            reply = &mut waiting => bail!("the held turn's wait returned before shutdown: {reply:?}"),
            reply = requests.request(&list) => { reply?; }
        }
        terminate(&mut server, &mut client).await?;
        let Err(Error::Closed(pending)) = waiting.await else {
            bail!("the pending request did not fail on disconnect");
        };
        let Err(Error::Closed(late)) = requests.request(&list).await else {
            bail!("the late request did not fail on disconnect");
        };
        ensure!(
            pending == late && !pending.is_empty(),
            "pending and late requests got different close reasons: {pending:?}, {late:?}"
        );
        drop(client);

        server = daemon.spawn()?;
        let mut client = connect(&mut server, &endpoint).await?;
        restore_after_restart(&mut client, selected, deleted).await?;
        // The harness from before the restart may still be holding.
        fs::write(&release, "")?;
        // The interrupted turn continues on its own. The fixture cannot
        // reload sessions, so the server primes a new one with the transcript
        // it persisted before the restart.
        let resumed = client
            .request(&WaitThread {
                until: WaitUntil::Done,
                thread: selected,
                run: None,
                timeout_ms: Some(10_000),
            })
            .await?;
        let Some(RunState::Completed {
            answer: Some(answer),
        }) = resumed.run.clone().map(|run| run.state)
        else {
            bail!("the interrupted turn did not resume to completion: {resumed:?}");
        };
        ensure!(
            answer.contains("]\ndurable\n")
                && answer.ends_with("Continue from where you left off."),
            "the resumed turn did not continue the persisted transcript: {answer:?}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("daemon restart test timed out")?
}

#[tokio::test]
async fn a_reconnected_thread_matches_fresh_history_after_a_multipage_outage() -> Result<()> {
    use viz_transcript::Transcript;

    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(40), async {
        let mut writer = connect(&mut server, &daemon.endpoint()).await?;
        let release = daemon.root.path().join("journal-release");
        let launched = writer
            .request(&LaunchThread {
                prompt: Some(Prompt::new(format!("journal {}", release.display()))),
                ..LaunchThread::default()
            })
            .await?;
        let thread = launched.thread;

        // Attach one owning session before the outage. Its reconnect baseline
        // must be bounded; older pages are fetched on demand from the daemon.
        writer.start_session(Some(thread)).await?;
        writer.wait_for_tool(thread, "before disconnect").await?;

        writer.live_client()?.close();
        writer.wait_disconnected().await?;
        fs::write(&release, "")?;
        let settled = writer
            .request(&WaitThread {
                until: WaitUntil::Done,
                thread,
                run: launched.run,
                timeout_ms: Some(20_000),
            })
            .await?;
        ensure!(
            settled
                .run
                .is_some_and(|run| run.state.status().is_settled())
        );

        // The same SessionHandle reconnects on its own and replaces the
        // transcript with a new baseline, not a replay of the old one.
        writer.wait_connected().await?;
        let reconnected = writer
            .session
            .as_ref()
            .and_then(|session| session.thread.clone())
            .context("the session lost its reconnected thread baseline")?;
        ensure!(
            reconnected.state.page.before.is_some(),
            "the reconnect baseline was not bounded; it returned full history"
        );

        let mut loaded_entries = reconnected.state.page.entries.clone();
        let mut before = reconnected.state.page.before;
        while let Some(entry) = before {
            let page = writer
                .request(&ListEntries {
                    thread,
                    anchor: EntryAnchor::Before { entry },
                    limit: Some(limits::MAX_PAGE_LIMIT),
                })
                .await?;
            loaded_entries.splice(0..0, page.entries);
            before = page.before;
        }
        let revised: Vec<_> = loaded_entries
            .iter()
            .filter(|entry| {
                matches!(
                    &entry.data,
                    EntryData::Transcript(TranscriptEntry {
                        body: Body::Tool(call),
                        ..
                    }) if call.id == "journal-original"
                )
            })
            .collect();
        ensure!(
            revised.len() == 1
                && matches!(
                    &revised[0].data,
                    EntryData::Transcript(TranscriptEntry {
                        body: Body::Tool(call),
                        ..
                    }) if call.title == "after disconnect"
                )
                && revised[0].rev >= 1,
            "the revised tool was not stored once in place with a bumped rev: {revised:?}"
        );
        let loaded = Transcript::from_entries(&loaded_entries, None);

        let mut fresh = Transcript::default();
        let mut anchor = EntryAnchor::default();
        let mut pages = Vec::new();
        loop {
            let page = writer
                .request(&ListEntries {
                    thread,
                    anchor,
                    limit: Some(limits::MAX_PAGE_LIMIT),
                })
                .await?;
            let before = page.before;
            pages.push(page);
            let Some(entry) = before else { break };
            anchor = EntryAnchor::Before { entry };
        }
        ensure!(pages.len() > 1, "the fixture did not span multiple pages");
        for page in pages.iter().rev() {
            fresh.append(&page.entries);
        }
        ensure!(
            loaded.items == fresh.items,
            "the bounded reconnect baseline plus older pages did not match a fresh fold"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("reconnected thread snapshot test timed out")??;
    stop(&mut server).await
}

#[tokio::test]
async fn deleting_a_watched_thread_releases_its_subscription_slot() -> Result<()> {
    use viz_client::protocol::Watch;

    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(120), async {
        let mut connection = loop {
            if let Ok(connection) = Client::connect(&daemon.endpoint(), None).await {
                break connection;
            }
            if let Some(status) = server.try_wait()? {
                bail!("viz server exited before accepting connections: {status}");
            }
            time::sleep(Duration::from_millis(25)).await;
        };
        // The server admits at most 32 thread watches. A committed deletion is
        // final for its watch, so cycling watch-delete past that cap on one
        // connection must keep working.
        for cycle in 0..33_u32 {
            let thread = connection
                .client
                .request(&LaunchThread::default())
                .await?
                .thread;
            let stream = WatchGeneration(u64::from(cycle) + 1);
            let baseline = connection.client.request(&Watch { thread, stream }).await?;
            ensure!(baseline.stream == stream);
            connection
                .client
                .request(&DeleteThread {
                    thread,
                    remove_worktree: false,
                })
                .await?;
            deletion_reset(&mut connection, stream).await?;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("watch deletion slot test timed out")??;
    stop(&mut server).await
}

/// A rename's optimistic edit clears as soon as the revision its
/// acknowledgment names arrives, even when the rename is the last write and
/// its final record belongs to the watched thread rather than the workspace.
#[tokio::test]
async fn an_acknowledged_rename_clears_without_later_writes() -> Result<()> {
    use viz_client::{
        Ticket,
        workspace::{Edit, WorkspaceReplica},
    };

    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(10), async {
        let mut client = connect(&mut server, &daemon.endpoint()).await?;
        let thread = client
            .request(&LaunchThread {
                title: Some("Named".into()),
                ..LaunchThread::default()
            })
            .await?
            .thread;
        // A finished turn leaves the thread with no background writes that
        // could advance the revision on the rename's behalf.
        complete(&client, thread, "settle").await?;
        client.watch_thread(thread).await?;
        let baseline = client.watch_workspace().await?;
        let mut replica = WorkspaceReplica::from_snapshot(baseline.seq, baseline.state);
        // Clearing the title hands naming back to the prompt, with no
        // follow-up write to the harness. The optimistic title differs from
        // the one the server derives, so the summary shows which one the
        // replica holds.
        let ticket = Ticket::default().next();
        replica.hold_thread_edit(ticket, thread, Edit::Title("Optimistic".into()));
        let reply = client
            .live_client()?
            .request_revisioned(&UpdateThread {
                thread,
                title: Patch::Clear,
                project: Patch::Keep,
            })
            .await?;
        replica.acknowledge_thread_edit(ticket, reply.rev);
        while replica.rev() < reply.rev {
            let change = client.recv().await.context("the session ended")?;
            if let Change::Workspace { seq, changes } = change {
                replica.apply_batch(seq, changes);
            }
        }
        let title = &replica
            .summary(thread)
            .context("the thread vanished")?
            .title;
        ensure!(
            title == "settle",
            "the acknowledged rename stayed pending as {title:?}"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await;
    stop(&mut server).await?;
    result.context("rename acknowledgment test timed out")?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn notification_overflow_reconnects_to_the_latest_workspace_state() -> Result<()> {
    use viz_client::protocol::{Draft, DraftId, DraftWritten, SaveDraft};

    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(40), async {
        let endpoint = daemon.endpoint();
        let writer = connect(&mut server, &endpoint).await?;
        let (mut session, gate) = SlowSession::start(&endpoint, None);
        session.wait_connected().await?;

        let id = DraftId::for_thread(writer.request(&LaunchThread::default()).await?.thread);
        let mut latest = 0;
        let mut revision = None;
        for updated_at in 1..=1100 {
            let Ok(DraftWritten::Saved { revision: saved }) = writer
                .request(&SaveDraft {
                    draft: Draft {
                        id,
                        prompt: Prompt::new(format!("draft {updated_at}")),
                        updated_at,
                    },
                    expected_revision: revision,
                })
                .await
            else {
                break;
            };
            revision = Some(saved);
            latest = updated_at;
        }
        ensure!(latest > 0, "no draft save was acknowledged");
        gate.store(true, Ordering::Release);

        let resumed = session.wait_connected().await?;
        let SessionEvent::Connected { workspace, .. } = resumed else {
            bail!("the automatic reconnect did not publish Connected");
        };
        // A save committed just before the overflow may have lost its reply, so
        // the baseline can be newer than the last acknowledged draft.
        ensure!(
            workspace
                .state
                .draft_summaries
                .iter()
                .any(|draft| draft.id == id && draft.updated_at >= latest),
            "the automatic reconnect baseline did not contain the latest draft"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("notification overflow test timed out")??;
    stop(&mut server).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn notification_overflow_closes_the_connection_and_reconnect_rebaselines() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(60), async {
        let endpoint = daemon.endpoint();
        let writer = connect(&mut server, &endpoint).await?;
        let thread = writer.request(&LaunchThread::default()).await?.thread;
        let (mut session, gate) = SlowSession::start(&endpoint, Some(thread));
        session.wait_connected().await?;

        // The session callback is stalled, so its inbox overflows while this
        // separate connection keeps committing thread updates.
        let mut latest = 0;
        for title in 0..1100_u32 {
            if writer
                .request(&UpdateThread {
                    thread,
                    title: Patch::Set(format!("title {title}")),
                    project: Patch::Keep,
                })
                .await
                .is_err()
            {
                break;
            }
            latest = title;
        }
        ensure!(latest > 0, "no thread update was acknowledged");
        gate.store(true, Ordering::Release);

        let resumed = session.wait_connected().await?;
        let SessionEvent::Connected {
            workspace,
            thread: Some(baseline),
            ..
        } = resumed
        else {
            bail!("the reconnect did not return the selected thread baseline");
        };
        ensure!(
            baseline.thread == thread,
            "the reconnect baseline covered a different thread"
        );
        let title = workspace
            .state
            .threads
            .iter()
            .find(|summary| summary.id == thread)
            .map(|summary| summary.title.as_str())
            .context("the reconnect baseline lost the selected thread summary")?;
        let observed = title
            .strip_prefix("title ")
            .and_then(|value| value.parse::<u32>().ok())
            .context("the reconnect baseline carried a stale title")?;
        ensure!(
            observed >= latest,
            "the reconnect baseline preceded the last acknowledged update"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("thread notification overflow test timed out")??;
    stop(&mut server).await
}

/// A workspace baseline whose pinned subscription overflows between two real
/// pages makes the production session reconnect, and the replica it settles
/// on equals a fresh one, revision included.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_baseline_overflowing_between_pages_reconnects_to_a_fresh_replica() -> Result<()> {
    use viz_client::protocol::{Draft, DraftId, DraftWritten, SaveDraft};

    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(40), async {
        let writer = connect(&mut server, &daemon.endpoint()).await?;
        for index in 0..34 {
            let path = daemon.root.path().join(format!("project-{index}"));
            fs::create_dir(&path)?;
            writer
                .request(&CreateProject {
                    path: path.to_str().context("non-UTF-8 fixture path")?.to_owned(),
                    name: Some(format!("{index}{}", "P".repeat(90_000))),
                })
                .await?;
        }

        let PageHold {
            endpoint,
            held,
            release,
        } = PageHold::start(
            daemon.root.path().join("paging.sock"),
            daemon.socket.as_path().to_owned(),
        )?;
        let (events, mut received) = tokio::sync::mpsc::unbounded_channel();
        let _session = SessionHandle::start(Ok(endpoint), None, move |event| {
            if events.send(event).is_err() {
                eprintln!("a session event arrived after the test stopped reading");
            }
        });

        held.await
            .context("the session never asked for a second baseline page")?;
        let draft = DraftId::for_thread(writer.request(&LaunchThread::default()).await?.thread);
        let mut revision = None;
        for updated_at in 1..=300 {
            let saved = writer
                .request(&SaveDraft {
                    draft: Draft {
                        id: draft,
                        prompt: Prompt::new(format!("draft {updated_at}")),
                        updated_at,
                    },
                    expected_revision: revision,
                })
                .await?;
            let DraftWritten::Saved { revision: saved } = saved else {
                bail!("an uncontended draft save conflicted");
            };
            revision = Some(saved);
        }
        ensure!(release.send(()).is_ok(), "the paging proxy stopped");

        let mut overflowed = false;
        let resumed = loop {
            match received
                .recv()
                .await
                .context("the session ended before reconnecting")?
            {
                SessionEvent::Disconnected { was_connected, .. } => {
                    ensure!(!was_connected, "the overflowed baseline was published");
                    overflowed = true;
                }
                SessionEvent::Connected { workspace, .. } => break workspace,
                SessionEvent::Fatal(detail) => bail!("the session failed: {detail}"),
                SessionEvent::Endpoint(_)
                | SessionEvent::Change { .. }
                | SessionEvent::WatchThreadFailed { .. }
                | SessionEvent::WatchGitFailed { .. } => {}
            }
        };
        ensure!(
            overflowed,
            "the session published a baseline that overflowed"
        );

        let mut fresh = TestClient::connect(&daemon.endpoint(), None).await?;
        let fresh = fresh.watch_workspace().await?;
        ensure!(
            resumed == fresh,
            "the reconnected replica differs from a fresh baseline"
        );
        ensure!(
            resumed
                .state
                .draft_summaries
                .iter()
                .any(|summary| summary.id == draft && summary.updated_at == 300),
            "the reconnected replica lost the last draft save"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("baseline overflow test timed out")??;
    stop(&mut server).await
}

#[tokio::test]
async fn workspace_pages_share_a_revision_and_buffer_concurrent_changes() -> Result<()> {
    use viz_client::protocol::{WatchGeneration, WatchWorkspace, WorkspaceChange};

    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(20), async {
        let mut driver = connect(&mut server, &daemon.endpoint()).await?;
        let mut projects = Vec::new();
        for index in 0..34 {
            let path = daemon.root.path().join(format!("project-{index}"));
            fs::create_dir(&path)?;
            let path = path.to_str().context("non-UTF-8 fixture path")?.to_owned();
            driver.request(&CreateProject {
                path: path.clone(), name: Some(format!("{index}{}", "P".repeat(90_000))),
            }).await?;
            projects.push(path);
        }
        let watch = WatchWorkspace { stream: WatchGeneration(11), next: false };
        let viz_client::protocol::DirectoryPage { seq, mut state, mut more } = driver.request(&watch).await?;
        ensure!(more, "fixture should span directory pages");
        let changed = projects.last().context("missing last project")?.clone();
        driver.request(&RenameProject { project: changed.clone(), name: "renamed".into() }).await?;
        while more {
            let viz_client::protocol::DirectoryPage { seq: next_seq, state: next, more: continues } =
                driver.request(&WatchWorkspace { next: true, ..watch }).await?;
            ensure!(seq == next_seq);
            state.extend(next);
            more = continues;
        }
        ensure!(state.len() == projects.len());
        ensure!(state.iter().any(|change| matches!(change,
            WorkspaceChange::ProjectUpsert { project } if project.path == changed && project.name.starts_with('3')
        )));
        let delta = loop {
            let note = time::timeout(Duration::from_secs(5), driver.connection.notifications.recv())
                .await
                .context("timed out waiting for the buffered rename after the final baseline page")?
                .context("connection closed before the buffered rename arrived")?;
            if let viz_client::protocol::Notification::WorkspaceDelta(delta) = note {
                break delta;
            }
        };
        ensure!(delta.base == seq && delta.seq > seq);
        ensure!(delta.change.iter().any(|change| matches!(change,
            WorkspaceChange::ProjectUpsert { project } if project.path == changed && project.name == "renamed"
        )));
        Ok::<_, anyhow::Error>(())
    }).await.context("directory paging test timed out")??;
    stop(&mut server).await
}

#[tokio::test]
async fn opaque_tool_metadata_keeps_the_tool_hydratable() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(30), async {
        let writer = connect(&mut server, &daemon.endpoint()).await?;
        let thread = writer.request(&LaunchThread::default()).await?.thread;
        let mut viewer = connect(&mut server, &daemon.endpoint()).await?;
        let Some(Change::ThreadSnapshot { .. }) = viewer.watch_thread(thread).await? else {
            bail!("missing thread baseline");
        };
        let run = send(&writer, thread, "meta-tool").await?;

        let committed = loop {
            let change = time::timeout(Duration::from_secs(10), viewer.recv())
                .await
                .context("the committed metadata tool was dropped")?
                .context("viewer closed before the metadata tool")?;
            if let Change::Thread {
                change: ThreadChange::Upsert(entries),
                ..
            } = change
                && let Some(entry) = meta_tool_entry(&entries)
            {
                break entry.clone();
            }
        };
        ensure!(
            committed.full.is_some(),
            "the projected metadata tool lost its full-payload marker"
        );
        ensure!(
            encode(&committed)?.len() <= limits::ENTRY_WIRE_BUDGET,
            "the committed metadata tool exceeded the entry budget"
        );
        let EntryData::Transcript(transcript) = &committed.data else {
            bail!("the metadata tool was not a transcript entry");
        };
        let Body::Tool(tool) = &transcript.body else {
            bail!("the fallback replaced the metadata tool with another body");
        };
        ensure!(
            tool.id == "meta-tool" && tool.title == "Metadata tool",
            "the projected tool lost its identity"
        );

        let requests = writer.requests();
        let (rev, entry_data) = viz_client::content::entry_revisioned(
            &requests,
            thread,
            committed.id,
            16 * 1024 * 1024,
        )
        .await?;
        ensure!(
            rev == committed.rev,
            "hydrated revision {rev} did not match {}",
            committed.rev
        );
        let EntryData::Transcript(transcript) = entry_data else {
            bail!("hydrated metadata tool had the wrong kind");
        };
        let Body::Tool(tool) = transcript.body else {
            bail!("hydrated metadata tool had the wrong body");
        };
        ensure!(
            tool.meta
                .as_ref()
                .and_then(|meta| meta.get("blob"))
                .and_then(serde_json::Value::as_str)
                .is_some_and(|blob| blob.len() == 300_000),
            "hydration did not restore the opaque tool metadata"
        );
        ensure!(
            wait_answer(&writer, thread, run).await? == "echo: meta-tool",
            "the harness did not finish the metadata tool turn"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("metadata tool test timed out")??;
    stop(&mut server).await
}

#[tokio::test]
async fn oversized_tool_is_bounded_in_live_updates_and_history() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(60), async {
        let release = daemon.root.path().join("big-tool-release");
        let writer = connect(&mut server, &daemon.endpoint()).await?;
        let launched = writer
            .request(&LaunchThread {
                prompt: Some(Prompt::new(format!("big-tool {}", release.display()))),
                ..LaunchThread::default()
            })
            .await?;
        let thread = launched.thread;
        let mut viewer = connect(&mut server, &daemon.endpoint()).await?;
        let Some(Change::ThreadSnapshot { state, .. }) = viewer.watch_thread(thread).await? else {
            bail!("missing thread baseline");
        };
        let mut live = live_big_tool(state.state.live.as_ref());
        while live.is_none() {
            let incoming = time::timeout(Duration::from_secs(10), viewer.recv())
                .await
                .context("live big tool was dropped before delivery")?
                .context("viewer closed before the live big tool")?;
            let Change::Thread {
                change: ThreadChange::Live(delta),
                ..
            } = incoming
            else {
                continue;
            };
            live = delta.upsert.iter().find_map(big_tool).cloned();
        }
        let live = live.context("live big tool was not projected")?;
        ensure!(
            live.title.len() <= limits::ENTRY_WIRE_BUDGET,
            "live tool title was not projected: {} bytes",
            live.title.len()
        );

        fs::write(&release, "")?;
        let settled = writer
            .request(&WaitThread {
                until: WaitUntil::Done,
                thread,
                run: launched.run,
                timeout_ms: Some(20_000),
            })
            .await?;
        ensure!(
            settled
                .run
                .is_some_and(|run| run.state.status().is_settled()),
            "big tool run did not settle"
        );

        let committed = committed_big_tool(&mut viewer).await?;
        assert_bounded_big_tool(&committed)?;

        let fresh = all_entries(&writer, thread).await?;
        let entry = big_tool_entry(&fresh).context("fresh history did not carry the big tool")?;
        assert_bounded_big_tool(entry)?;

        let requests = writer.requests();
        let (rev, entry_data) =
            viz_client::content::entry_revisioned(&requests, thread, entry.id, 16 * 1024 * 1024)
                .await?;
        ensure!(
            rev == entry.rev,
            "hydrated revision {rev} did not match {}",
            entry.rev
        );
        let EntryData::Transcript(transcript) = entry_data else {
            bail!("hydrated big tool had the wrong kind");
        };
        let Body::Tool(tool) = transcript.body else {
            bail!("hydrated big tool had the wrong body");
        };
        ensure!(
            tool.title.len() == 2 * 1024 * 1024,
            "hydrated title was {} bytes",
            tool.title.len()
        );
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("oversized tool test timed out")??;
    stop(&mut server).await
}

#[tokio::test]
async fn plan_removed_clears_plan_in_transcript() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let launched = client
            .request(&LaunchThread {
                prompt: Some(Prompt::new("plan-remove")),
                ..LaunchThread::default()
            })
            .await?;
        let run = launched.run.context("expected run")?;
        ensure!(
            wait_answer(&client, launched.thread, run).await? == "echo: plan-remove",
            "plan-remove turn did not settle"
        );
        let entries = all_entries(&client, launched.thread).await?;
        let transcript = viz_transcript::Transcript::from_entries(&entries, None);
        let plans: Vec<_> = transcript
            .items
            .iter()
            .filter_map(|item| {
                if let viz_transcript::TimelineItem::Plan(plan) = item {
                    Some(plan)
                } else {
                    None
                }
            })
            .collect();
        ensure!(
            plans.len() == 1 && plans[0].id.as_deref() == Some("plan-2"),
            "expected plan-1 to be removed and plan-2 to remain, got {plans:?}"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("plan_removed test timed out")??;
    stop(&mut server).await
}

#[tokio::test]
async fn additional_directories_persisted_and_passed_to_harness() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let relative_err = client
            .request(&LaunchThread {
                additional_directories: vec!["relative/dir".into()],
                ..LaunchThread::default()
            })
            .await;
        ensure!(
            relative_err.is_err(),
            "relative additional_directories should be rejected"
        );

        let dir_a = daemon.root.path().join("extra-a");
        let dir_b = daemon.root.path().join("extra-b");
        fs::create_dir(&dir_a)?;
        fs::create_dir(&dir_b)?;
        let expected = vec![
            dir_a.to_str().context("utf8 dir_a")?.to_owned(),
            dir_b.to_str().context("utf8 dir_b")?.to_owned(),
        ];

        let launched = client
            .request(&LaunchThread {
                prompt: Some(Prompt::new("inspect-prompt")),
                additional_directories: expected.clone(),
                ..LaunchThread::default()
            })
            .await?;
        let run = launched.run.context("expected run")?;
        let answer = wait_answer(&client, launched.thread, run).await?;
        let payload: serde_json::Value =
            serde_json::from_str(answer.strip_prefix("echo: ").context("echo prefix")?)?;
        let seen: Vec<String> = serde_json::from_value(payload["additionalDirectories"].clone())?;
        ensure!(
            seen == expected,
            "harness received {seen:?}, expected {expected:?}"
        );

        let state = client
            .request(&ReadThreadState {
                thread: launched.thread,
            })
            .await?
            .state;
        ensure!(
            state.additional_directories == expected,
            "state additional_directories was {:?}",
            state.additional_directories
        );

        // Also verify `viz thread new --add-dir` via the CLI.
        let cli_out = daemon
            .cli(&[
                "thread",
                "new",
                "--add-dir",
                &expected[0],
                "--add-dir",
                &expected[1],
                "--json",
            ])
            .await?;
        let created: serde_json::Value = serde_json::from_str(&cli_out)?;
        let cli_thread: ThreadId = serde_json::from_value(created["thread"].clone())?;
        let cli_state = client
            .request(&ReadThreadState { thread: cli_thread })
            .await?
            .state;
        ensure!(cli_state.additional_directories == expected);
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("additional_directories test timed out")??;
    stop(&mut server).await
}

#[tokio::test]
async fn audio_capability_speed_option_and_agent_info_exposed() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let launched = client
            .request(&LaunchThread {
                prompt: Some(Prompt::new("hello")),
                ..LaunchThread::default()
            })
            .await?;
        let run = launched.run.context("expected run")?;
        wait_answer(&client, launched.thread, run).await?;

        let state = client
            .request(&ReadThreadState {
                thread: launched.thread,
            })
            .await?
            .state;
        ensure!(
            state.attachments.images && state.attachments.audio,
            "expected images and audio capabilities, got {:?}",
            state.attachments
        );
        ensure!(state.can_fork, "expected can_fork to be true");
        let speed_option = state
            .options
            .iter()
            .find(|option| option.role() == OptionRole::Speed)
            .context("missing Speed config option")?;
        ensure!(
            speed_option.id == "speed"
                && speed_option.value() == OptionValue::Select("standard".into()),
            "unexpected speed option: {speed_option:?}"
        );

        client
            .request(&ConfigureThread {
                thread: launched.thread,
                harness: None,
                changes: vec![OptionChange {
                    option: "speed".into(),
                    value: OptionValue::Select("fast".into()),
                }],
            })
            .await?;
        let updated = client
            .request(&ReadThreadState {
                thread: launched.thread,
            })
            .await?
            .state;
        ensure!(
            updated
                .options
                .iter()
                .find(|option| option.role() == OptionRole::Speed)
                .is_some_and(|option| option.value() == OptionValue::Select("fast".into())),
            "speed option did not update to fast"
        );

        let fresh = TestClient::connect(&daemon.endpoint(), None).await?;
        let harnesses = &fresh.hello().harnesses;
        let echo = harnesses
            .iter()
            .find(|harness| harness.id == "echo")
            .context("missing echo harness")?;
        let info = echo
            .agent_info
            .as_ref()
            .context("expected agent_info on harness")?;
        ensure!(
            info.name == "viz-echo"
                && info.version == "1"
                && info.title.as_deref() == Some("Viz Echo"),
            "unexpected agent_info: {info:?}"
        );

        let cli_text = daemon.cli(&["harness", "list"]).await?;
        ensure!(
            cli_text.contains("[Viz Echo 1]"),
            "viz harness list did not display agent_info: {cli_text}"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("audio/speed/agent_info test timed out")??;
    stop(&mut server).await
}

#[tokio::test]
async fn session_notice_broadcast_live_and_never_persisted_to_entries() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(30), async {
        let release = daemon.root.path().join("notice-release");
        let writer = connect(&mut server, &daemon.endpoint()).await?;
        let launched = writer
            .request(&LaunchThread {
                prompt: Some(Prompt::new(format!("notice-hold {}", release.display()))),
                ..LaunchThread::default()
            })
            .await?;
        let thread = launched.thread;

        let mut viewer = connect(&mut server, &daemon.endpoint()).await?;
        let _ = viewer.watch_thread(thread).await?;

        let started = PathBuf::from(format!("{}.started", release.display()));
        wait_file(&started).await?;
        fs::write(&release, "")?;

        let notice = loop {
            let change = time::timeout(Duration::from_secs(10), viewer.recv())
                .await
                .context("timed out waiting for live notice")?
                .context("viewer closed before live notice")?;
            if let Change::Thread {
                change: ThreadChange::Notice(notice),
                ..
            } = change
            {
                break notice;
            }
        };
        ensure!(
            notice.severity == viz_client::protocol::NoticeSeverity::Warning
                && notice.title == "Rate headroom low"
                && notice.description.as_deref() == Some("Switching to slower tier soon"),
            "unexpected live notice: {notice:?}"
        );

        let run = launched.run.context("expected run")?;
        wait_answer(&writer, thread, run).await?;
        let entries = all_entries(&writer, thread).await?;
        let raw_entries = serde_json::to_string(&entries)?;
        ensure!(
            !raw_entries.contains("Rate headroom low"),
            "notice must never be persisted to entries"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("session notice test timed out")??;
    stop(&mut server).await
}

#[tokio::test]
async fn embedded_context_embeds_small_files_and_attachments_and_falls_back_when_oversized()
-> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let project = daemon.root.path().join("embed-proj");
        fs::create_dir(&project)?;
        fs::write(project.join("small.txt"), "hello embedded world")?;
        fs::write(project.join("large.txt"), "L".repeat(300 * 1024))?;
        let project_path = project.to_str().context("utf8 project")?.to_owned();
        client
            .request(&CreateProject {
                path: project_path.clone(),
                name: Some("embed-proj".into()),
            })
            .await?;

        let small_txt_blob = client
            .request(&viz_client::protocol::PutBlob {
                name: "note.txt".into(),
                mime: "text/plain".into(),
                data: WireBytes(b"attached text".to_vec()),
            })
            .await?;
        let small_bin_blob = client
            .request(&viz_client::protocol::PutBlob {
                name: "data.bin".into(),
                mime: "application/octet-stream".into(),
                data: WireBytes(vec![0, 1, 2, 255]),
            })
            .await?;
        let large_txt_blob = client
            .request(&viz_client::protocol::PutBlob {
                name: "huge.txt".into(),
                mime: "text/plain".into(),
                data: WireBytes(vec![b'x'; 300 * 1024]),
            })
            .await?;
        let audio_blob = client
            .request(&viz_client::protocol::PutBlob {
                name: "clip.wav".into(),
                mime: "audio/wav".into(),
                data: WireBytes(b"RIFF\x00\x00\x00\x00WAVE".to_vec()),
            })
            .await?;

        let mut prompt = Prompt::new("inspect-prompt ");
        prompt.append_reference(
            "small.txt",
            PromptRef::File {
                path: "small.txt".into(),
                directory: false,
            },
        );
        prompt.append_reference(
            "large.txt",
            PromptRef::File {
                path: "large.txt".into(),
                directory: false,
            },
        );
        prompt.append_reference(
            "note.txt",
            PromptRef::Attachment {
                id: small_txt_blob.reference.blob,
                name: "note.txt".into(),
                mime: "text/plain".into(),
            },
        );
        prompt.append_reference(
            "data.bin",
            PromptRef::Attachment {
                id: small_bin_blob.reference.blob,
                name: "data.bin".into(),
                mime: "application/octet-stream".into(),
            },
        );
        prompt.append_reference(
            "huge.txt",
            PromptRef::Attachment {
                id: large_txt_blob.reference.blob,
                name: "huge.txt".into(),
                mime: "text/plain".into(),
            },
        );
        prompt.append_reference(
            "clip.wav",
            PromptRef::Attachment {
                id: audio_blob.reference.blob,
                name: "clip.wav".into(),
                mime: "audio/wav".into(),
            },
        );

        let launched = client
            .request(&LaunchThread {
                placement: Placement::Existing(project_path),
                prompt: Some(prompt),
                ..LaunchThread::default()
            })
            .await?;
        let run = launched.run.context("expected run")?;
        let answer = wait_answer(&client, launched.thread, run).await?;
        let payload: serde_json::Value =
            serde_json::from_str(answer.strip_prefix("echo: ").context("echo prefix")?)?;
        let blocks = payload["blocks"]
            .as_array()
            .context("expected blocks array")?;

        ensure!(
            blocks.iter().any(|block| block["type"] == "resource"
                && block["text"] == "hello embedded world"),
            "small.txt was not embedded as text resource: {blocks:?}"
        );
        ensure!(
            blocks
                .iter()
                .any(|block| block["type"] == "resource_link" && block["name"] == "large.txt"),
            "large.txt did not fall back to resource_link: {blocks:?}"
        );
        ensure!(
            blocks
                .iter()
                .any(|block| block["type"] == "resource" && block["text"] == "attached text"),
            "note.txt attachment was not embedded as text resource: {blocks:?}"
        );
        ensure!(
            blocks.iter().any(|block| block["type"] == "resource"
                && block["hasBlob"] == true
                && block["mimeType"] == "application/octet-stream"),
            "data.bin attachment was not embedded as blob resource: {blocks:?}"
        );
        ensure!(
            blocks
                .iter()
                .any(|block| block["type"] == "resource_link" && block["name"] == "huge.txt"),
            "huge.txt attachment did not fall back to resource_link: {blocks:?}"
        );
        ensure!(
            blocks.iter().any(|block| block["type"] == "audio"
                && block["mimeType"] == "audio/wav"
                && block["hasData"] == true),
            "clip.wav was not sent as inline audio content block: {blocks:?}"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("embedded_context test timed out")??;
    stop(&mut server).await
}

#[tokio::test]
async fn thread_fork_native_session_fork_and_handoff_fallback() -> Result<()> {
    // Part A: Native `session/fork` when advertised.
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let extra = daemon.root.path().join("fork-extra");
        fs::create_dir(&extra)?;
        let extra_str = extra.to_str().context("utf8 extra")?.to_owned();
        let launched = client
            .request(&LaunchThread {
                prompt: Some(Prompt::new("remember alpha")),
                additional_directories: vec![extra_str.clone()],
                ..LaunchThread::default()
            })
            .await?;
        let run = launched.run.context("expected run")?;
        ensure!(wait_answer(&client, launched.thread, run).await? == "echo: remember alpha");

        // Fork via `viz thread fork` CLI to verify both CLI and RPC end-to-end.
        let cli_out = daemon
            .cli(&[
                "thread",
                "fork",
                &launched.thread.to_string(),
                "--title",
                "Forked branch",
                "--json",
            ])
            .await?;
        let forked_json: serde_json::Value = serde_json::from_str(&cli_out)?;
        let forked_thread: ThreadId = serde_json::from_value(forked_json["thread"].clone())?;
        ensure!(forked_thread != launched.thread);

        let forked_entries = all_entries(&client, forked_thread).await?;
        ensure!(
            serde_json::to_string(&forked_entries)?.contains("remember alpha"),
            "forked thread did not clone source transcript history"
        );
        let forked_state = client
            .request(&ReadThreadState {
                thread: forked_thread,
            })
            .await?
            .state;
        ensure!(forked_state.additional_directories == vec![extra_str]);

        let sent = client
            .request(&SendInput {
                thread: forked_thread,
                prompt: Some(Prompt::new("session-id")),
                request_id: None,
            })
            .await?;
        let answer = wait_answer(&client, forked_thread, sent.run).await?;
        ensure!(
            answer.starts_with("echo: session=fork-"),
            "expected forked thread to restore native forked session, got {answer:?}"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("native session/fork test timed out")??;
    stop(&mut server).await?;

    // Part B: Handoff fallback when `session/fork` is not supported.
    let secrets = tempfile::tempdir()?;
    let harness = env_secret_file(secrets.path(), "ECHO_ACP_NO_FORK", "1")?;
    let no_fork = Daemon::configured("no-fork", "", &harness)?;
    let mut server = no_fork.spawn()?;
    time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &no_fork.endpoint()).await?;
        let launched = client
            .request(&LaunchThread {
                prompt: Some(Prompt::new("remember beta")),
                ..LaunchThread::default()
            })
            .await?;
        let run = launched.run.context("expected run")?;
        ensure!(wait_answer(&client, launched.thread, run).await? == "echo: remember beta");
        let state = client
            .request(&ReadThreadState {
                thread: launched.thread,
            })
            .await?
            .state;
        ensure!(!state.can_fork, "can_fork should be false when disabled");

        let forked = client
            .request(&viz_client::protocol::ForkThread {
                thread: launched.thread,
                title: Some("Fallback fork".into()),
            })
            .await?;
        let sent = client
            .request(&SendInput {
                thread: forked.thread,
                prompt: Some(Prompt::new("after fork")),
                request_id: None,
            })
            .await?;
        let answer = wait_answer(&client, forked.thread, sent.run).await?;
        ensure!(
            answer.contains("remember beta") && answer.contains("after fork"),
            "expected handoff context on fallback fork, got {answer:?}"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("fallback fork test timed out")??;
    stop(&mut server).await
}

#[tokio::test]
async fn harness_native_subagents_fold_and_are_ephemeral() -> Result<()> {
    use viz_client::protocol::{CancelWork, StopReason, SubagentState, ToolContent, WorkItem};

    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let thread = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let launched = client
            .request(&LaunchThread {
                prompt: Some(Prompt::new("subagent-demo")),
                ..LaunchThread::default()
            })
            .await?;
        let run = launched.run.context("expected run")?;
        let answer = wait_answer(&client, launched.thread, run).await?;
        ensure!(answer == "echo: subagent-demo ok", "got {answer:?}");

        let state = client
            .request(&ReadThreadState {
                thread: launched.thread,
            })
            .await?
            .state;
        ensure!(
            state.subagents.len() == 2,
            "expected 2 subagents in order, got {:?}",
            state.subagents
        );
        let sub1 = &state.subagents[0];
        ensure!(sub1.session_id == "sub-1");
        ensure!(sub1.title.as_deref() == Some("Build Researcher"));
        ensure!(
            sub1.description.is_none(),
            "expected null description patch to clear description, got {:?}",
            sub1.description
        );
        ensure!(
            sub1.cwd.as_deref() == Some("/tmp/sub-work"),
            "expected omitted cwd to remain unchanged, got {:?}",
            sub1.cwd
        );
        ensure!(sub1.can_cancel);
        ensure!(
            sub1.state
                == Some(SubagentState::Idle {
                    stop_reason: Some(StopReason::EndTurn),
                })
        );
        let sub2 = &state.subagents[1];
        ensure!(sub2.session_id == "sub-2");
        ensure!(sub2.title.as_deref() == Some("Readonly Helper"));
        ensure!(!sub2.can_cancel);
        ensure!(sub2.state == Some(SubagentState::RequiresAction));

        // Verify `viz thread show` prints subagents cleanly.
        let show_text = daemon
            .cli(&["thread", "show", &launched.thread.to_string()])
            .await?;
        ensure!(
            show_text.contains("subagent: sub-1") && show_text.contains("Build Researcher"),
            "expected subagent line in `viz thread show`: {show_text}"
        );

        // Verify ToolContent::Session and folded SessionMessageRecord.
        let entries = all_entries(&client, launched.thread).await?;
        let transcript = viz_transcript::Transcript::from_entries(&entries, None);
        let has_session_tool = transcript.items.iter().any(|item| {
            matches!(
                item,
                viz_transcript::TimelineItem::Tool(tool)
                    if tool.record.content.iter().any(|block| {
                        matches!(block, ToolContent::Session { session_id } if session_id == "sub-1")
                    })
            )
        });
        ensure!(
            has_session_tool,
            "expected tool call with ToolContent::Session(sub-1)"
        );
        let session_msgs: Vec<_> = transcript
            .items
            .iter()
            .filter_map(|item| {
                if let viz_transcript::TimelineItem::SessionMessage(msg) = item {
                    Some(msg)
                } else {
                    None
                }
            })
            .collect();
        ensure!(
            session_msgs.len() == 1,
            "expected 1 folded session message, got {session_msgs:?}"
        );
        ensure!(session_msgs[0].id == "smsg-1");
        ensure!(session_msgs[0].recipient_session_id.as_deref() == Some("sub-1"));
        ensure!(session_msgs[0].text == "Check the build");

        // Unknown and non-cancellable subagents must be rejected.
        ensure!(
            client
                .request(&CancelWork {
                    thread: launched.thread,
                    item: WorkItem::Subagent {
                        session_id: "nonexistent".to_owned(),
                    },
                })
                .await
                .is_err(),
            "unknown subagent cancel should fail"
        );
        ensure!(
            client
                .request(&CancelWork {
                    thread: launched.thread,
                    item: WorkItem::Subagent {
                        session_id: "sub-2".to_owned(),
                    },
                })
                .await
                .is_err(),
            "non-cancellable subagent cancel should fail"
        );

        Ok::<_, anyhow::Error>(launched.thread)
    })
    .await
    .context("harness_native_subagents_fold_and_are_ephemeral timed out")??;
    stop(&mut server).await?;

    // Restart daemon and reconnect: subagents are live harness observations
    // tied to the harness process, so a restart forgets them.
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let state = client.request(&ReadThreadState { thread }).await?.state;
        ensure!(
            state.subagents.is_empty(),
            "ephemeral subagents survived restart: {:?}",
            state.subagents
        );
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("subagents reconnect verification timed out")??;
    stop(&mut server).await
}

#[tokio::test]
async fn cancel_subagent_reaches_active_turn_and_updates_state() -> Result<()> {
    use viz_client::protocol::{StopReason, SubagentState};

    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let gate = daemon.root.path().join("subagent-cancel-gate");
        let launched = client
            .request(&LaunchThread {
                prompt: Some(Prompt::new(format!("subagent-cancel {}", gate.display()))),
                ..LaunchThread::default()
            })
            .await?;
        let run = launched.run.context("expected run")?;
        wait_file(&PathBuf::from(format!("{}.started", gate.display()))).await?;

        // Wait for live SubagentUpdate to appear on ThreadState mid-turn.
        let deadline = time::Instant::now() + Duration::from_secs(10);
        loop {
            let state = client
                .request(&ReadThreadState {
                    thread: launched.thread,
                })
                .await?
                .state;
            if state.subagents.iter().any(|subagent| {
                subagent.session_id == "sub-live"
                    && subagent.state == Some(SubagentState::Running)
                    && subagent.can_cancel
            }) {
                break;
            }
            ensure!(
                time::Instant::now() < deadline,
                "timed out waiting for live subagent state, got {:?}",
                state.subagents
            );
            time::sleep(Duration::from_millis(20)).await;
        }

        // Cancel the child subagent via CLI while the parent turn is still
        // running.
        let cancel_out = daemon
            .cli(&[
                "thread",
                "cancel-subagent",
                &launched.thread.to_string(),
                "sub-live",
            ])
            .await?;
        ensure!(
            cancel_out.contains("cancelled subagent sub-live"),
            "unexpected cancel-subagent output: {cancel_out:?}"
        );

        let answer = wait_answer(&client, launched.thread, run).await?;
        ensure!(
            answer == "echo: subagent-cancelled sub-live",
            "expected harness to observe child session/cancel, got {answer:?}"
        );

        let final_state = client
            .request(&ReadThreadState {
                thread: launched.thread,
            })
            .await?
            .state;
        ensure!(
            final_state.subagents.len() == 1
                && final_state.subagents[0].session_id == "sub-live"
                && !final_state.subagents[0].can_cancel
                && final_state.subagents[0].state
                    == Some(SubagentState::Idle {
                        stop_reason: Some(StopReason::Cancelled),
                    }),
            "unexpected final subagent state: {:?}",
            final_state.subagents
        );
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("cancel_subagent_reaches_active_turn_and_updates_state timed out")??;
    stop(&mut server).await
}

#[tokio::test]
async fn a_v2_turn_settles_once_from_its_idle_state() -> Result<()> {
    use viz_client::protocol::{FileChange, ToolContent};

    let daemon = Daemon::v2()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;

        let answer = complete(&client, thread, "hello").await?;
        ensure!(answer == "echo: hello", "unexpected v2 answer: {answer:?}");
        complete(&client, thread, "tool-stream").await?;
        complete(&client, thread, "diff").await?;

        let failed = send(&client, thread, "error").await?;
        let outcome = client
            .request(&WaitThread {
                until: WaitUntil::Done,
                thread,
                run: Some(failed),
                timeout_ms: Some(10_000),
            })
            .await?;
        let state = outcome.run.context("no failed run")?.state;
        ensure!(
            matches!(&state, RunState::Failed { error: Some(error) } if error.contains("model overloaded")),
            "an error stop after acceptance did not fail the run: {state:?}"
        );

        let entries = all_entries(&client, thread).await?;
        let ends = entries
            .iter()
            .filter(|entry| matches!(entry.data, EntryData::Run(_)))
            .count();
        ensure!(ends == 4, "four v2 turns settled {ends} times");

        let stream = tool_calls(&entries, "stream-tool");
        let streamed: String = stream
            .first()
            .context("the streamed tool is missing")?
            .content
            .iter()
            .filter_map(|content| match content {
                ToolContent::Block(block) => block.payload.get("text")?.as_str(),
                ToolContent::Diff(_) | ToolContent::Terminal(_) | ToolContent::Session { .. } => {
                    None
                }
            })
            .collect();
        ensure!(
            streamed == "compiling\ntesting\n",
            "streamed tool output was not appended in order: {streamed:?}"
        );

        let diff = tool_calls(&entries, "diff-tool");
        let diffs: Vec<_> = diff
            .first()
            .context("the diff tool is missing")?
            .diffs()
            .map(|diff| (diff.path.rsplit('/').next().unwrap_or_default(), &diff.change, diff.old_text.as_deref(), diff.new_text.as_str()))
            .collect();
        let cwd = client.request(&ReadThreadState { thread }).await?.state.cwd;
        ensure!(
            diffs
                == [
                    (
                        "renamed.txt",
                        &FileChange::Move {
                            from: format!("{cwd}/old.txt")
                        },
                        Some("keep\nbefore\n"),
                        "keep\nafter\n"
                    ),
                    ("added.txt", &FileChange::Add, None, "fresh\n"),
                ],
            "the structured diff did not fold into per-file hunks: {diffs:?}"
        );
        anyhow::Ok(())
    })
    .await
    .context("a_v2_turn_settles_once_from_its_idle_state timed out")??;
    stop(&mut server).await
}

#[tokio::test]
async fn cancelling_one_v2_terminal_or_tool_leaves_the_turn_running() -> Result<()> {
    use viz_client::protocol::{CancelWork, ToolCallStatus, WorkItem};

    let daemon = Daemon::v2()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        let release = daemon.root.path().join("release");
        let prompt = format!("cancellable {}", release.display());
        let run = send(&client, thread, &prompt).await?;
        wait_file(&release.with_extension("started")).await?;
        let terminal = WorkItem::Terminal {
            id: "long-terminal".to_owned(),
        };
        let search = WorkItem::ToolCall {
            id: "long-search".to_owned(),
        };
        wait_state(&client, thread, "cancellable work", |state| {
            state.cancellable.contains(&terminal) && state.cancellable.contains(&search)
        })
        .await?;

        let refused = client
            .request(&CancelWork {
                thread,
                item: WorkItem::Terminal {
                    id: "unknown".to_owned(),
                },
            })
            .await;
        ensure!(
            refused.is_err(),
            "work the harness never offered was cancelled"
        );

        let cancelled = daemon
            .cli(&[
                "thread",
                "cancel-terminal",
                &thread.to_string(),
                "long-terminal",
            ])
            .await?;
        ensure!(
            cancelled.contains("cancelled terminal long-terminal"),
            "unexpected cancel-terminal output: {cancelled:?}"
        );
        client
            .request(&CancelWork {
                thread,
                item: search.clone(),
            })
            .await?;
        wait_state(&client, thread, "the cancelled work to clear", |state| {
            state.cancellable.is_empty()
        })
        .await?;

        let running = client
            .request(&WaitThread {
                until: WaitUntil::Done,
                thread,
                run: Some(run),
                timeout_ms: Some(200),
            })
            .await?;
        ensure!(
            running.end == WaitEnd::TimedOut
                && running.run.as_ref().map(|run| &run.state) == Some(&RunState::Running),
            "cancelling one terminal and one tool ended the turn: {running:?}"
        );

        fs::write(&release, "")?;
        let answer = wait_answer(&client, thread, run).await?;
        ensure!(
            answer == format!("echo: {prompt}"),
            "unexpected answer: {answer:?}"
        );
        let entries = all_entries(&client, thread).await?;
        for id in ["long-command", "long-search"] {
            let status = tool_calls(&entries, id).first().map(|tool| tool.status);
            ensure!(
                status == Some(ToolCallStatus::Failed),
                "the cancelled {id} ended {status:?}"
            );
        }
        let command = tool_calls(&entries, "long-command");
        let output = command
            .first()
            .and_then(|tool| tool.terminals.first())
            .map(|terminal| (terminal.output.as_str(), terminal.exit.is_some()));
        ensure!(
            output == Some(("started\ncancelled\n", true)),
            "the agent terminal's output and exit were not shown: {output:?}"
        );
        anyhow::Ok(())
    })
    .await
    .context("cancelling_one_v2_terminal_or_tool_leaves_the_turn_running timed out")??;
    stop(&mut server).await
}

#[tokio::test]
async fn v2_background_work_outlives_its_turn_until_cancelled() -> Result<()> {
    use viz_client::protocol::{CancelWork, WorkItem};

    let daemon = Daemon::v2()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        complete(&client, thread, "background").await?;
        let work = WorkItem::Terminal {
            id: "background-terminal".to_owned(),
        };
        wait_state(&client, thread, "background work", |state| {
            state.background == [work.clone()] && state.cancellable == [work.clone()]
        })
        .await?;

        client
            .request(&CancelWork {
                thread,
                item: work.clone(),
            })
            .await?;
        wait_state(&client, thread, "the background work to end", |state| {
            state.background.is_empty() && state.cancellable.is_empty()
        })
        .await?;
        anyhow::Ok(())
    })
    .await
    .context("v2_background_work_outlives_its_turn_until_cancelled timed out")??;
    stop(&mut server).await
}

#[tokio::test]
async fn a_dead_harness_clears_live_work_and_subagents() -> Result<()> {
    use viz_client::protocol::WorkItem;

    let daemon = Daemon::v2()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        let release = daemon.root.path().join("harness-exit");
        complete(
            &client,
            thread,
            &format!("background-exit {}", release.display()),
        )
        .await?;
        let terminal = WorkItem::Terminal {
            id: "background-terminal".to_owned(),
        };
        wait_state(&client, thread, "live work and subagents", |state| {
            state.background == [terminal.clone()]
                && state.cancellable == [terminal.clone()]
                && state
                    .subagents
                    .iter()
                    .any(|subagent| subagent.session_id == "sub-live" && subagent.can_cancel)
        })
        .await?;

        fs::write(&release, "")?;
        wait_state(&client, thread, "dead harness presence to clear", |state| {
            state.background.is_empty()
                && state.cancellable.is_empty()
                && state.subagents.is_empty()
        })
        .await?;
        anyhow::Ok(())
    })
    .await
    .context("a_dead_harness_clears_live_work_and_subagents timed out")??;
    stop(&mut server).await
}

#[tokio::test]
async fn a_crashed_v2_prompt_is_retried_under_its_key_without_running_twice() -> Result<()> {
    let daemon = Daemon::v2()?;
    let mut server = daemon.spawn()?;
    let endpoint = daemon.endpoint();
    let release = daemon.root.path().join("release");
    // The harness inserts the prompt but never confirms it, so viz cannot
    // know it arrived.
    let prompt = format!("hold-unanswered {}", release.display());
    let thread = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &endpoint).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        // The first prompt makes the session one the harness has saved.
        complete(&client, thread, "hello").await?;
        send(&client, thread, &prompt).await?;
        wait_file(&release.with_extension("started")).await?;
        anyhow::Ok(thread)
    })
    .await
    .context("starting the held v2 prompt timed out")??;

    // Crash mid-turn. The orphaned harness exits on its closed pipe once
    // released, without recording an answer.
    server.kill().await?;
    server.wait().await?;
    fs::write(&release, "")?;

    let mut restarted = daemon.spawn()?;
    time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut restarted, &endpoint).await?;
        let outcome = client
            .request(&WaitThread {
                until: WaitUntil::Done,
                thread,
                run: None,
                timeout_ms: Some(10_000),
            })
            .await?;
        let state = outcome.run.context("the restart queued no run")?.state;
        ensure!(
            state
                == RunState::Completed {
                    answer: Some("echo: Continue from where you left off.".to_owned())
                },
            "the retried prompt did not continue: {state:?}"
        );
        let cwd = client.request(&ReadThreadState { thread }).await?.state.cwd;
        let executed = Daemon::v2_prompts(Path::new(&cwd), "executed")?;
        let deduplicated = Daemon::v2_prompts(Path::new(&cwd), "deduplicated")?;
        ensure!(
            deduplicated == [prompt.clone()],
            "the interrupted prompt was not resent under its key: {deduplicated:?}"
        );
        ensure!(
            executed
                == [
                    "hello".to_owned(),
                    prompt.clone(),
                    "Continue from where you left off.".to_owned()
                ],
            "the harness ran the interrupted prompt again: {executed:?}"
        );
        anyhow::Ok(())
    })
    .await
    .context("a_crashed_v2_prompt_is_retried_under_its_key_without_running_twice timed out")??;
    stop(&mut restarted).await
}

/// A retried v2 prompt replays the delivery frozen when its segment first
/// sent it: even after the bot's files and the owner profile the next turn is
/// told of have changed, the retried prompt carries the exact original bytes
/// while the continuation that follows carries the new context.
#[tokio::test]
async fn a_retried_prompt_replays_its_frozen_delivery_envelope() -> Result<()> {
    let daemon = Daemon::v2()?;
    daemon.declare(
        "[bots.keeper]\nname = \"Keeper\"\n\n[bots.keeper.dream]\nafter_idle = \"never\"\n",
    )?;
    fs::write(daemon.root.path().join("USER.md"), "Old profile marker.\n")?;
    let mut server = daemon.spawn()?;
    let endpoint = daemon.endpoint();
    let release = daemon.root.path().join("release");
    let prompt = format!("hold-unanswered {}", release.display());
    let (repo, home, original) = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &endpoint).await?;
        let (_, shown) = daemon
            .cli_json(&["bot", "show", "--json", "keeper"])
            .await?;
        let repo = PathBuf::from(shown["path"].as_str().context("no bot path")?);
        let (_, home) = daemon
            .cli_json(&["bot", "home", "--json", "keeper"])
            .await?;
        let home: ThreadId = home["thread"].as_str().context("no home thread")?.parse()?;
        // A completed turn makes the segment's session restorable, so the
        // restarted server resumes it in the same segment.
        complete(&client, home, "hello").await?;
        fs::write(
            repo.join("SOUL.md"),
            "You are terse.\nFrozen soul marker.\n",
        )?;
        commit_files(&repo, "freeze soul", &["SOUL.md"])?;
        fs::write(
            daemon.root.path().join("USER.md"),
            "Frozen profile marker.\n",
        )?;
        // The harness inserts the prompt but never confirms it, so viz cannot
        // know it arrived.
        send(&client, home, &prompt).await?;
        wait_file(&release.with_extension("started")).await?;
        let executed = Daemon::v2_prompts(&repo, "executed")?;
        ensure!(
            executed.len() == 2,
            "the held prompt did not execute once: {executed:?}"
        );
        let original = executed[1].clone();
        ensure!(
            original.contains("Frozen soul marker.")
                && original.contains("Frozen profile marker.")
                && original.contains(&prompt),
            "the original delivery lacked the bot context: {original:?}"
        );
        anyhow::Ok((repo, home, original))
    })
    .await
    .context("starting the held v2 bot prompt timed out")??;

    // Crash mid-turn, then change both the bot's repository and the owner
    // profile while no server is rendering context.
    server.kill().await?;
    server.wait().await?;
    fs::write(&release, "")?;
    fs::write(
        repo.join("SOUL.md"),
        "You are terse.\nMutated soul marker.\n",
    )?;
    commit_files(&repo, "mutate soul", &["SOUL.md"])?;
    fs::write(
        daemon.root.path().join("USER.md"),
        "Mutated profile marker.\n",
    )?;

    let mut restarted = daemon.spawn()?;
    time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut restarted, &endpoint).await?;
        let outcome = client
            .request(&WaitThread {
                until: WaitUntil::Done,
                thread: home,
                run: None,
                timeout_ms: Some(10_000),
            })
            .await?;
        let state = outcome.run.context("the restart queued no run")?.state;
        ensure!(
            matches!(
                &state,
                RunState::Completed { answer: Some(answer) }
                    if answer.ends_with("Continue from where you left off.")
            ),
            "the retried prompt did not continue: {state:?}"
        );
        let executed = Daemon::v2_prompts(&repo, "executed")?;
        ensure!(
            executed.len() == 3 && executed[1] == original,
            "the original prompt's execution changed: {executed:?}"
        );
        ensure!(
            executed[2].contains("Mutated soul marker.")
                && executed[2].contains("Mutated profile marker.")
                && !executed[2].contains("Frozen soul marker."),
            "the continuation did not render the changed bot context: {:?}",
            executed[2]
        );
        let deduplicated = Daemon::v2_prompts(&repo, "deduplicated")?;
        ensure!(
            deduplicated == [original.clone()],
            "the retried prompt was re-rendered instead of replayed from its frozen delivery: {deduplicated:?}"
        );
        anyhow::Ok(())
    })
    .await
    .context("a_retried_prompt_replays_its_frozen_delivery_envelope timed out")??;
    stop(&mut restarted).await
}

/// One ordered FIFO: a configuration queued behind a running prompt applies
/// after that prompt and before the next, and a harness switch queued mid-
/// flight keeps the same exact order. While the configuration waits, the
/// summary and the detailed state agree on the thread's status and labels.
#[tokio::test]
async fn mid_queue_configuration_and_switch_keep_fifo_order() -> Result<()> {
    let daemon = Daemon::with_other_harness()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(60), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        wait_for_state(&client, thread, Duration::from_secs(10), |state| {
            !state.options.is_empty()
        })
        .await?;

        let holds = hold_releases(daemon.root.path(), "config-hold", 1);
        send(&client, thread, &format!("hold {}", holds[0].display())).await?;
        wait_started(&holds).await?;
        let before = send(&client, thread, "configured").await?;
        client
            .request(&ConfigureThread {
                thread,
                harness: None,
                changes: vec![select_option("model", "deep")],
            })
            .await?;
        let after = send(&client, thread, "configured").await?;
        ensure!(
            before != after,
            "input after a queued configuration merged into the prompt before it"
        );
        let (summary, state) = client.agreeing_projections(thread).await?;
        ensure!(
            summary.status == ThreadStatus::Working && summary.model.as_deref() == Some("Deep"),
            "the queued configuration was not shown while it waited: {summary:?} {:?}",
            state.options
        );
        fs::write(&holds[0], "")?;
        let answer = wait_answer(&client, thread, before).await?;
        ensure!(
            answer == "echo: echo",
            "the prompt queued before the configuration ran under it: {answer:?}"
        );
        let answer = wait_answer(&client, thread, after).await?;
        ensure!(
            answer == "echo: deep/high",
            "the prompt queued after the configuration did not wait for it: {answer:?}"
        );
        let (summary, _) = client.agreeing_projections(thread).await?;
        ensure!(
            summary.status != ThreadStatus::Working,
            "the thread kept working after its queue drained: {summary:?}"
        );

        let holds = hold_releases(daemon.root.path(), "switch-hold", 1);
        send(&client, thread, &format!("hold {}", holds[0].display())).await?;
        wait_started(&holds).await?;
        let before = send(&client, thread, "configured").await?;
        client
            .request(&ConfigureThread {
                thread,
                harness: Some("other".to_owned()),
                changes: vec![select_option("model", "deep")],
            })
            .await?;
        let after = send(&client, thread, "after the switch").await?;
        ensure!(
            before != after,
            "input after a queued switch merged into the prompt before it"
        );
        client.agreeing_projections(thread).await?;
        fs::write(&holds[0], "")?;
        let answer = wait_answer(&client, thread, before).await?;
        ensure!(
            answer == "echo: deep/high",
            "the prompt queued before the switch ran on the wrong session: {answer:?}"
        );
        let answer = wait_answer(&client, thread, after).await?;
        ensure!(
            answer.contains("changed from echo to other") && answer.ends_with("after the switch"),
            "the prompt queued after the switch ran before it applied: {answer:?}"
        );
        let (_, state) = client.agreeing_projections(thread).await?;
        ensure!(
            state.harness == "other",
            "the switch did not apply: {state:?}"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await;
    stop(&mut server).await?;
    result.context("FIFO ordering test timed out")?
}

/// A configuration and a switch queued behind a running prompt survive a
/// crash, and each still applies ahead of the prompt queued after it.
#[tokio::test]
async fn queued_configuration_and_switch_survive_a_crash() -> Result<()> {
    let daemon = Daemon::with_other_harness()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(90), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let configured = client.request(&LaunchThread::default()).await?.thread;
        let switched = client.request(&LaunchThread::default()).await?.thread;
        for thread in [configured, switched] {
            wait_for_state(&client, thread, Duration::from_secs(10), |state| {
                !state.options.is_empty()
            })
            .await?;
        }
        let holds = hold_releases(daemon.root.path(), "crash-hold", 2);
        send(&client, configured, &format!("hold {}", holds[0].display())).await?;
        send(&client, switched, &format!("hold {}", holds[1].display())).await?;
        wait_started(&holds).await?;
        client
            .request(&ConfigureThread {
                thread: configured,
                harness: None,
                changes: vec![select_option("model", "deep")],
            })
            .await?;
        client
            .request(&ConfigureThread {
                thread: switched,
                harness: Some("other".to_owned()),
                changes: vec![select_option("model", "deep")],
            })
            .await?;
        let after_configure = send(&client, configured, "configured").await?;
        let after_switch = send(&client, switched, "after the crash switch").await?;

        server.kill().await?;
        server.wait().await?;
        for hold in &holds {
            fs::write(hold, "")?;
        }
        server = daemon.spawn()?;
        let client = connect(&mut server, &endpoint).await?;
        let answer = wait_answer(&client, configured, after_configure).await?;
        ensure!(
            answer.ends_with("deep/high"),
            "the queued configuration did not survive the crash ahead of its prompt: {answer:?}"
        );
        let answer = wait_answer(&client, switched, after_switch).await?;
        ensure!(
            answer.contains("changed from echo to other")
                && answer.ends_with("after the crash switch"),
            "the queued switch did not survive the crash ahead of its prompt: {answer:?}"
        );
        let (_, state) = client.agreeing_projections(switched).await?;
        ensure!(
            state.harness == "other",
            "the switch did not apply after the crash: {state:?}"
        );
        client.agreeing_projections(configured).await?;
        Ok::<_, anyhow::Error>(())
    })
    .await;
    stop(&mut server).await?;
    result.context("queued configuration crash test timed out")?
}

/// A recovery continuation joins the queue at a higher priority: after a
/// crash, the interrupted turn continues before the input queued behind it.
#[tokio::test]
async fn a_recovery_continuation_runs_ahead_of_queued_input() -> Result<()> {
    let logs = tempfile::tempdir()?;
    let log = logs.path().join("prompts");
    let harness = env_secret_file(
        logs.path(),
        "ECHO_ACP_PROMPT_LOG",
        log.to_str().context("the prompt log path is UTF-8")?,
    )?;
    let daemon = Daemon::configured("recovery", "", &harness)?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(60), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        let holds = hold_releases(daemon.root.path(), "recovery-hold", 1);
        send(&client, thread, &format!("hold {}", holds[0].display())).await?;
        wait_started(&holds).await?;
        let queued = send(&client, thread, "queued behind the crash").await?;

        server.kill().await?;
        server.wait().await?;
        fs::write(&holds[0], "")?;
        server = daemon.spawn()?;
        let client = connect(&mut server, &endpoint).await?;
        wait_answer(&client, thread, queued).await?;
        let prompts: Vec<String> = fs::read_to_string(&log)?
            .lines()
            .map(|line| {
                let line: serde_json::Value = serde_json::from_str(line)?;
                Ok(line["prompt"].as_str().unwrap_or_default().to_owned())
            })
            .collect::<Result<_>>()?;
        let position = |suffix: &str| {
            prompts
                .iter()
                .position(|prompt| prompt.ends_with(suffix))
                .with_context(|| format!("no prompt ending {suffix:?} in {prompts:?}"))
        };
        ensure!(
            position("Continue from where you left off.")? < position("queued behind the crash")?,
            "the queued input ran before the recovery continuation: {prompts:?}"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await;
    stop(&mut server).await?;
    result.context("recovery priority test timed out")?
}

/// A launch with no prompt opens its session on its own, and a harness switch
/// on an idle thread applies before its caller is answered, with no input;
/// the next prompt then runs in the new session with the switch's options.
#[tokio::test]
async fn an_idle_thread_opens_and_switches_without_input() -> Result<()> {
    let daemon = Daemon::with_other_harness()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(60), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        let opened = wait_for_state(&client, thread, Duration::from_secs(10), |state| {
            !state.options.is_empty()
        })
        .await?;
        ensure!(
            opened.status != ThreadStatus::Working,
            "opening a session counted as a turn: {opened:?}"
        );
        client.agreeing_projections(thread).await?;

        client
            .request(&ConfigureThread {
                thread,
                harness: Some("other".to_owned()),
                changes: vec![select_option("model", "deep")],
            })
            .await?;
        let (_, state) = client.agreeing_projections(thread).await?;
        ensure!(
            state.harness == "other",
            "the idle switch did not apply before replying: {state:?}"
        );
        // The new harness's session opens with no input too.
        wait_for_state(&client, thread, Duration::from_secs(10), |state| {
            !state.options.is_empty()
        })
        .await?;
        let seeded = send(&client, thread, "configured").await?;
        let answer = wait_answer(&client, thread, seeded).await?;
        ensure!(
            answer.ends_with("deep/high"),
            "the switched session did not start with the switch's model: {answer:?}"
        );
        client.agreeing_projections(thread).await?;
        Ok::<_, anyhow::Error>(())
    })
    .await;
    stop(&mut server).await?;
    result.context("idle open and switch test timed out")?
}

/// Deleting a thread while a configuration it queued waits behind other work
/// answers the waiting caller that the thread is gone, rather than leaving it
/// waiting for an outcome that will never come.
#[tokio::test]
async fn deleting_a_thread_answers_its_waiting_configuration() -> Result<()> {
    let (daemon, release) = Daemon::gated()?;
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/echo_acp.py");
    let config = fs::read_to_string(&daemon.config)?.replacen(
        "[server]\n",
        "[server]\ndefault_harness = \"echo\"\n",
        1,
    );
    fs::write(&daemon.config, config)?;
    daemon.append(&format!(
        "\n[server.harnesses.other]\ncommand = \"python3\"\nargs = [ {} ]\n",
        toml_string(&fixture)?
    ))?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        // The session open is held at the gate, so the switch queues behind
        // it and its caller waits.
        let thread = client.request(&LaunchThread::default()).await?.thread;
        let requests = client.requests();
        let configure = ConfigureThread {
            thread,
            harness: Some("other".to_owned()),
            changes: Vec::new(),
        };
        let waiting = requests.request(&configure);
        tokio::pin!(waiting);
        tokio::select! {
            biased;
            reply = &mut waiting => bail!("the switch returned while its queue was held: {reply:?}"),
            () = time::sleep(Duration::from_millis(500)) => {}
        }
        // Nothing may move the thread out from under its queued work.
        let moved = client
            .request(&viz_client::protocol::MoveThread {
                thread,
                worktree: WorktreeTarget::Local,
            })
            .await;
        ensure!(
            matches!(&moved, Err(Error::Rpc { message, .. }) if message.contains("queued or running work")),
            "a move overtook the queued switch: {moved:?}"
        );
        client
            .request(&DeleteThread {
                thread,
                remove_worktree: false,
            })
            .await?;
        let answered = time::timeout(Duration::from_secs(5), waiting)
            .await
            .context("the configuration caller still waits after its thread was deleted")?;
        ensure!(
            matches!(
                answered,
                Err(Error::Rpc {
                    code: ErrorCode::NOT_FOUND,
                    ..
                })
            ),
            "the configuration caller was not told its thread is gone: {answered:?}"
        );
        fs::write(&release, "")?;
        Ok::<_, anyhow::Error>(())
    })
    .await;
    stop(&mut server).await?;
    result.context("configuration deletion test timed out")?
}

/// A retried v2 prompt whose delivery embedded a referenced workspace file
/// sends the frozen resource bytes after that file changed on disk.
#[tokio::test]
async fn a_retried_prompt_sends_frozen_referenced_file_bytes() -> Result<()> {
    let daemon = Daemon::v2()?;
    let mut server = daemon.spawn()?;
    let endpoint = daemon.endpoint();
    let project = daemon.root.path().join("frozen-files");
    fs::create_dir(&project)?;
    fs::write(project.join("note.txt"), "original file bytes")?;
    let release = daemon.root.path().join("release");
    let (thread, key, original) = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &endpoint).await?;
        let project_path = project.to_str().context("utf8 project")?.to_owned();
        client
            .request(&CreateProject {
                path: project_path.clone(),
                name: Some("frozen-files".into()),
            })
            .await?;
        let launched = client
            .request(&LaunchThread {
                placement: Placement::Existing(project_path),
                prompt: Some(Prompt::new("hello")),
                ..LaunchThread::default()
            })
            .await?;
        let thread = launched.thread;
        wait_answer(&client, thread, launched.run.context("no hello run")?).await?;
        let mut held = Prompt::new(format!("hold-unanswered {}", release.display()));
        held.append_reference(
            "note.txt",
            PromptRef::File {
                path: "note.txt".into(),
                directory: false,
            },
        );
        client
            .request(&SendInput {
                thread,
                prompt: Some(held),
                request_id: None,
            })
            .await?;
        wait_file(&release.with_extension("started")).await?;
        let blocks = Daemon::v2_blocks(&project)?;
        let original = blocks
            .last()
            .context("the held prompt logged no blocks")?
            .clone();
        ensure!(
            original["deduplicated"] == false
                && original["blocks"]
                    .to_string()
                    .contains("original file bytes"),
            "the held prompt did not embed the original file: {original}"
        );
        let key = original["key"]
            .as_str()
            .context("no prompt key")?
            .to_owned();
        anyhow::Ok((thread, key, original))
    })
    .await
    .context("starting the held embedded-file prompt timed out")??;

    server.kill().await?;
    server.wait().await?;
    fs::write(&release, "")?;
    fs::write(project.join("note.txt"), "mutated file bytes")?;

    let mut restarted = daemon.spawn()?;
    time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut restarted, &endpoint).await?;
        client
            .request(&WaitThread {
                until: WaitUntil::Done,
                thread,
                run: None,
                timeout_ms: Some(10_000),
            })
            .await?;
        let blocks = Daemon::v2_blocks(&project)?;
        let deduplicated = blocks
            .iter()
            .find(|entry| entry["deduplicated"] == true && entry["key"] == key.as_str())
            .context("the retried prompt was not deduplicated")?;
        ensure!(
            deduplicated["blocks"] == original["blocks"],
            "the retried blocks were re-rendered instead of replayed: {deduplicated:?} != {original:?}"
        );
        ensure!(
            deduplicated["blocks"]
                .to_string()
                .contains("original file bytes")
                && !deduplicated["blocks"]
                    .to_string()
                    .contains("mutated file bytes"),
            "the retried blocks carried the mutated file: {deduplicated:?}"
        );
        anyhow::Ok(())
    })
    .await
    .context("replaying the embedded-file prompt timed out")??;
    stop(&mut restarted).await
}

/// When an interrupted prompt's retry actually runs and finishes, the next
/// run is told the bot-file changes the retried prompt never saw, rather than
/// silently treating the skipped continuation's briefing as delivered.
#[tokio::test]
async fn a_retry_that_finishes_records_what_the_replayed_message_told_the_bot() -> Result<()> {
    let daemon = Daemon::v2()?;
    daemon.declare(
        "[bots.keeper]\nname = \"Keeper\"\n\n[bots.keeper.dream]\nafter_idle = \"never\"\n",
    )?;
    let mut server = daemon.spawn()?;
    let endpoint = daemon.endpoint();
    let release = daemon.root.path().join("release");
    let prompt = format!("stall-once-before-insert {}", release.display());
    let (repo, home) = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &endpoint).await?;
        let (_, shown) = daemon
            .cli_json(&["bot", "show", "--json", "keeper"])
            .await?;
        let repo = PathBuf::from(shown["path"].as_str().context("no bot path")?);
        let (_, home) = daemon
            .cli_json(&["bot", "home", "--json", "keeper"])
            .await?;
        let home: ThreadId = home["thread"].as_str().context("no home thread")?.parse()?;
        complete(&client, home, "hello").await?;
        fs::write(repo.join("SOUL.md"), "You are terse.\nFirst change.\n")?;
        commit_files(&repo, "first change", &["SOUL.md"])?;
        send(&client, home, &prompt).await?;
        wait_file(&release.with_extension("started")).await?;
        anyhow::Ok((repo, home))
    })
    .await
    .context("starting the held bot prompt timed out")??;

    server.kill().await?;
    server.wait().await?;
    fs::write(&release, "")?;
    fs::write(repo.join("SOUL.md"), "You are terse.\nSecond change.\n")?;
    commit_files(&repo, "second change", &["SOUL.md"])?;

    let mut restarted = daemon.spawn()?;
    time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut restarted, &endpoint).await?;
        client
            .request(&WaitThread {
                until: WaitUntil::Done,
                thread: home,
                run: None,
                timeout_ms: Some(10_000),
            })
            .await?;
        let executed = Daemon::v2_prompts(&repo, "executed")?;
        ensure!(
            executed.len() == 2
                && executed[1].contains("First change.")
                && !executed
                    .iter()
                    .any(|text| text.contains("Continue from where you left off.")),
            "the retry did not execute the original prompt or sent its continuation anyway: {executed:?}"
        );
        let deduplicated = Daemon::v2_prompts(&repo, "deduplicated")?;
        ensure!(
            deduplicated.is_empty(),
            "the retry was deduplicated instead of executing: {deduplicated:?}"
        );

        complete(&client, home, "next").await?;
        let executed = Daemon::v2_prompts(&repo, "executed")?;
        let next = executed.last().context("the next prompt did not execute")?;
        ensure!(
            next.contains("Second change.") && !next.contains("First change."),
            "the bot's unseen change was suppressed after the retry: {next:?}"
        );
        anyhow::Ok(())
    })
    .await
    .context("bot accounting across a retry test timed out")??;
    stop(&mut restarted).await
}

/// A blank completed compaction summary never cuts history short: the handoff
/// seed keeps every earlier entry.
#[tokio::test]
async fn empty_compaction_summary_does_not_drop_earlier_history() -> Result<()> {
    let daemon = Daemon::with_other_harness()?;
    let endpoint = daemon.endpoint();
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &endpoint).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        let mut ids = Vec::new();
        for text in ["alpha", "beta", "compact-empty"] {
            let answer = complete(&client, thread, text).await?;
            ensure!(
                answer.ends_with(text),
                "unexpected answer for {text}: {answer:?}"
            );
            let entries = all_entries(&client, thread).await?;
            let id = entries
                .iter()
                .find_map(|entry| match &entry.data {
                    EntryData::Prompt { prompt, .. } if prompt.text == text => Some(entry.id),
                    EntryData::Prompt { .. }
                    | EntryData::Transcript(_)
                    | EntryData::Run(_)
                    | EntryData::Continued
                    | EntryData::Resumed
                    | EntryData::TaskResult { .. }
                    | EntryData::Reply { .. } => None,
                })
                .with_context(|| format!("no prompt entry for {text}"))?;
            ids.push(id);
        }
        let entries = all_entries(&client, thread).await?;
        let compaction = entries
            .iter()
            .find_map(|entry| match &entry.data {
                EntryData::Transcript(TranscriptEntry {
                    body: Body::Compaction(compaction),
                    ..
                }) => Some(compaction),
                EntryData::Transcript(_)
                | EntryData::Prompt { .. }
                | EntryData::Run(_)
                | EntryData::Continued
                | EntryData::Resumed
                | EntryData::TaskResult { .. }
                | EntryData::Reply { .. } => None,
            })
            .context("the compact-empty turn left no compaction entry")?;
        ensure!(
            compaction.status == viz_client::protocol::CompactionStatus::Completed
                && compaction.summary.trim().is_empty()
                && compaction.covered_through.is_none(),
            "the blank compaction held a cutoff: {compaction:?}"
        );
        client
            .request(&ConfigureThread {
                thread,
                harness: Some("other".to_owned()),
                changes: Vec::new(),
            })
            .await?;
        let answer = complete(&client, thread, "after empty compaction").await?;
        for (what, id) in ["alpha", "beta", "compact-empty"].iter().zip(&ids) {
            ensure!(
                answer.contains(&format!("[user entry={id}]")),
                "the seed dropped {what} after the blank compaction summary: {answer}"
            );
        }
        ensure!(
            !answer.contains("[summary of"),
            "the seed told a blank compaction summary: {answer}"
        );
        anyhow::Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("empty compaction cutoff test timed out")?
}

/// Forking a thread remaps each cloned compaction's `covered_through` to the
/// forked entry it covers, never leaving a source-thread entry id behind.
#[tokio::test]
async fn forked_compaction_remaps_covered_through() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        for text in ["alpha", "beta", "compact"] {
            let answer = complete(&client, thread, text).await?;
            ensure!(answer.ends_with(text), "unexpected answer for {text}: {answer:?}");
        }
        let source = all_entries(&client, thread).await?;
        let (source_prompt, source_covered) = source
            .iter()
            .find_map(|entry| match &entry.data {
                EntryData::Prompt { prompt, .. } if prompt.text == "compact" => {
                    source
                        .iter()
                        .find_map(|other| match &other.data {
                            EntryData::Transcript(TranscriptEntry {
                                body: Body::Compaction(compaction),
                                ..
                            }) => Some((entry.id, compaction.covered_through)),
                            EntryData::Transcript(_)
                            | EntryData::Prompt { .. }
                            | EntryData::Run(_)
                            | EntryData::Continued
                            | EntryData::Resumed
                            | EntryData::TaskResult { .. }
                            | EntryData::Reply { .. } => None,
                        })
                        .map(|(_, covered)| (entry.id, covered))
                }
                EntryData::Transcript(_)
                | EntryData::Prompt { .. }
                | EntryData::Run(_)
                | EntryData::Continued
                | EntryData::Resumed
                | EntryData::TaskResult { .. }
                | EntryData::Reply { .. } => None,
            })
            .context("the source compaction is missing")?;
        ensure!(
            source_covered == Some(source_prompt),
            "the source compaction covered {source_covered:?}, not its prompt {source_prompt}"
        );
        let forked = client
            .request(&viz_client::protocol::ForkThread {
                thread,
                title: Some("Forked compaction".into()),
            })
            .await?;
        let entries = all_entries(&client, forked.thread).await?;
        let forked_prompt = entries
            .iter()
            .find_map(|entry| match &entry.data {
                EntryData::Prompt { prompt, .. } if prompt.text == "compact" => Some(entry.id),
                EntryData::Prompt { .. }
                | EntryData::Transcript(_)
                | EntryData::Run(_)
                | EntryData::Continued
                | EntryData::Resumed
                | EntryData::TaskResult { .. }
                | EntryData::Reply { .. } => None,
            })
            .context("the forked compaction prompt is missing")?;
        let covered = entries
            .iter()
            .find_map(|entry| match &entry.data {
                EntryData::Transcript(TranscriptEntry {
                    body: Body::Compaction(compaction),
                    ..
                }) => Some(compaction.covered_through),
                EntryData::Transcript(_)
                | EntryData::Prompt { .. }
                | EntryData::Run(_)
                | EntryData::Continued
                | EntryData::Resumed
                | EntryData::TaskResult { .. }
                | EntryData::Reply { .. } => None,
            })
            .context("the forked compaction is missing")?;
        ensure!(
            forked_prompt != source_prompt && covered == Some(forked_prompt),
            "the forked compaction covered {covered:?}, not forked prompt {forked_prompt} (source {source_prompt})"
        );
        anyhow::Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("forked compaction remap test timed out")?
}

/// Entry ids allocate in commit order: a turn's final output sorts before the
/// run-end entry it settles with.
#[tokio::test]
async fn final_output_entries_sort_before_their_run_end() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        let answer = complete(&client, thread, "ordered output").await?;
        ensure!(
            answer.ends_with("ordered output"),
            "unexpected answer: {answer:?}"
        );
        let entries = all_entries(&client, thread).await?;
        let end = entries
            .iter()
            .find_map(|entry| match &entry.data {
                EntryData::Run(_) => Some(entry.id),
                EntryData::Prompt { .. }
                | EntryData::Transcript(_)
                | EntryData::Continued
                | EntryData::Resumed
                | EntryData::TaskResult { .. }
                | EntryData::Reply { .. } => None,
            })
            .context("the completed turn has no run-end entry")?;
        let output = entries
            .iter()
            .find_map(|entry| match &entry.data {
                EntryData::Transcript(TranscriptEntry {
                    body: Body::Text(segment),
                    ..
                }) if segment.text == answer => Some(entry.id),
                EntryData::Transcript(_)
                | EntryData::Prompt { .. }
                | EntryData::Run(_)
                | EntryData::Continued
                | EntryData::Resumed
                | EntryData::TaskResult { .. }
                | EntryData::Reply { .. } => None,
            })
            .context("the completed turn has no answer entry")?;
        ensure!(
            output < end,
            "final output {output} sorted after its run end {end}"
        );
        anyhow::Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("run-end entry ordering test timed out")?
}

/// Forking a thread remaps the covered entry inside a spilled compaction's
/// full payload blob, not only its inline projection.
#[tokio::test]
async fn forked_spilled_compaction_remaps_its_full_payload() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        for text in ["alpha", "beta", "compact-large"] {
            let answer = complete(&client, thread, text).await?;
            ensure!(
                answer.ends_with(text),
                "unexpected answer for {text}: {answer:?}"
            );
        }
        let entries = all_entries(&client, thread).await?;
        let source_prompt = entries
            .iter()
            .find_map(|entry| match &entry.data {
                EntryData::Prompt { prompt, .. } if prompt.text == "compact-large" => {
                    Some(entry.id)
                }
                EntryData::Prompt { .. }
                | EntryData::Transcript(_)
                | EntryData::Run(_)
                | EntryData::Continued
                | EntryData::Resumed
                | EntryData::TaskResult { .. }
                | EntryData::Reply { .. } => None,
            })
            .context("no source compact-large prompt")?;
        let source_compaction = entries
            .iter()
            .find(|entry| {
                matches!(
                    &entry.data,
                    EntryData::Transcript(TranscriptEntry {
                        body: Body::Compaction(_),
                        ..
                    })
                )
            })
            .context("no source compaction entry")?;
        ensure!(
            source_compaction.full.is_some(),
            "the large compaction did not spill its payload"
        );
        let source_full = client
            .request(&viz_client::protocol::ReadEntry {
                thread,
                entry: source_compaction.id,
                max_bytes: 1_000_000,
            })
            .await?;
        let EntryData::Transcript(TranscriptEntry {
            body: Body::Compaction(compaction),
            ..
        }) = source_full.data
        else {
            bail!(
                "the source full payload is not a compaction: {:?}",
                source_full.data
            );
        };
        ensure!(
            compaction.summary.len() == 70_000 && compaction.covered_through == Some(source_prompt),
            "the source spilled compaction lost its summary or cutoff: len={} covered={:?}",
            compaction.summary.len(),
            compaction.covered_through
        );

        let forked = client
            .request(&viz_client::protocol::ForkThread {
                thread,
                title: Some("Forked large compaction".into()),
            })
            .await?;
        let entries = all_entries(&client, forked.thread).await?;
        let forked_prompt = entries
            .iter()
            .find_map(|entry| match &entry.data {
                EntryData::Prompt { prompt, .. } if prompt.text == "compact-large" => {
                    Some(entry.id)
                }
                EntryData::Prompt { .. }
                | EntryData::Transcript(_)
                | EntryData::Run(_)
                | EntryData::Continued
                | EntryData::Resumed
                | EntryData::TaskResult { .. }
                | EntryData::Reply { .. } => None,
            })
            .context("no forked compact-large prompt")?;
        let forked_compaction = entries
            .iter()
            .find(|entry| {
                matches!(
                    &entry.data,
                    EntryData::Transcript(TranscriptEntry {
                        body: Body::Compaction(_),
                        ..
                    })
                )
            })
            .context("no forked compaction entry")?;
        ensure!(
            forked_prompt != source_prompt && forked_compaction.full.is_some(),
            "the forked compaction did not get fresh spilled storage"
        );
        let forked_full = client
            .request(&viz_client::protocol::ReadEntry {
                thread: forked.thread,
                entry: forked_compaction.id,
                max_bytes: 1_000_000,
            })
            .await?;
        let EntryData::Transcript(TranscriptEntry {
            body: Body::Compaction(compaction),
            ..
        }) = forked_full.data
        else {
            bail!(
                "the forked full payload is not a compaction: {:?}",
                forked_full.data
            );
        };
        ensure!(
            compaction.summary.len() == 70_000 && compaction.covered_through == Some(forked_prompt),
            "the forked spilled compaction covered {:?}, not forked prompt {forked_prompt}",
            compaction.covered_through
        );
        anyhow::Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("forked spilled compaction test timed out")?
}
