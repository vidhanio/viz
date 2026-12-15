//! MCP tools, segment bindings, subagents, remote delegation, lost-launch-reply
//! cancellation, and delivery fencing.

#![expect(
    clippy::too_many_lines,
    reason = "each test is one end-to-end workflow whose steps read in order; \
              splitting a scenario across helpers hides the sequence it proves"
)]

use crate::support::*;

/// A harness learns its thread from its system prompt and gets its viz tools
/// as an MCP server, not through its environment, over ACP when it can and
/// otherwise as a subprocess. Delegating twice through those tools with one
/// key makes one task, whose result the parent reads by waiting; nothing is
/// pushed into the parent's conversation.
#[tokio::test]
async fn delegation_through_the_tools_is_read_not_pushed() -> Result<()> {
    for transport in ["stdio", "acp"] {
        let secrets = tempfile::tempdir()?;
        let harness = env_secret_file(secrets.path(), "ECHO_ACP_MCP", transport)?;
        delegate_through_the_tools(&Daemon::configured("local", "", &harness)?)
            .await
            .with_context(|| format!("with the tools over {transport}"))?;
    }
    Ok(())
}

/// A session's segment binding lapses with the server that minted it: after
/// a restart `viz mcp` refuses it, and the thread's reopened session is
/// declared a fresh binding whose tools answer.
#[tokio::test]
async fn a_binding_lapses_with_its_server() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        let minted = complete(&client, thread, "binding").await?;
        let minted = minted.strip_prefix("echo: ").unwrap_or(&minted).to_owned();
        drop(client);
        stop(&mut server).await?;
        server = daemon.spawn()?;

        let client = connect(&mut server, &endpoint).await?;
        // The echo harness cannot load its old session, so the reopened one's
        // first prompt carries the thread's history.
        complete(&client, thread, "reopen").await?;
        let fresh = complete(&client, thread, "binding").await?;
        let fresh = fresh.strip_prefix("echo: ").unwrap_or(&fresh).to_owned();
        ensure!(fresh != minted, "the restarted server reused the binding");
        let (status, _, refusal) = daemon.mcp(&minted).await?;
        ensure!(
            !status.success() && refusal.contains("invalid segment binding"),
            "viz mcp accepted a binding from before the restart: {status} {refusal}"
        );
        let (status, reply, report) = daemon.mcp(&fresh).await?;
        let reply: serde_json::Value = serde_json::from_str(&reply).with_context(|| {
            format!("viz mcp did not answer the fresh binding: {status} {report}")
        })?;
        ensure!(
            reply["result"]["isError"] == false,
            "the fresh binding's tools failed: {reply}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("binding rotation test timed out")?
}

