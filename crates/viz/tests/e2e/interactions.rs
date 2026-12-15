//! Permissions, questions, elicitations, oversized forms, concurrent answers,
//! and rolled-back answers.

#![expect(
    clippy::too_many_lines,
    reason = "each test is one end-to-end workflow whose steps read in order; \
              splitting a scenario across helpers hides the sequence it proves"
)]

use crate::support::*;

#[tokio::test]
async fn prompt_history_and_approval() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;

    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let mut client = loop {
            if let Ok(client) = TestClient::connect(&endpoint, None).await {
                break client;
            }
            if let Some(status) = server.try_wait()? {
                bail!("viz server exited before accepting connections: {status}");
            }
            time::sleep(Duration::from_millis(25)).await;
        };
        client.watch_workspace().await?;
        let launched = client.request(&LaunchThread::default()).await?;
        ensure!(
            matches!(
                client.watch_thread(launched.thread).await?,
                Some(Change::ThreadSnapshot { thread, .. }) if thread == launched.thread
            ),
            "thread watch did not return the selected thread's baseline"
        );
        let other = client.request(&LaunchThread::default()).await?;
        for thread in [other.thread, launched.thread] {
            ensure!(
                matches!(
                    client.watch_thread(thread).await?,
                    Some(Change::ThreadSnapshot { thread: watched, .. }) if watched == thread
                ),
                "replacement watch did not return the requested baseline"
            );
        }
        let client = restore_prompt(client, endpoint, launched.thread).await?;
        permissions_auto_approve(&client, launched.thread).await?;
        transfer_attachment(&client, launched.thread).await?;
        pills_reach_the_harness_by_name(&client, launched.thread).await?;
        authentication_failure_is_recorded(&client, launched.thread).await
    })
    .await;
    stop(&mut server).await?;
    result.context("ACP smoke test timed out")?
}

