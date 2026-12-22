#![expect(
    clippy::panic,
    clippy::wildcard_enum_match_arm,
    clippy::too_many_lines,
    reason = "black-box test assertions extract expected wire variants and scenarios read in order"
)]

//! Black-box daemon coverage for questions, policy updates, and cancel grace.

mod common;

use std::{collections::BTreeMap, fs, time::Duration};

use common::{
    Daemon, echo_harness, entries, launch, rpc_err, rpc_ok, send_turn, thread_detail,
    wait_for_file, wait_turn,
};
use viz_protocol::{
    ErrorCode, Event, NoticeLevel, Patch, Question, QuestionAnswer, Request, Response, SendOutcome,
    ThreadEvent, ThreadStatus, TurnOutcome, TurnStatus, WaitOutcome, methods,
};

fn waiting_question(outcome: WaitOutcome) -> Question {
    match outcome {
        WaitOutcome::WaitingQuestion { question } => question,
        other => panic!("expected waiting question, got {other:?}"),
    }
}

async fn wait_question(client: &viz_rpc::Client, thread: &viz_protocol::ThreadId) -> Question {
    match rpc_ok(
        client,
        Request::ThreadWait(methods::ThreadWait {
            id: thread.clone(),
            timeout_ms: Some(10_000),
        }),
    )
    .await
    {
        Response::Wait { outcome } => waiting_question(outcome),
        other => panic!("expected wait: {other:?}"),
    }
}

#[tokio::test]
async fn permissions_always_allow_and_forms_reach_the_owner_mid_thread() {
    let daemon = Daemon::new(&echo_harness(""));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work");
    let (server, client) = daemon.start().await;
    let thread = launch(&client, &work).await;

    let turn = send_turn(&client, &thread, "approve-read-edit", Vec::new()).await;
    assert_eq!(
        common::completed_answer_from(wait_turn(&client, &thread, &turn.id, 20_000).await),
        "echo: read=allow edit=allow",
        "full access allows everything without asking"
    );
    let detail = thread_detail(&client, &thread).await;
    assert!(detail.pending_question.is_none());

    let turn = send_turn(&client, &thread, "ask-typed", Vec::new()).await;
    let question = wait_question(&client, &thread).await;
    let Question::Form { id, message, .. } = &question;
    assert_eq!(message, "Typed values?");
    rpc_ok(
        &client,
        Request::QuestionAnswer(methods::QuestionAnswer {
            thread_id: thread.clone(),
            request_id: id.clone(),
            answer: QuestionAnswer::Accept {
                fields: BTreeMap::from([
                    ("ratio".to_owned(), serde_json::json!(2)),
                    ("tags".to_owned(), serde_json::json!(["alpha"])),
                    ("note".to_owned(), serde_json::json!("hello")),
                ]),
            },
        }),
    )
    .await;
    let answer = common::completed_answer_from(wait_turn(&client, &thread, &turn.id, 20_000).await);
    assert!(
        answer.contains("typed ratio=2") && answer.contains("tags=alpha note=hello"),
        "{answer}"
    );

    server.shutdown().await;
}