/// A segment's tools lapse as soon as its segment closes: switching harnesses
/// opens a new segment with a new binding, `viz mcp` refuses the old segment's
/// binding straight away, and the new binding's tools answer.
#[tokio::test]
async fn a_segment_binding_lapses_when_its_segment_closes() -> Result<()> {
    let daemon = Daemon::with_other_harness()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        let answer = complete(&client, thread, "binding").await?;
        let first = answer
            .strip_prefix("echo: ")
            .with_context(|| format!("unexpected binding answer: {answer:?}"))?
            .to_owned();
        client
            .request(&ConfigureThread {
                thread,
                harness: Some("other".to_owned()),
                changes: Vec::new(),
            })
            .await?;
        // The new segment's first prompt carries its handoff seed; the next
        // one reaches the fixture's command untouched.
        complete(&client, thread, "hello").await?;
        let answer = complete(&client, thread, "binding").await?;
        let second = answer
            .strip_prefix("echo: ")
            .with_context(|| format!("unexpected binding answer: {answer:?}"))?
            .to_owned();
        ensure!(
            first != second
                && first.split_once(':').map(|(segment, _)| segment)
                    != second.split_once(':').map(|(segment, _)| segment),
            "a harness switch reused the segment binding {first}"
        );

        let (status, _, refusal) = daemon.mcp(&first).await?;
        ensure!(
            !status.success() && refusal.contains("revoked segment binding"),
            "viz mcp accepted the closed segment's binding: {status} {refusal}"
        );
        let (status, reply, report) = daemon.mcp(&second).await?;
        let reply: serde_json::Value = serde_json::from_str(&reply).with_context(|| {
            format!("viz mcp did not answer the new binding: {status} {report}")
        })?;
        ensure!(
            reply["result"]["isError"] == false,
            "the new binding's tools failed: {reply}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("segment binding rotation test timed out")?
}

/// An already-connected `viz mcp` relay loses its authority as soon as the
/// tool's turn ends or its segment closes: later mutating calls are refused
/// and commit nothing.
#[tokio::test]
async fn a_connected_mcp_relay_loses_authority_at_turn_end_and_segment_close() -> Result<()> {
    let daemon = Daemon::with_other_harness()?;
    daemon.declare(
        "[bots.keeper]\nname = \"Keeper\"\n\n[bots.keeper.dream]\nafter_idle = \"never\"\n",
    )?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let (_, home) = daemon
            .cli_json(&["bot", "home", "--json", "keeper"])
            .await?;
        let home: ThreadId = home["thread"].as_str().context("no home thread")?.parse()?;
        let answer = complete(&client, home, "binding").await?;
        let binding = answer
            .strip_prefix("echo: ")
            .with_context(|| format!("unexpected binding answer: {answer:?}"))?
            .to_owned();
        let release = daemon.root.path().join("relay-release");
        let run = send(&client, home, &format!("hold {}", release.display())).await?;
        wait_file(&release.with_extension("started")).await?;

        let soon = |millis: i64| -> String {
            (jiff::Timestamp::now() + jiff::SignedDuration::from_millis(millis)).to_string()
        };
        let mut relay = daemon.mcp_relay(&binding)?;
        let set = relay
            .tool(
                "remind",
                json!({ "at": soon(3_600_000), "text": "while running" }),
            )
            .await?;
        ensure!(
            set.get("error").is_none() && set["result"]["isError"] == false,
            "a mutating tool call during the turn failed: {set}"
        );
        fs::write(&release, "")?;
        wait_answer(&client, home, run).await?;

        let after_turn = relay
            .tool(
                "remind",
                json!({ "at": soon(3_600_000), "text": "after the turn" }),
            )
            .await?;
        ensure!(
            after_turn["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("acts for a turn")),
            "the relay still ran a mutating tool after the turn ended: {after_turn}"
        );

        client
            .request(&ConfigureThread {
                thread: home,
                harness: Some("other".to_owned()),
                changes: Vec::new(),
            })
            .await?;
        let after_close = relay
            .tool(
                "remind",
                json!({ "at": soon(3_600_000), "text": "after the switch" }),
            )
            .await?;
        ensure!(
            after_close["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("revoked segment binding")),
            "the relay still ran a mutating tool after its segment closed: {after_close}"
        );
        relay.finish().await?;
        let (_, listed) = daemon
            .cli_json(&["bot", "reminders", "--json", "keeper"])
            .await?;
        ensure!(
            listed
                .as_array()
                .is_some_and(|reminders| reminders.len() == 1),
            "a revoked mutating call committed a reminder: {listed}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("connected MCP relay revocation test timed out")?
}

/// A harness that cancels its wait on a subagent that keeps running gets the
/// wait back at once, as cancelled over ACP and unanswered over stdio, as
/// MCP has it. Its tools keep answering on the same connection, and its turn
/// finishes normally.
#[tokio::test]
async fn a_cancelled_wait_ends_at_once_and_leaves_the_tools_answering() -> Result<()> {
    for (transport, wait) in [("acp", "error -32800"), ("stdio", "unanswered")] {
        let secrets = tempfile::tempdir()?;
        let harness = env_secret_file(secrets.path(), "ECHO_ACP_MCP", transport)?;
        cancel_a_wait(&Daemon::configured("local", "", &harness)?, wait)
            .await
            .with_context(|| format!("with the tools over {transport}"))?;
    }
    Ok(())
}

/// A delegating parent that lost a delivery's reply cancels its key on the
/// child's environment: a delivery that has not arrived is fenced and
/// refused whenever it does, and one accepted first is returned, with the
/// run it queued stopped.
#[tokio::test]
async fn a_cancelled_delivery_is_never_accepted() -> Result<()> {
    use viz_client::protocol::{CancelDelivery, DeliveryCancelled};

    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;

    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let parent = client.request(&LaunchThread::default()).await?.thread;
        let delivery = |child, text: &str, key: &IdempotencyKey| LaunchThread {
            identity: LaunchIdentity::Preallocated {
                child,
                parent,
                request_id: key.clone(),
            },
            prompt: Some(Prompt::new(text)),
            ..LaunchThread::default()
        };

        let child = ThreadId::new();
        let key = IdempotencyKey::generate();
        let cancel = CancelDelivery {
            thread: child,
            request_id: key.clone(),
        };
        ensure!(client.request(&cancel).await? == DeliveryCancelled::Fenced);
        ensure!(
            client
                .request(&delivery(child, "late", &key))
                .await
                .is_err(),
            "a fenced delivery was accepted"
        );
        ensure!(client.request(&cancel).await? == DeliveryCancelled::Fenced);

        let release = daemon.root.path().join("release");
        let started = daemon.root.path().join("release.started");
        let child = ThreadId::new();
        let key = IdempotencyKey::generate();
        let launched = client
            .request(&delivery(
                child,
                &format!("hold {}", release.display()),
                &key,
            ))
            .await?;
        while !started.exists() {
            time::sleep(Duration::from_millis(10)).await;
        }
        let cancel = CancelDelivery {
            thread: child,
            request_id: key,
        };
        ensure!(client.request(&cancel).await? == DeliveryCancelled::Accepted { launched });
        fs::write(&release, "")?;
        let run = launched.run.context("the delivery queued no run")?;
        let outcome = client
            .request(&WaitThread {
                until: WaitUntil::Done,
                thread: child,
                run: Some(run),
                timeout_ms: Some(10_000),
            })
            .await?;
        ensure!(
            outcome.run.map(|run| run.state) == Some(RunState::Cancelled),
            "the accepted delivery's run was not stopped"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("delivery fence test timed out")?
}

/// A peer's children are followed together, holding none of the requests
/// the peer takes at once: more children than that all launch and run side
/// by side, and each one's end is seen promptly.
#[tokio::test]
async fn many_remote_children_are_followed_without_holding_the_peer() -> Result<()> {
    /// More than the origin sends a peer at once.
    const CHILDREN: usize = 30;
    /// Well under the 25 seconds a child holding a request would block the
    /// rest for.
    const PROMPTLY: Duration = Duration::from_secs(15);
    let origin = Daemon::new()?;
    let peer = Daemon::named("peer")?;
    origin.link_peer("peer", peer.socket.as_path())?;
    let mut owner = peer.spawn()?;
    let mut server = origin.spawn()?;
    let result = time::timeout(Duration::from_secs(120), async {
        drop(connect(&mut owner, &peer.endpoint()).await?);
        let client = connect(&mut server, &origin.endpoint()).await?;
        let parent = client.request(&LaunchThread::default()).await?.thread;
        let mut children = Vec::new();
        for index in 0..CHILDREN {
            let release = origin.root.path().join(format!("release-{index}"));
            let arguments = json!({
                "text": format!("hold {}", release.display()),
                "title": format!("Child {index}"),
                "environment": "peer",
                "request_id": format!("child-{index}"),
            });
            let spawned = tool(&client, parent, "agent_spawn", arguments).await?;
            let id: ThreadId = spawned["id"].as_str().context("no child id")?.parse()?;
            children.push((id, release));
        }

        time::timeout(PROMPTLY, async {
            for (_, release) in &children {
                wait_file(&release.with_extension("started")).await?;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("children waited on each other to launch")??;

        for (_, release) in &children {
            fs::write(release, "")?;
        }
        time::timeout(PROMPTLY, async {
            for (id, release) in &children {
                let ended = wait_task(&client, parent, *id).await?;
                let expected = format!("echo: hold {}", release.display());
                ensure!(
                    ended["status"] == "completed" && ended["result"] == expected.as_str(),
                    "{ended}"
                );
            }
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("children's ends were seen late")??;
        Ok::<_, anyhow::Error>(())
    })
    .await;
    stop(&mut server).await?;
    stop(&mut owner).await?;
    result.context("many remote children test timed out")?
}

/// The child ID returned while the peer host is unreachable is the ID the
/// peer eventually stores. A follow-up reuses it while the earlier run remains
/// readable.
#[tokio::test]
async fn a_pending_remote_child_keeps_one_thread_id() -> Result<()> {
    let origin = Daemon::new()?;
    let peer = Daemon::named("peer")?;
    origin.link_peer("peer", peer.socket.as_path())?;
    let mut server = origin.spawn()?;
    time::timeout(Duration::from_secs(70), async {
        let client = connect(&mut server, &origin.endpoint()).await?;
        let parent = client.request(&LaunchThread::default()).await?.thread;
        let first = json!({
            "text": "first delivery",
            "title": "Remote child",
            "environment": "peer",
            "request_id": "first-delivery",
        });
        let pending = tool(&client, parent, "agent_spawn", first.clone()).await?;
        ensure!(
            pending["started"] == false && pending["status"] == "queued",
            "{pending}"
        );
        let again = tool(&client, parent, "agent_spawn", first).await?;
        ensure!(
            again["id"] == pending["id"],
            "a key delegated twice: {again}"
        );

        let mut owner = peer.spawn()?;
        let peer_client = connect(&mut owner, &peer.endpoint()).await?;
        let id: ThreadId = pending["id"].as_str().context("no child id")?.parse()?;
        let landed = wait_task(&client, parent, id).await?;
        ensure!(
            landed["status"] == "completed" && landed["result"] == "echo: first delivery",
            "the remote child did not complete: {landed}"
        );
        let run: RunId = landed["run"].as_str().context("no run id")?.parse()?;
        let threads = peer_client.request(&ListThreads::default()).await?.threads;
        ensure!(threads.iter().any(|child| {
            child.id == id
                && child.parent == Some(parent)
                && child.parent_environment.as_deref() == Some("smoke")
        }));

        let delivered = DeliveredChild {
            parent,
            id,
            first_run: run,
        };
        verify_remote_follow_ups(&client, &peer_client, delivered).await?;
        stop(&mut owner).await?;
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("remote delegation test timed out")??;
    stop(&mut server).await
}

/// The owner commits the launch but the bridge drops the reply. Cancellation
/// must remain pending until it has reached the already-running child.
#[tokio::test]
async fn cancelling_after_a_lost_launch_reply_stops_the_remote_child() -> Result<()> {
    let origin = Daemon::new()?;
    let peer = Daemon::named("peer")?;
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/drop_launch_reply.py");
    let dropped = origin.root.path().join("dropped");
    let bridge = origin.root.path().join("bridge.sock");
    let release = peer.root.path().join("release");
    let started = peer.root.path().join("release.started");
    origin.link_peer("peer", &bridge)?;
    let mut owner = peer.spawn()?;
    let mut proxy = Command::new("python3")
        .arg(fixture)
        .arg(&bridge)
        .arg(peer.socket.as_path())
        .env("VIZ_TEST_DROPPED", &dropped)
        .kill_on_drop(true)
        .spawn()?;
    let mut server = origin.spawn()?;
    time::timeout(Duration::from_secs(45), async {
        let peer_client = connect(&mut owner, &peer.endpoint()).await?;
        let client = connect(&mut server, &origin.endpoint()).await?;
        let parent = client.request(&LaunchThread::default()).await?.thread;
        let text = format!("hold {}", release.display());
        let child = tool(
            &client,
            parent,
            "agent_spawn",
            json!({ "text": text, "environment": "peer" }),
        )
        .await?;
        ensure!(
            child["started"] == false && child["status"] == "queued",
            "{child}"
        );
        let child: ThreadId = child["id"].as_str().context("no child id")?.parse()?;
        ensure!(fs::read_to_string(&dropped)? == child.to_string());
        while !started.exists() {
            time::sleep(Duration::from_millis(10)).await;
        }
        tool(&client, parent, "agent_cancel", json!({ "thread": child })).await?;
        // Leave the link down past one retry. The origin cannot settle yet.
        time::sleep(Duration::from_millis(1_200)).await;
        let pending = tool(&client, parent, "agent_show", json!({ "thread": child })).await?;
        ensure!(pending["status"] == "queued", "{pending}");
        ensure!(proxy.wait().await?.success());
        std::os::unix::fs::symlink(peer.socket.as_path(), &bridge)?;
        loop {
            let state = tool(&client, parent, "agent_show", json!({ "thread": child })).await?;
            if state["started"] == true {
                break;
            }
            time::sleep(Duration::from_millis(20)).await;
        }
        fs::write(&release, "")?;
        let cancelled = wait_task(&client, parent, child).await?;
        ensure!(cancelled["status"] == "cancelled", "{cancelled}");
        let cancelled_run: RunId = cancelled["run"]
            .as_str()
            .context("the cancelled task has no run")?
            .parse()?;
        let run = peer_client
            .request(&WaitThread {
                until: WaitUntil::Done,
                thread: child,
                run: Some(cancelled_run),
                timeout_ms: Some(1_000),
            })
            .await?;
        ensure!(run.run.is_some_and(|run| run.state == RunState::Cancelled));
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("lost launch reply test timed out")??;
    stop(&mut server).await?;
    stop(&mut owner).await
}

/// A child's question ends the parent's wait, and the parent answers it
/// through its task. Another thread can neither see that task nor answer it.
#[tokio::test]
async fn a_subagent_question_is_seen_and_answered_from_the_parent() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let parent = client.request(&LaunchThread::default()).await?.thread;
        let stranger = client.request(&LaunchThread::default()).await?.thread;
        let task = spawn_task(&client, parent, "ask").await?;
        let asked = wait_end(&client, parent, task).await?;
        let question = &asked["end"]["question"];
        ensure!(question.to_string().contains("Which color?"), "{asked}");
        let answer = json!({
            "thread": task,
            "request": question["id"],
            "answer": { "accept": { "fields": { "color": { "text": "teal" } } } },
        });
        for (name, arguments) in [
            ("agent_show", json!({ "thread": task })),
            ("agent_answer", answer.clone()),
            ("agent_send", json!({ "thread": task, "text": "not yours" })),
        ] {
            let refused = tool(&client, stranger, name, arguments).await;
            ensure!(
                refused.is_err(),
                "a thread that did not delegate the task reached it with {name}"
            );
        }
        tool(&client, parent, "agent_answer", answer).await?;
        let result = wait_task(&client, parent, task).await?;
        ensure!(
            result["result"] == "echo: color teal",
            "the child did not get the answer: {result}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("question test timed out")?
}

/// Cancelling a running subagent stops its child.
#[tokio::test]
async fn cancelling_a_subagent_stops_its_child() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let parent = client.request(&LaunchThread::default()).await?.thread;
        let release = daemon.root.path().join("release");
        let started = daemon.root.path().join("release.started");
        let task = spawn_task(&client, parent, &format!("hold {}", release.display())).await?;
        while !started.exists() {
            time::sleep(Duration::from_millis(10)).await;
        }
        tool(&client, parent, "agent_cancel", json!({ "thread": task })).await?;
        fs::write(&release, "")?;
        let outcome = wait_task(&client, parent, task).await?;
        ensure!(
            outcome["status"] == "cancelled",
            "task did not cancel: {outcome}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("cancel test timed out")?
}

/// Stopping everything on the parent reaches its running subagent: its child
/// is stopped while its turn still holds, not after it ends.
#[tokio::test]
async fn stopping_a_parent_stops_its_subagent() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let parent = client.request(&LaunchThread::default()).await?.thread;
        let release = daemon.root.path().join("release");
        let started = daemon.root.path().join("release.started");
        let child = spawn_task(&client, parent, &format!("hold {}", release.display())).await?;
        while !started.exists() {
            time::sleep(Duration::from_millis(10)).await;
        }
        client
            .request(&StopThread {
                thread: parent,
                scope: StopScope::All,
            })
            .await?;
        // The hold is never released before the child's turn ends, so only a
        // stop can end it.
        let waited = client
            .request(&WaitThread {
                until: WaitUntil::Done,
                thread: child,
                run: None,
                timeout_ms: Some(10_000),
            })
            .await?;
        fs::write(&release, "")?;
        ensure!(
            waited.end == WaitEnd::Done
                && waited
                    .run
                    .as_ref()
                    .is_some_and(|run| run.state.status() == RunStatus::Cancelled),
            "the child kept running after its parent stopped: {waited:?}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("parent stop test timed out")?
}

/// Input sent to a busy subagent steers its turn, and the task follows the
/// work into that input's run: it is not reported cancelled, and waiting
/// returns the steering input's answer.
#[tokio::test]
async fn a_steered_subagent_task_follows_the_steering_input() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let parent = client.request(&LaunchThread::default()).await?.thread;
        let release = daemon.root.path().join("release");
        let started = daemon.root.path().join("release.started");
        let task = spawn_task(&client, parent, &format!("hold {}", release.display())).await?;
        while !started.exists() {
            time::sleep(Duration::from_millis(10)).await;
        }
        daemon
            .cli(&["thread", "send", &task.to_string(), "follow up"])
            .await?;
        fs::write(&release, "")?;
        let waited = wait_task(&client, parent, task).await?;
        ensure!(
            waited["status"] == "completed" && waited["result"] == "echo: follow up",
            "the task did not follow the steering input: {waited}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("steered subagent test timed out")?
}

/// A task kept pending while its environment is down keeps how its child is
/// placed across a restart: an `existing` placement never registers the
/// directory it names, and a `register` placement does.
#[tokio::test]
async fn a_pending_remote_spawn_keeps_its_placement_across_a_restart() -> Result<()> {
    let origin = Daemon::new()?;
    let peer = Daemon::named("peer")?;
    origin.link_peer("peer", peer.socket.as_path())?;
    let existing = peer.root.path().join("existing-only");
    let registered = peer.root.path().join("registered-by-spawn");
    fs::create_dir_all(&existing)?;
    fs::create_dir_all(&registered)?;
    let existing = fs::canonicalize(&existing)?.to_string_lossy().into_owned();
    let registered = fs::canonicalize(&registered)?
        .to_string_lossy()
        .into_owned();
    let mut server = origin.spawn()?;
    let mut owner = None;
    let result = time::timeout(Duration::from_secs(90), async {
        let endpoint = origin.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let parent = client.request(&LaunchThread::default()).await?.thread;
        let mut tasks = Vec::new();
        for (text, placement) in [
            ("into an existing project", json!({ "existing": existing })),
            (
                "into a registered project",
                json!({ "register": registered }),
            ),
        ] {
            let arguments = json!({
                "text": text,
                "title": text,
                "environment": "peer",
                "placement": placement,
            });
            let pending = tool(&client, parent, "agent_spawn", arguments).await?;
            ensure!(pending["status"] == "queued", "{pending}");
            let id: ThreadId = pending["id"].as_str().context("no child id")?.parse()?;
            tasks.push(id);
        }

        stop(&mut server).await?;
        server = origin.spawn()?;
        let client = connect(&mut server, &endpoint).await?;
        // The parent's next session is seeded with its history once.
        complete(&client, parent, "after the restart").await?;
        let peer_server = owner.insert(peer.spawn()?);
        let peer_client = connect(peer_server, &peer.endpoint()).await?;

        let refused = wait_task(&client, parent, tasks[0]).await?;
        ensure!(
            refused["status"] == "failed",
            "an existing placement launched into an unregistered directory: {refused}"
        );
        let landed = wait_task(&client, parent, tasks[1]).await?;
        ensure!(
            landed["status"] == "completed"
                && landed["result"] == "echo: into a registered project",
            "a register placement did not launch: {landed}"
        );
        let projects = peer_client.request(&ListProjects {}).await?.projects;
        ensure!(
            projects.len() == 1 && projects[0].path == registered,
            "the peer registered other than the register placement: {projects:?}"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await;
    if let Some(owner) = &mut owner {
        stop(owner).await?;
    }
    stop(&mut server).await?;
    result.context("delegated placement test timed out")?
}