#[tokio::test]
async fn a_rolled_back_answer_leaves_the_harness_question_answerable() -> Result<()> {
    use viz_client::protocol::{WatchWorkspace, WorkspaceChange};

    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(15), async {
        let endpoint = daemon.endpoint();
        let mut client = connect(&mut server, &endpoint).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        client.watch_thread(thread).await?;
        let release = daemon.root.path().join("answered");
        let run = send(&client, thread, &format!("ask-hold {}", release.display())).await?;
        let state = wait_pending_state(&mut client, thread).await?;
        let request = state.requests[0].id;
        let directory = WatchWorkspace {
            stream: WatchGeneration(42),
            next: false,
        };
        let state = client.request(&directory).await?.state;
        ensure!(state.iter().any(|change| matches!(
            change,
            WorkspaceChange::ThreadUpsert { thread: summary }
                if summary.id == thread && summary.awaiting_question
        )));

        {
            use sqlx::Connection as _;
            let url = format!("sqlite://{}", daemon.database.display());
            let mut db = sqlx::SqliteConnection::connect(&url).await?;
            // Saving the answer succeeds, but its trigger also writes a row
            // whose deferred foreign key fails only at COMMIT, after the
            // whole write ran and projected. The commit rolls back, and its
            // effect must not have run.
            sqlx::raw_sql(
                "CREATE TABLE answer_test_parent (id INTEGER PRIMARY KEY);
                 CREATE TABLE answer_test_child (
                     parent INTEGER REFERENCES answer_test_parent (id)
                         DEFERRABLE INITIALLY DEFERRED
                 );
                 CREATE TRIGGER fail_answer_commit AFTER UPDATE OF state_kind ON run_requests
                 WHEN OLD.state_kind = 'pending' AND NEW.state_kind = 'answered'
                 BEGIN INSERT INTO answer_test_child VALUES (1); END;",
            )
            .execute(&mut db)
            .await?;
        }
        let answer = |color: &str| AnswerRequest {
            thread,
            request,
            answer: RequestAnswer::Accept {
                fields: BTreeMap::from([("color".into(), FormValue::Text(color.into()))]),
            },
            on_behalf_of: None,
        };
        let rejected = client.request(&answer("red")).await;
        ensure!(
            matches!(
                &rejected,
                Err(Error::Rpc {
                    code: ErrorCode::INTERNAL,
                    message,
                    ..
                }) if message.contains("FOREIGN KEY")
            ),
            "expected the failed commit to roll the answer back, got {rejected:?}"
        );
        {
            use sqlx::Connection as _;
            let url = format!("sqlite://{}", daemon.database.display());
            let mut db = sqlx::SqliteConnection::connect(&url).await?;
            sqlx::raw_sql("DROP TRIGGER fail_answer_commit")
                .execute(&mut db)
                .await?;
        }
        client.request(&answer("blue")).await?;
        loop {
            let notification = client.connection.notifications.recv().await.context("directory watch closed")?;
            if let viz_client::protocol::Notification::WorkspaceDelta(delta) = notification
                && delta.stream == directory.stream && delta.change.iter().any(|change| matches!(
                    change, WorkspaceChange::ThreadUpsert { thread: summary }
                        if summary.id == thread && summary.status == ThreadStatus::Working && !summary.awaiting_question
                )) {break;}
        }
        fs::write(release, "")?;
        ensure!(
            wait_answer(&client, thread, run).await? == "echo: color blue",
            "the harness should receive only the committed answer"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("answer rollback test timed out")?
}

#[tokio::test]
async fn an_answer_commits_while_the_harness_is_busy() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(15), async {
        let endpoint = daemon.endpoint();
        let mut client = connect(&mut server, &endpoint).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        client.watch_thread(thread).await?;
        let ready = daemon.root.path().join("ready-to-read");
        let run = send(&client, thread, &format!("ask-busy {}", ready.display())).await?;
        let state = wait_pending_state(&mut client, thread).await?;
        let answered = client
            .request(&AnswerRequest {
                thread,
                request: state.requests[0].id,
                answer: RequestAnswer::Accept {
                    fields: BTreeMap::from([("color".into(), FormValue::Text("teal".into()))]),
                },
                on_behalf_of: None,
            })
            .await?;
        ensure!(matches!(
            answered.state,
            viz_client::protocol::RequestState::Answered { .. }
        ));
        fs::write(ready, "")?;
        ensure!(wait_answer(&client, thread, run).await? == "echo: color teal");
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("busy harness answer test timed out")?
}

/// A form larger than a state page stays discoverable, is read in full on
/// demand over the content plane, and can still be answered.
#[tokio::test]
async fn an_oversized_pending_form_is_reachable_and_answerable() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let mut client = connect(&mut server, &endpoint).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        let Some(Change::ThreadSnapshot { .. }) = client.watch_thread(thread).await? else {
            bail!("thread watch did not return a snapshot");
        };
        let run = send(&client, thread, "big-form").await?;
        let state = wait_pending_state(&mut client, thread).await?;
        ensure!(
            state.requests.len() == 1,
            "the pending form was not found in thread state"
        );
        ensure!(
            encode(&state)?.len() <= limits::PAGE_WIRE_BYTES,
            "the bounded state notification exceeded one page"
        );
        let request = state.requests[0].clone();
        ensure!(
            matches!(request.body, RequestBodyView::Deferred { .. }),
            "the oversized form was not deferred"
        );
        ensure!(
            state.requests_next.is_none(),
            "one pending form should not need another page"
        );

        let page = client
            .request(&ListRequests {
                thread,
                after: None,
                limit: Some(10),
            })
            .await?;
        ensure!(
            page.requests.len() == 1
                && page.requests[0].id == request.id
                && matches!(page.requests[0].body, RequestBodyView::Deferred { .. }),
            "the pending form was not listed as a projection"
        );

        let requests = client.requests();
        let body = viz_client::content::request_body(&requests, thread, request.id).await?;
        ensure!(
            encode(&body)?.len() > limits::MAX_MESSAGE_BYTES,
            "the fixture form fits a control frame and does not test the boundary"
        );
        let RequestBody::Question { fields, .. } = &body else {
            bail!("expected a form question");
        };
        ensure!(
            fields
                .iter()
                .find(|field| field.name == "answer")
                .and_then(|field| field.description.as_deref())
                .is_some_and(|description| description.len() > 1_000_000),
            "the content-plane read lost the original fields"
        );

        let mut hydrated = state.clone();
        client.hydrate_thread_state(thread, &mut hydrated).await?;
        ensure!(
            hydrated.requests.len() == 1
                && matches!(hydrated.requests[0].body, RequestBodyView::Deferred { .. }),
            "watch hydration fetched the full form instead of leaving it bounded"
        );

        let answered = client
            .request(&AnswerRequest {
                thread,
                request: request.id,
                answer: RequestAnswer::Accept {
                    fields: BTreeMap::from([("answer".into(), FormValue::Text("ok".into()))]),
                },
                on_behalf_of: None,
            })
            .await?;
        ensure!(
            answered.thread == thread
                && answered.request == request.id
                && answered.run == run
                && matches!(
                    answered.state,
                    viz_client::protocol::RequestState::Answered { .. }
                ),
            "the pending form answer was not acknowledged minimally"
        );
        ensure!(
            wait_answer(&client, thread, run).await? == "echo: big-form ok",
            "the harness did not receive the answer"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("oversized form test timed out")?
}

/// Pending questions beyond the bounded thread-state page remain reachable by
/// following the cursor, and the state notification stays within one page.
const PAGE_QUESTIONS: usize = 24;

async fn wait_questions(
    client: &TestClient,
    thread: ThreadId,
) -> Result<Vec<viz_client::protocol::RunRequest>> {
    let deadline = time::Instant::now() + Duration::from_secs(20);
    loop {
        let page = client
            .request(&ListRequests {
                thread,
                after: None,
                limit: Some(u16::try_from(PAGE_QUESTIONS)?),
            })
            .await?;
        if page.requests.len() == PAGE_QUESTIONS {
            return Ok(page.requests);
        }
        ensure!(
            time::Instant::now() < deadline,
            "only {} of {PAGE_QUESTIONS} questions arrived",
            page.requests.len()
        );
        time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn pending_questions_beyond_the_state_page_are_reachable_by_cursor() -> Result<()> {
    use viz_client::protocol::{RequestState, RunRequest};

    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(60), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        let _run = send(&client, thread, "ask-pages").await?;
        let all: Vec<RunRequest> = wait_questions(&client, thread).await?;
        let state = client.request(&ReadThreadState { thread }).await?.state;
        ensure!(
            !state.requests.is_empty() && state.requests.len() < PAGE_QUESTIONS,
            "the state page carried {} of {PAGE_QUESTIONS} questions",
            state.requests.len()
        );
        let next = state
            .requests_next
            .context("a bounded state page lost its continuation cursor")?;
        ensure!(
            encode(&state)?.len() <= limits::PAGE_WIRE_BYTES,
            "the bounded thread state exceeded one page"
        );
        let mut seen: std::collections::BTreeSet<_> =
            state.requests.iter().map(|request| request.id).collect();
        let mut after = Some(next);
        while let Some(cursor) = after {
            let page = client
                .request(&ListRequests {
                    thread,
                    after: Some(cursor),
                    limit: Some(4),
                })
                .await?;
            ensure!(
                !page.requests.is_empty(),
                "a continuation cursor returned an empty page"
            );
            seen.extend(page.requests.iter().map(|request| request.id));
            after = page.next;
        }
        ensure!(
            seen.len() == PAGE_QUESTIONS,
            "the state page and its cursor reached {} of {PAGE_QUESTIONS} questions",
            seen.len()
        );
        ensure!(
            all.iter()
                .all(|request| request.state == RequestState::Pending),
            "a pending question was not pending"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("question page cursor test timed out")?
}

/// A request-page read finds the deleted thread without ending the watch
/// session.
#[tokio::test]
async fn a_thread_deleted_during_live_state_hydration_is_survivable() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(60), async {
        let writer = connect(&mut server, &daemon.endpoint()).await?;
        let thread = writer.request(&LaunchThread::default()).await?.thread;
        let mut viewer = connect(&mut server, &daemon.endpoint()).await?;
        let Some(Change::ThreadSnapshot { .. }) = viewer.watch_thread(thread).await? else {
            bail!("missing thread baseline before the race");
        };
        send(&writer, thread, "big-form").await?;
        let mut state = writer.request(&ReadThreadState { thread }).await?.state;
        for _ in 0..300 {
            if !state.requests.is_empty() {
                break;
            }
            time::sleep(Duration::from_millis(10)).await;
            state = writer.request(&ReadThreadState { thread }).await?.state;
        }
        ensure!(!state.requests.is_empty(), "the pending form never arrived");

        let mut pending = 0_u32;
        while let Ok(Some(_)) = time::timeout(Duration::from_millis(250), viewer.recv()).await {
            pending += 1;
        }
        ensure!(pending > 0, "the pending form produced no notification");
        writer
            .request(&DeleteThread {
                thread,
                remove_worktree: false,
            })
            .await?;

        let missing = writer
            .request(&ListRequests {
                thread,
                after: None,
                limit: Some(1),
            })
            .await;
        ensure!(
            matches!(
                missing,
                Err(Error::Rpc {
                    code: ErrorCode::NOT_FOUND,
                    ..
                })
            ),
            "ListRequests on a deleted thread returned {missing:?}"
        );

        let listed = viewer.request(&ListThreads::default()).await?;
        ensure!(
            listed.threads.iter().all(|summary| summary.id != thread),
            "the deleted thread was still listed"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("deletion race test timed out")?
}

#[tokio::test]
async fn url_elicitation_accept_decline_and_complete_withdrawal() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;

        // 1. Accept URL elicitation.
        let launched = client
            .request(&LaunchThread {
                prompt: Some(Prompt::new("url-elicit")),
                ..LaunchThread::default()
            })
            .await?;
        let thread = launched.thread;
        let request = wait_pending_request(&client, thread).await?;
        let RequestBodyView::Inline(RequestBody::Url {
            message,
            url,
            elicitation_id,
        }) = &request.body
        else {
            bail!("expected inline RequestBody::Url, got {:?}", request.body);
        };
        ensure!(
            message == "Complete sign-in in your browser"
                && url == "https://example.com/auth"
                && elicitation_id == "elic-url-1"
        );
        client
            .request(&AnswerRequest {
                thread,
                request: request.id,
                answer: RequestAnswer::Accept {
                    fields: BTreeMap::new(),
                },
                on_behalf_of: None,
            })
            .await?;
        let run = launched.run.context("expected run")?;
        ensure!(
            wait_answer(&client, thread, run).await? == "echo: url-elicit accept",
            "URL elicitation accept did not reach harness"
        );

        // 2. Decline URL elicitation.
        let sent = client
            .request(&SendInput {
                thread,
                prompt: Some(Prompt::new("url-elicit")),
                request_id: None,
            })
            .await?;
        let request = wait_pending_request(&client, thread).await?;
        client
            .request(&AnswerRequest {
                thread,
                request: request.id,
                answer: RequestAnswer::Decline,
                on_behalf_of: None,
            })
            .await?;
        ensure!(
            wait_answer(&client, thread, sent.run).await? == "echo: url-elicit decline",
            "URL elicitation decline did not reach harness"
        );

        // 3. Out-of-band `elicitation/complete` withdraws pending URL
        //    elicitation.
        let release = daemon.root.path().join("url-complete-release");
        let sent = client
            .request(&SendInput {
                thread,
                prompt: Some(Prompt::new(format!(
                    "url-elicit-complete {}",
                    release.display()
                ))),
                request_id: None,
            })
            .await?;
        let _pending = wait_pending_request(&client, thread).await?;
        let started = PathBuf::from(format!("{}.started", release.display()));
        wait_file(&started).await?;
        fs::write(&release, "")?;
        ensure!(
            wait_answer(&client, thread, sent.run).await? == "echo: url-complete cancel",
            "elicitation/complete did not cancel the pending URL elicitation"
        );
        let state = client.request(&ReadThreadState { thread }).await?.state;
        ensure!(
            state.requests.is_empty(),
            "completed URL elicitation was not withdrawn from pending requests"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("url elicitation test timed out")??;
    stop(&mut server).await
}