#[tokio::test]
async fn questions_expire_withdraw_and_clear_on_stop() {
    let daemon = Daemon::new(&echo_harness(""));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work");
    let (server, client) = daemon.start().await;
    let thread = launch(&client, &work).await;
    let gate = daemon.root.join("question-expire.gate");
    let turn = send_turn(
        &client,
        &thread,
        &format!("expire-question {}", gate.display()),
        Vec::new(),
    )
    .await;
    let question = wait_question(&client, &thread).await;
    assert_eq!(question.message(), "Go ahead?");
    assert!(
        thread_detail(&client, &thread)
            .await
            .pending_question
            .is_some()
    );
    fs::write(&gate, "expire").expect("expire gate");
    let outcome = wait_turn(&client, &thread, &turn.id, 20_000).await;
    let answer = common::completed_answer_from(outcome);
    assert!(answer.contains("expired outcome=cancel"), "{answer}");
    let detail = thread_detail(&client, &thread).await;
    assert!(detail.pending_question.is_none());
    assert_eq!(detail.summary.status, ThreadStatus::Idle);

    let turn = send_turn(&client, &thread, "question", Vec::new()).await;
    let question = wait_question(&client, &thread).await;
    assert_eq!(question.message(), "Go ahead?");
    rpc_ok(
        &client,
        Request::ThreadStop(methods::ThreadStop { id: thread.clone() }),
    )
    .await;
    let outcome = wait_turn(&client, &thread, &turn.id, 15_000).await;
    assert!(
        matches!(
            outcome,
            WaitOutcome::Completed {
                status: TurnOutcome::Cancelled,
                ..
            }
        ),
        "stop must cancel pending question: {outcome:?}"
    );
    let detail = thread_detail(&client, &thread).await;
    assert!(detail.pending_question.is_none());

    let next = send_turn(&client, &thread, "after stop", Vec::new()).await;
    assert_eq!(
        common::completed_answer_from(wait_turn(&client, &thread, &next.id, 20_000).await),
        "echo: after stop"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn cancel_grace_terminates_stubborn_turn_and_next_turn_reopens() {
    let daemon = Daemon::new(&echo_harness(""));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work");
    let (server, client) = daemon.start().await;
    let thread = launch(&client, &work).await;
    let path = daemon.root.join("stubborn");
    let turn = send_turn(
        &client,
        &thread,
        &format!("stubborn {}", path.display()),
        Vec::new(),
    )
    .await;
    wait_for_file(
        &std::path::PathBuf::from(format!("{}.started", path.display())),
        Duration::from_secs(10),
    )
    .await;
    rpc_ok(
        &client,
        Request::ThreadStop(methods::ThreadStop { id: thread.clone() }),
    )
    .await;
    let started = tokio::time::Instant::now();
    let outcome = wait_turn(&client, &thread, &turn.id, 15_000).await;
    assert!(
        matches!(
            outcome,
            WaitOutcome::Completed {
                status: TurnOutcome::Cancelled,
                ..
            }
        ),
        "stubborn turn must be cancelled by grace deadline: {outcome:?}"
    );
    assert!(
        started.elapsed() >= Duration::from_secs(3),
        "cancel grace elapsed too quickly: {:?}",
        started.elapsed()
    );
    wait_for_file(
        &std::path::PathBuf::from(format!("{}.cancels", path.display())),
        Duration::from_secs(2),
    )
    .await;
    let detail = thread_detail(&client, &thread).await;
    assert_eq!(detail.summary.status, ThreadStatus::Idle);
    assert!(detail.running_turn.is_none());
    let next = send_turn(&client, &thread, "after grace", Vec::new()).await;
    let answer = common::completed_answer_from(wait_turn(&client, &thread, &next.id, 20_000).await);
    assert!(answer.ends_with("after grace"), "{answer}");
    server.shutdown().await;
}

#[tokio::test]
async fn seeds_exclude_thoughts_tools_and_current_turn() {
    let dir = tempfile::tempdir().expect("temp");
    let log_path = dir.path().join("prompts.jsonl");
    let log_secret = common::secret_file(
        &dir.path().join("prompt-log.secret"),
        log_path.to_str().expect("log path"),
    );
    let env = format!(
        "[server.harnesses.echo.env]\n{}",
        common::harness_env(&[("VIZ_MOCK_ACP_PROMPT_LOG", &log_secret)])
    );
    let relay = echo_harness("").replace("[server.harnesses.echo]", "[server.harnesses.relay]");
    let relay_env = env.replace(
        "[server.harnesses.echo.env]",
        "[server.harnesses.relay.env]",
    );
    let daemon = Daemon::new(&format!("{}{env}\n{relay}{relay_env}", echo_harness("")));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work");
    let (server, client) = daemon.start().await;
    let thread = launch(&client, &work).await;
    let turn = send_turn(&client, &thread, "mixed", Vec::new()).await;
    assert!(matches!(
        wait_turn(&client, &thread, &turn.id, 20_000).await,
        WaitOutcome::Completed {
            status: TurnOutcome::Completed,
            ..
        }
    ));
    rpc_ok(
        &client,
        Request::ThreadUpdate(methods::ThreadUpdate {
            id: thread.clone(),
            title: None,
            archived: None,
            unread: None,
            harness: Patch::Set("relay".to_owned()),
            settings: None,
        }),
    )
    .await;
    let next = send_turn(&client, &thread, "next", Vec::new()).await;
    let answer = common::completed_answer_from(wait_turn(&client, &thread, &next.id, 20_000).await);
    assert!(answer.contains("next"), "{answer}");
    let log = fs::read_to_string(&log_path).expect("prompt log");
    let logged: Vec<serde_json::Value> = log
        .lines()
        .map(|line| serde_json::from_str(line).expect("logged prompt"))
        .collect();
    let seeded = logged
        .iter()
        .filter_map(|entry| entry["prompt"].as_str())
        .find(|prompt| prompt.contains("</context>\n\nnext"))
        .expect("seeded prompt logged");
    let (context, _next) = seeded
        .rsplit_once("</context>\n\n")
        .expect("context boundary");
    assert!(context.contains("user: mixed"), "{context}");
    assert!(
        context.contains("one two ") && context.contains("three"),
        "{context}"
    );
    assert!(!context.contains("hmm"), "thoughts excluded: {context}");
    assert!(
        !context.contains("never finishes"),
        "tool entries excluded: {context}"
    );
    assert!(
        !context.contains("user: next"),
        "current turn excluded: {context}"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn durable_prompt_entry_failure_prevents_submission() {
    let dir = tempfile::tempdir().expect("temp");
    let log_path = dir.path().join("prompts.jsonl");
    let log_secret = common::secret_file(
        &dir.path().join("prompt-log.secret"),
        log_path.to_str().expect("log path"),
    );
    let env = format!(
        "[server.harnesses.echo.env]\n{}",
        common::harness_env(&[("VIZ_MOCK_ACP_PROMPT_LOG", &log_secret)])
    );
    let daemon = Daemon::new(&format!("{}{env}", echo_harness("")));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work");
    let (server, client) = daemon.start().await;
    let thread = launch(&client, &work).await;
    let database = daemon.state.join("test/viz.sqlite");
    let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", database.display()))
        .await
        .expect("open raw db connection");
    #[expect(
        clippy::disallowed_methods,
        reason = "black-box durability test installs a denying trigger in the sandbox SQLite database"
    )]
    sqlx::query(
        "CREATE TRIGGER deny_entries BEFORE INSERT ON entries
         BEGIN SELECT RAISE(FAIL, 'entry write denied'); END",
    )
    .execute(&pool)
    .await
    .expect("create denying trigger");
    pool.close().await;
    let turn = send_turn(&client, &thread, "must not submit", Vec::new()).await;
    let outcome = wait_turn(&client, &thread, &turn.id, 20_000).await;
    let WaitOutcome::Completed {
        status,
        answer,
        error,
    } = outcome
    else {
        panic!("expected terminal failure: {outcome:?}");
    };
    assert_eq!(status, TurnOutcome::Failed);
    assert_eq!(answer, None);
    assert!(
        error
            .as_deref()
            .is_some_and(|message| message.contains("prompt entry")),
        "{error:?}"
    );
    assert!(
        fs::read_to_string(&log_path).map_or(true, |text| text.trim().is_empty()),
        "prompt must not reach harness"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn durable_terminal_finish_failure_exits_actor_and_retry_recovers() {
    let daemon = Daemon::new(&echo_harness(""));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work");
    let (server, client) = daemon.start().await;
    let thread = launch(&client, &work).await;
    let mut events = client.subscribe_events().expect("events");
    rpc_ok(
        &client,
        Request::ThreadSubscribe(methods::ThreadSubscribe { id: thread.clone() }),
    )
    .await;
    let database = daemon.state.join("test/viz.sqlite");
    let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", database.display()))
        .await
        .expect("open raw db connection");
    #[expect(
        clippy::disallowed_methods,
        reason = "black-box durability test installs a denying trigger in the sandbox SQLite database"
    )]
    sqlx::query(
        "CREATE TRIGGER deny_finish BEFORE UPDATE OF status ON turns
         WHEN OLD.status = 'running'
         BEGIN SELECT RAISE(FAIL, 'terminal write denied'); END",
    )
    .execute(&pool)
    .await
    .expect("create denying trigger");
    pool.close().await;
    let gate = daemon.root.join("terminal-hold");
    let started = std::path::PathBuf::from(format!("{}.started", gate.display()));
    let held = send_turn(
        &client,
        &thread,
        &format!("hold {}", gate.display()),
        Vec::new(),
    )
    .await;
    wait_for_file(&started, Duration::from_secs(10)).await;
    let steering = rpc_ok(
        &client,
        Request::ThreadSend(methods::ThreadSend {
            id: thread.clone(),
            text: "successor".to_owned(),
            attachments: Vec::new(),
            turn_id: None,
        }),
    )
    .await;
    let Response::Send(SendOutcome::Steering { .. }) = steering else {
        panic!("expected steering outcome: {steering:?}");
    };
    fs::write(&gate, "go").expect("release held turn");
    let error = rpc_err(
        &client,
        Request::ThreadWait(methods::ThreadWait {
            id: thread.clone(),
            timeout_ms: Some(10_000),
        }),
    )
    .await;
    assert_eq!(error.code, ErrorCode::Internal);
    assert!(error.message.contains("finish turn"), "{error}");

    assert!(
        entries(&client, &thread)
            .await
            .iter()
            .all(|entry| !matches!(
                &entry.data,
                viz_protocol::EntryData::Prompt { text, .. } if text == "successor"
            )),
        "a pending steer is not persisted when the active finish fails"
    );

    let mut saw_notice = false;
    let mut terminal_upsert = false;
    let mut invalidated = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !saw_notice {
        let event = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("notice before timeout")
            .expect("event channel open");
        match event {
            Event::Thread {
                change:
                    ThreadEvent::Notice {
                        level: NoticeLevel::Error,
                        message,
                    },
                ..
            } if message.contains("finish turn") => saw_notice = true,
            Event::Thread {
                change: ThreadEvent::TurnUpserted { turn },
                ..
            } if turn.thread_id == thread && !matches!(turn.status, TurnStatus::Running) => {
                terminal_upsert = true;
            }
            Event::WorkspaceInvalidated => invalidated = true,
            _ => {}
        }
    }
    while let Ok(event) = events.try_recv() {
        match event {
            Event::Thread {
                change: ThreadEvent::TurnUpserted { turn },
                ..
            } if turn.thread_id == thread && !matches!(turn.status, TurnStatus::Running) => {
                terminal_upsert = true;
            }
            Event::WorkspaceInvalidated => invalidated = true,
            _ => {}
        }
    }
    assert!(saw_notice);
    assert!(!terminal_upsert, "terminal turn event must not be emitted");
    if !invalidated {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !invalidated {
            let event = tokio::time::timeout_at(deadline, events.recv())
                .await
                .expect("failed-actor invalidation before timeout")
                .expect("event channel open");
            invalidated = matches!(event, Event::WorkspaceInvalidated);
        }
    }

    let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", database.display()))
        .await
        .expect("open raw db connection");
    #[expect(
        clippy::disallowed_methods,
        reason = "black-box durability test removes its temporary denying trigger"
    )]
    sqlx::query("DROP TRIGGER deny_finish")
        .execute(&pool)
        .await
        .expect("drop denying trigger");
    pool.close().await;

    let later = send_turn(&client, &thread, "later", Vec::new()).await;
    let answer =
        common::completed_answer_from(wait_turn(&client, &thread, &later.id, 20_000).await);
    assert!(answer.ends_with("later"), "{answer}");
    let interrupted = wait_turn(&client, &thread, &held.id, 20_000).await;
    assert!(
        matches!(
            &interrupted,
            WaitOutcome::Completed {
                status: TurnOutcome::Interrupted,
                ..
            }
        ),
        "the stale running row is marked interrupted when the fresh actor replaces the dead one: {interrupted:?}"
    );
    let detail = thread_detail(&client, &thread).await;
    assert_eq!(detail.summary.status, ThreadStatus::Idle);
    assert!(detail.running_turn.is_none());
    assert!(
        entries(&client, &thread)
            .await
            .iter()
            .all(|entry| !matches!(
                &entry.data,
                viz_protocol::EntryData::Prompt { text, .. } if text == "successor"
            )),
        "a pending steer is not persisted when the active finish fails"
    );
    server.shutdown().await;
}
