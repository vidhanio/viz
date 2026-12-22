#![expect(
    clippy::panic,
    clippy::wildcard_enum_match_arm,
    clippy::too_many_lines,
    reason = "black-box test assertions extract expected wire variants and scenarios read in order"
)]

//! Black-box daemon coverage for durable store-backed invariants over RPC.

mod common;

use std::{collections::BTreeMap, fs, time::Duration};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use common::{
    Daemon, call, completed_answer, completed_answer_from, echo_harness, entries, launch, rpc_err,
    rpc_ok, send, send_turn, send_with, thread_detail, wait_turn,
};
use viz_protocol::{
    AttachmentData, AttachmentInput, Entry, EntryCursor, EntryData, ErrorCode, Event, OptionValue,
    Patch, PlanEntry, PlanPriority, PlanStatus, Request, Response, SearchHit, SendOutcome,
    ThreadEvent, ThreadId, ThreadSettings, ToolCall, ToolKind, ToolStatus, TurnId, TurnOutcome,
    TurnStatus, TurnSummary, WaitOutcome, WorktreeMode, methods,
};

#[expect(
    clippy::disallowed_methods,
    reason = "black-box paging test inserts entryless terminal turn rows directly into the sandbox database"
)]
async fn insert_turn(
    pool: &sqlx::SqlitePool,
    id: &TurnId,
    thread: &ThreadId,
    status: &str,
    text: &str,
) {
    sqlx::query(
        "INSERT INTO turns (id, thread_id, status, prompt_json, origin, created_at, ended_at)
         VALUES (?, ?, ?, ?, 'user', 1, 1)",
    )
    .bind(id.as_str())
    .bind(thread.as_str())
    .bind(status)
    .bind(format!(r#"{{"text":"{text}","attachments":[]}}"#))
    .execute(pool)
    .await
    .expect("insert entryless turn");
}

fn attachment(name: &str, mime: &str, bytes: &[u8]) -> AttachmentInput {
    AttachmentInput {
        name: name.to_owned(),
        mime: mime.to_owned(),
        data_base64: STANDARD.encode(bytes),
    }
}

async fn get_attachment(client: &viz_rpc::Client, id: &ThreadId, digest: &str) -> AttachmentData {
    match rpc_ok(
        client,
        Request::AttachmentGet(methods::AttachmentGet {
            thread_id: id.clone(),
            digest: digest.to_owned(),
        }),
    )
    .await
    {
        Response::Attachment(data) => data,
        other => panic!("expected attachment: {other:?}"),
    }
}

async fn search(client: &viz_rpc::Client, query: &str) -> Vec<SearchHit> {
    search_scoped(client, query, None).await
}

async fn search_scoped(
    client: &viz_rpc::Client,
    query: &str,
    thread_id: Option<ThreadId>,
) -> Vec<SearchHit> {
    match rpc_ok(
        client,
        Request::Search(methods::Search {
            query: query.to_owned(),
            thread_id,
            limit: Some(50),
        }),
    )
    .await
    {
        Response::SearchHits { hits } => hits,
        other => panic!("expected search hits: {other:?}"),
    }
}

async fn page(
    client: &viz_rpc::Client,
    id: &ThreadId,
    cursor: EntryCursor,
    limit: u32,
) -> (Vec<Entry>, bool, Vec<TurnSummary>) {
    match rpc_ok(
        client,
        Request::ThreadEntries(methods::ThreadEntries {
            id: id.clone(),
            cursor,
            limit: Some(limit),
        }),
    )
    .await
    {
        Response::Entries(viz_protocol::EntryPage {
            entries,
            turns,
            has_more,
        }) => (entries, has_more, turns),
        other => panic!("expected entries: {other:?}"),
    }
}

fn seqs(entries: &[Entry]) -> Vec<i64> {
    entries.iter().map(|entry| entry.seq).collect()
}

#[tokio::test]
async fn attachments_round_trip_and_cap_boundary() {
    let daemon = Daemon::new(&echo_harness(""));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work");
    let (server, client) = daemon.start().await;
    let thread = launch(&client, &work).await;

    let input = attachment("note.txt", "text/plain", b"hello");
    let first = send_turn(&client, &thread, "NO_REPLY", vec![input.clone()]).await;
    assert_eq!(
        completed_answer_from(wait_turn(&client, &thread, &first.id, 20_000).await),
        "NO_REPLY"
    );
    let digest = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
    let data = get_attachment(&client, &thread, digest).await;
    assert_eq!(data.digest, digest);
    assert_eq!(data.name, "note.txt");
    assert_eq!(data.mime, "text/plain");
    assert_eq!(data.size, 5);
    assert_eq!(data.data_base64, "aGVsbG8=");

    let duplicate = AttachmentInput {
        name: "other.bin".to_owned(),
        mime: "image/png".to_owned(),
        data_base64: "aGVsbG8=".to_owned(),
    };
    let second = send_turn(&client, &thread, "NO_REPLY", vec![duplicate]).await;
    assert_eq!(
        completed_answer_from(wait_turn(&client, &thread, &second.id, 20_000).await),
        "NO_REPLY"
    );
    let kept = get_attachment(&client, &thread, digest).await;
    assert_eq!(kept.name, "note.txt");
    assert_eq!(kept.mime, "text/plain");

    let error = rpc_err(
        &client,
        Request::ThreadSend(methods::ThreadSend {
            id: thread.clone(),
            text: "NO_REPLY".to_owned(),
            attachments: vec![AttachmentInput {
                name: "bad.txt".to_owned(),
                mime: "text/plain".to_owned(),
                data_base64: "not base64!".to_owned(),
            }],
            turn_id: None,
        }),
    )
    .await;
    assert!(matches!(
        error.code,
        ErrorCode::InvalidInput | ErrorCode::Conflict
    ));

    let cap = usize::try_from(viz_protocol::MAX_ATTACHMENT_BYTES).expect("cap fits usize");
    let max_encoded = cap.div_ceil(3) * 4;
    let oversized = rpc_err(
        &client,
        Request::ThreadSend(methods::ThreadSend {
            id: thread.clone(),
            text: "NO_REPLY".to_owned(),
            attachments: vec![AttachmentInput {
                name: "big.bin".to_owned(),
                mime: "application/octet-stream".to_owned(),
                data_base64: "A".repeat(max_encoded + 1),
            }],
            turn_id: None,
        }),
    )
    .await;
    assert!(matches!(
        oversized.code,
        ErrorCode::InvalidInput | ErrorCode::Conflict
    ));
    assert!(oversized.message.contains("exceeds"), "{oversized}");

    let over = rpc_err(
        &client,
        Request::ThreadSend(methods::ThreadSend {
            id: thread.clone(),
            text: "NO_REPLY".to_owned(),
            attachments: vec![attachment(
                "over.bin",
                "application/octet-stream",
                &vec![b'a'; cap + 1],
            )],
            turn_id: None,
        }),
    )
    .await;
    assert!(matches!(
        over.code,
        ErrorCode::InvalidInput | ErrorCode::Conflict
    ));

    let exact_bytes = vec![b'a'; cap];
    let exact = attachment("exact.bin", "application/octet-stream", &exact_bytes);
    let exact_turn = send_turn(&client, &thread, "NO_REPLY", vec![exact.clone()]).await;
    assert_eq!(
        completed_answer_from(wait_turn(&client, &thread, &exact_turn.id, 60_000).await),
        "NO_REPLY"
    );
    let exact_data = get_attachment(&client, &thread, &sha256_digest(&exact_bytes)).await;
    assert_eq!(exact_data.size, viz_protocol::MAX_ATTACHMENT_BYTES);
    assert_eq!(exact_data.name, "exact.bin");
    assert_eq!(exact_data.data_base64.len(), max_encoded);
    server.shutdown().await;
}

fn sha256_digest(bytes: &[u8]) -> String {
    use sha2::{Digest as _, Sha256};
    hex::encode(Sha256::digest(bytes))
}

#[tokio::test]
async fn concurrent_retries_with_attachments_store_one_turn_and_attachment() {
    let daemon = Daemon::new(&echo_harness(""));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work");
    let (server, client) = daemon.start().await;
    let thread = launch(&client, &work).await;
    let turn_id = TurnId::new();
    let request = || {
        Request::ThreadSend(methods::ThreadSend {
            id: thread.clone(),
            text: "NO_REPLY".to_owned(),
            attachments: vec![attachment("note.txt", "text/plain", b"concurrent")],
            turn_id: Some(turn_id.clone()),
        })
    };
    let (first, second) = tokio::join!(rpc_ok(&client, request()), rpc_ok(&client, request()));
    let first = match first {
        Response::Send(SendOutcome::Started(turn)) => turn,
        other => panic!("expected turn, got {other:?}"),
    };
    let second = match second {
        Response::Send(SendOutcome::Started(turn)) => turn,
        other => panic!("expected turn, got {other:?}"),
    };
    assert_eq!(first.id, turn_id);
    assert_eq!(second.id, turn_id);
    assert_eq!(
        completed_answer_from(wait_turn(&client, &thread, &turn_id, 20_000).await),
        "NO_REPLY"
    );
    let prompts = entries(&client, &thread)
        .await
        .into_iter()
        .filter(|entry| matches!(&entry.data, EntryData::Prompt { text, .. } if text == "NO_REPLY"))
        .count();
    assert_eq!(prompts, 1, "concurrent retries created one prompt");
    let stored = get_attachment(&client, &thread, &sha256_digest(b"concurrent")).await;
    assert_eq!(stored.name, "note.txt");
    assert_eq!(stored.data_base64, STANDARD.encode(b"concurrent"));
    server.shutdown().await;
}

#[tokio::test]
async fn retry_with_different_attachments_reuses_turn_without_storing_blob() {
    let daemon = Daemon::new(&echo_harness(""));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work");
    let (server, client) = daemon.start().await;
    let thread = launch(&client, &work).await;
    let turn_id = TurnId::new();
    let first = call(
        &client,
        methods::ThreadSend {
            id: thread.clone(),
            text: "NO_REPLY".to_owned(),
            attachments: vec![attachment("first.txt", "text/plain", b"first")],
            turn_id: Some(turn_id.clone()),
        },
    )
    .await;
    assert_eq!(first.turn_id(), &turn_id);
    let retried = call(
        &client,
        methods::ThreadSend {
            id: thread.clone(),
            text: "NO_REPLY".to_owned(),
            attachments: vec![attachment("second.txt", "text/plain", b"second")],
            turn_id: Some(turn_id.clone()),
        },
    )
    .await;
    assert_eq!(
        retried.turn_id(),
        &turn_id,
        "retry returns the existing turn"
    );
    assert_eq!(
        completed_answer_from(wait_turn(&client, &thread, &turn_id, 20_000).await),
        "NO_REPLY"
    );
    let entries = entries(&client, &thread).await;
    let prompt = entries
        .iter()
        .find(|entry| matches!(&entry.data, EntryData::Prompt { .. }))
        .expect("prompt entry");
    assert!(matches!(
        &prompt.data,
        EntryData::Prompt { attachments, .. }
            if attachments.len() == 1
                && attachments[0].name == "first.txt"
                && attachments[0].digest == sha256_digest(b"first")
    ));
    let stored = get_attachment(&client, &thread, &sha256_digest(b"first")).await;
    assert_eq!(stored.data_base64, STANDARD.encode(b"first"));
    let missing = rpc_err(
        &client,
        Request::AttachmentGet(methods::AttachmentGet {
            thread_id: thread.clone(),
            digest: sha256_digest(b"second"),
        }),
    )
    .await;
    assert_eq!(missing.code, ErrorCode::NotFound);
    server.shutdown().await;
}

#[tokio::test]
async fn cross_thread_turn_id_conflict_with_attachments_stores_nothing() {
    let daemon = Daemon::new(&echo_harness(""));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work");
    let (server, client) = daemon.start().await;
    let thread_a = launch(&client, &work).await;
    let thread_b = launch(&client, &work).await;
    let turn_id = TurnId::new();
    let first = call(
        &client,
        methods::ThreadSend {
            id: thread_a.clone(),
            text: "alpha".to_owned(),
            attachments: vec![attachment("alpha.txt", "text/plain", b"alpha")],
            turn_id: Some(turn_id.clone()),
        },
    )
    .await;
    assert_eq!(first.turn_id(), &turn_id);
    let conflict = rpc_err(
        &client,
        Request::ThreadSend(methods::ThreadSend {
            id: thread_b.clone(),
            text: "beta".to_owned(),
            attachments: vec![attachment("beta.txt", "text/plain", b"beta")],
            turn_id: Some(turn_id.clone()),
        }),
    )
    .await;
    assert_eq!(conflict.code, ErrorCode::Conflict, "{conflict}");
    let missing = rpc_err(
        &client,
        Request::AttachmentGet(methods::AttachmentGet {
            thread_id: thread_b.clone(),
            digest: sha256_digest(b"beta"),
        }),
    )
    .await;
    assert_eq!(missing.code, ErrorCode::NotFound);
    assert_eq!(entries(&client, &thread_b).await.len(), 0);
    assert_eq!(
        completed_answer_from(wait_turn(&client, &thread_a, &turn_id, 20_000).await),
        "echo: alpha"
    );
    let stored = get_attachment(&client, &thread_a, &sha256_digest(b"alpha")).await;
    assert_eq!(stored.data_base64, STANDARD.encode(b"alpha"));
    server.shutdown().await;
}

#[tokio::test]
async fn local_atomic_create_rolls_back_thread_attachments_and_turn() {
    let daemon = Daemon::new(&echo_harness(""));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work");
    let (server, client) = daemon.start().await;
    let existing = launch(&client, &work).await;
    let existing_turn = send_turn(&client, &existing, "existing", Vec::new()).await;
    assert_eq!(
        completed_answer_from(wait_turn(&client, &existing, &existing_turn.id, 20_000).await),
        "echo: existing"
    );

    let candidate = ThreadId::new();
    let request = Request::ThreadLaunch(methods::ThreadLaunch {
        cwd: work.to_string_lossy().into_owned(),
        parent: None,
        thread_id: Some(candidate.clone()),
        turn_id: Some(existing_turn.id.clone()),
        title: Some("Rollback".to_owned()),
        worktree_branch: None,
        harness: Some("echo".to_owned()),
        settings: ThreadSettings::default(),
        prompt: Some("rollback".to_owned()),
        attachments: vec![attachment("note.txt", "text/plain", b"hello")],
    });
    let error = rpc_err(&client, request).await;
    assert_eq!(error.code, ErrorCode::Conflict);
    let missing = rpc_err(
        &client,
        Request::ThreadGet(methods::ThreadGet {
            id: candidate.clone(),
        }),
    )
    .await;
    assert_eq!(missing.code, ErrorCode::NotFound);

    let retry = rpc_ok(
        &client,
        Request::ThreadLaunch(methods::ThreadLaunch {
            cwd: work.to_string_lossy().into_owned(),
            parent: None,
            thread_id: Some(candidate.clone()),
            turn_id: None,
            title: Some("Rolled back".to_owned()),
            worktree_branch: None,
            harness: Some("echo".to_owned()),
            settings: ThreadSettings::default(),
            prompt: Some("ok".to_owned()),
            attachments: Vec::new(),
        }),
    )
    .await;
    let Response::Thread(detail) = retry else {
        panic!("expected thread");
    };
    assert_eq!(detail.summary.id, candidate);
    let Response::Wait { outcome } = rpc_ok(
        &client,
        Request::ThreadWait(methods::ThreadWait {
            id: candidate.clone(),
            timeout_ms: Some(20_000),
        }),
    )
    .await
    else {
        panic!("expected wait response");
    };
    assert!(matches!(
        outcome,
        WaitOutcome::Completed {
            status: TurnOutcome::Completed,
            ..
        }
    ));
    let retry_turn = send(&client, &candidate, "after rollback").await;
    assert_eq!(
        completed_answer_from(wait_turn(&client, &candidate, &retry_turn, 20_000).await),
        "echo: after rollback"
    );

    let invalid_candidate = ThreadId::new();
    let error = rpc_err(
        &client,
        Request::ThreadLaunch(methods::ThreadLaunch {
            cwd: work.to_string_lossy().into_owned(),
            parent: None,
            thread_id: Some(invalid_candidate.clone()),
            turn_id: None,
            title: Some("Invalid".to_owned()),
            worktree_branch: None,
            harness: Some("echo".to_owned()),
            settings: ThreadSettings::default(),
            prompt: Some("bad".to_owned()),
            attachments: vec![AttachmentInput {
                name: "bad.txt".to_owned(),
                mime: "text/plain".to_owned(),
                data_base64: "not base64!".to_owned(),
            }],
        }),
    )
    .await;
    assert_eq!(error.code, ErrorCode::InvalidInput);
    let missing = rpc_err(
        &client,
        Request::ThreadGet(methods::ThreadGet {
            id: invalid_candidate,
        }),
    )
    .await;
    assert_eq!(missing.code, ErrorCode::NotFound);
    server.shutdown().await;
}

#[tokio::test]
async fn concurrent_keyed_spawn_returns_single_winner() {
    let daemon = Daemon::new(&echo_harness(""));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work");
    let (server, client) = daemon.start().await;
    let parent = launch(&client, &work).await;
    let request = |index: usize| {
        Request::AgentSpawn(methods::AgentSpawn {
            parent_id: parent.clone(),
            prompt: format!("winner task {index}"),
            title: Some("Winner".to_owned()),
            env: None,
            worktree: WorktreeMode::Inherit,
            harness: Some("echo".to_owned()),
            settings: ThreadSettings::default(),
            dedup_key: Some("race-key".to_owned()),
        })
    };
    let database = daemon.state.join("test/viz.sqlite");
    let mut lock = {
        use sqlx::Connection as _;
        let mut conn = sqlx::SqliteConnection::connect(&format!("sqlite:{}", database.display()))
            .await
            .expect("open lock connection");
        #[expect(
            clippy::disallowed_methods,
            reason = "black-box concurrency test holds a SQLite write lock on the sandbox database to force a reservation conflict"
        )]
        sqlx::query("BEGIN IMMEDIATE")
            .execute(&mut conn)
            .await
            .expect("hold SQLite write lock");
        conn
    };
    let left_client = daemon.connect().await;
    let right_client = daemon.connect().await;
    let left = left_client.call_raw(request(1));
    let right = right_client.call_raw(request(2));
    tokio::pin!(left, right);
    let conflict = |result: Result<Response, viz_rpc::Error>| match result {
        Err(viz_rpc::Error::Rpc(error)) => assert_eq!(error.code, ErrorCode::Conflict),
        other => panic!("expected spawn reservation conflict, got {other:?}"),
    };
    let left_conflicted = tokio::select! {
        result = &mut left => {
            conflict(result);
            true
        }
        result = &mut right => {
            conflict(result);
            false
        }
    };
    #[expect(
        clippy::disallowed_methods,
        reason = "black-box concurrency test releases the sandbox SQLite write lock held to force a reservation conflict"
    )]
    sqlx::query("COMMIT")
        .execute(&mut lock)
        .await
        .expect("release SQLite write lock");
    drop(lock);
    let winner = if left_conflicted {
        right.await.expect("remaining keyed spawn")
    } else {
        left.await.expect("remaining keyed spawn")
    };
    let Response::Child(winner) = winner else {
        panic!("expected winner child: {winner:?}");
    };
    let child = winner.child.thread_id;
    let response = match rpc_ok(
        &client,
        Request::AgentList(methods::AgentList {
            parent_id: parent.clone(),
        }),
    )
    .await
    {
        Response::Children { children } => children,
        other => panic!("expected children: {other:?}"),
    };
    assert_eq!(response.len(), 1);
    assert_eq!(response[0].child.thread_id, child);
    let outcome = wait_outcome_thread(&client, &child).await;
    let answer = completed_answer_from(outcome);
    assert!(answer.starts_with("echo: winner task"), "{answer}");
    let child_entries = entries(&client, &child).await;
    let prompts = child_entries
        .iter()
        .filter(|entry| matches!(&entry.data, EntryData::Prompt { .. }))
        .count();
    assert_eq!(
        prompts, 1,
        "single child must run exactly one initial prompt"
    );

    let duplicate = match rpc_ok(&client, request(3)).await {
        Response::Child(child) => child,
        other => panic!("expected dedup child: {other:?}"),
    };
    assert_eq!(duplicate.child.thread_id, child);
    let response = match rpc_ok(
        &client,
        Request::AgentList(methods::AgentList {
            parent_id: parent.clone(),
        }),
    )
    .await
    {
        Response::Children { children } => children,
        other => panic!("expected children: {other:?}"),
    };
    assert_eq!(response.len(), 1);
    assert_eq!(response[0].child.thread_id, child);
    server.shutdown().await;
}

async fn wait_outcome_thread(client: &viz_rpc::Client, id: &ThreadId) -> WaitOutcome {
    match rpc_ok(
        client,
        Request::ThreadWait(methods::ThreadWait {
            id: id.clone(),
            timeout_ms: Some(20_000),
        }),
    )
    .await
    {
        Response::Wait { outcome } => outcome,
        other => panic!("expected wait: {other:?}"),
    }
}

#[tokio::test]
async fn deleting_thread_cascades_entries_attachments_children_and_search() {
    let daemon = Daemon::new(&echo_harness(""));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work");
    let (server, client) = daemon.start().await;
    let parent = launch(&client, &work).await;
    let turn = send_turn(
        &client,
        &parent,
        "cascade searchable phrase",
        vec![attachment("note.txt", "text/plain", b"hello")],
    )
    .await;
    assert_eq!(
        completed_answer_from(wait_turn(&client, &parent, &turn.id, 20_000).await),
        "echo: cascade searchable phrase"
    );
    let digest = sha256_digest(b"hello");
    assert_ne!(search(&client, "cascade").await.len(), 0);
    let Response::Child(child) = rpc_ok(
        &client,
        Request::AgentSpawn(methods::AgentSpawn {
            parent_id: parent.clone(),
            prompt: "child task".to_owned(),
            title: Some("Child".to_owned()),
            env: None,
            worktree: WorktreeMode::Inherit,
            harness: Some("echo".to_owned()),
            settings: ThreadSettings::default(),
            dedup_key: None,
        }),
    )
    .await
    else {
        panic!("expected child");
    };
    let child_id = child.child.thread_id;
    let _ = completed_answer_from(wait_outcome_thread(&client, &child_id).await);

    let Response::ThreadDeleted(outcome) = rpc_ok(
        &client,
        Request::ThreadDelete(methods::ThreadDelete { id: parent.clone() }),
    )
    .await
    else {
        panic!("expected delete outcome");
    };
    assert_eq!(outcome, viz_protocol::ThreadDeleted::NoWorktree);
    assert_eq!(
        rpc_err(
            &client,
            Request::ThreadGet(methods::ThreadGet { id: parent.clone() })
        )
        .await
        .code,
        ErrorCode::NotFound
    );
    assert_eq!(
        rpc_err(
            &client,
            Request::ThreadEntries(methods::ThreadEntries {
                id: parent.clone(),
                cursor: EntryCursor::Latest,
                limit: Some(10),
            })
        )
        .await
        .code,
        ErrorCode::NotFound
    );
    assert_eq!(
        rpc_err(
            &client,
            Request::AttachmentGet(methods::AttachmentGet {
                thread_id: parent.clone(),
                digest,
            })
        )
        .await
        .code,
        ErrorCode::NotFound
    );
    assert_eq!(
        rpc_err(
            &client,
            Request::AgentList(methods::AgentList {
                parent_id: parent.clone(),
            })
        )
        .await
        .code,
        ErrorCode::NotFound
    );
    assert_eq!(search(&client, "cascade").await, Vec::new());
    let orphan = thread_detail(&client, &child_id).await;
    assert_eq!(orphan.summary.id, child_id);
    assert!(matches!(
        rpc_err(
            &client,
            Request::AgentList(methods::AgentList { parent_id: parent })
        )
        .await
        .code,
        ErrorCode::NotFound
    ));
    server.shutdown().await;
}

#[tokio::test]
async fn cross_thread_turns_are_rejected() {
    let daemon = Daemon::new(&echo_harness(""));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work");
    let (server, client) = daemon.start().await;
    let thread_a = launch(&client, &work).await;
    let thread_b = launch(&client, &work).await;
    let turn_a = send_turn(&client, &thread_a, "alpha", Vec::new()).await;
    let turn_b = send_turn(&client, &thread_b, "beta", Vec::new()).await;
    let wait_error = rpc_err(
        &client,
        Request::ThreadWaitTurn(methods::ThreadWaitTurn {
            id: thread_b.clone(),
            turn_id: turn_a.id.clone(),
            timeout_ms: Some(5_000),
        }),
    )
    .await;
    assert_eq!(wait_error.code, ErrorCode::NotFound);
    assert_eq!(
        completed_answer_from(wait_turn(&client, &thread_a, &turn_a.id, 20_000).await),
        "echo: alpha"
    );
    assert_eq!(
        completed_answer_from(wait_turn(&client, &thread_b, &turn_b.id, 20_000).await),
        "echo: beta"
    );
    let entries_a = entries(&client, &thread_a).await;
    let entries_b = entries(&client, &thread_b).await;
    assert!(entries_a.iter().all(|entry| entry.thread_id == thread_a));
    assert!(entries_b.iter().all(|entry| entry.thread_id == thread_b));
    assert!(
        entries_a
            .iter()
            .any(|entry| matches!(&entry.data, EntryData::Prompt { text, .. } if text == "alpha"))
    );
    assert!(
        !entries_a
            .iter()
            .any(|entry| matches!(&entry.data, EntryData::Prompt { text, .. } if text == "beta"))
    );
    assert!(
        entries_b
            .iter()
            .any(|entry| matches!(&entry.data, EntryData::Prompt { text, .. } if text == "beta"))
    );
    server.shutdown().await;
}

#[tokio::test]
async fn fts_delete_keeps_ranking_and_cleans_index() {
    let daemon = Daemon::new(&echo_harness(""));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work");
    let (server, client) = daemon.start().await;
    let doomed = launch(&client, &work).await;
    assert_eq!(
        completed_answer(&client, &doomed, "doomed searchable phrase").await,
        "echo: doomed searchable phrase"
    );
    let survivor = launch(&client, &work).await;
    assert_eq!(
        completed_answer(&client, &survivor, "survivor alpha").await,
        "echo: survivor alpha"
    );
    assert_eq!(
        completed_answer(&client, &survivor, "survivor beta").await,
        "echo: survivor beta"
    );
    let before: Vec<_> = search(&client, "survivor")
        .await
        .into_iter()
        .map(|hit| (hit.entry_id, hit.entry_seq, hit.thread_id))
        .collect();
    assert!(before.len() >= 2, "{before:?}");
    assert!(before.iter().all(|(_, _, thread)| thread == &survivor));
    let doomed_before = search(&client, "doomed").await;
    assert_ne!(doomed_before.len(), 0);
    assert!(doomed_before.iter().all(|hit| hit.thread_id == doomed));

    rpc_ok(
        &client,
        Request::ThreadDelete(methods::ThreadDelete { id: doomed.clone() }),
    )
    .await;
    let after: Vec<_> = search(&client, "survivor")
        .await
        .into_iter()
        .map(|hit| (hit.entry_id, hit.entry_seq, hit.thread_id))
        .collect();
    assert_eq!(before, after, "deleting another thread changed ranking");
    assert_eq!(search(&client, "doomed").await, Vec::new());
    assert_eq!(search(&client, "deleted").await, Vec::new());
    server.shutdown().await;
}

#[tokio::test]
async fn thread_update_patch_semantics() {
    let daemon = Daemon::new(&echo_harness(""));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work");
    let (server, client) = daemon.start().await;
    let thread = launch(&client, &work).await;
    let initial = thread_detail(&client, &thread).await;
    assert_eq!(initial.summary.title, "Test thread");
    assert_eq!(initial.summary.harness.as_deref(), Some("echo"));
    assert_eq!(initial.summary.settings, ThreadSettings::default());
    tokio::time::sleep(Duration::from_millis(20)).await;

    let response = rpc_ok(
        &client,
        Request::ThreadUpdate(methods::ThreadUpdate {
            id: thread.clone(),
            title: None,
            archived: None,
            unread: Some(true),
            harness: Patch::Unchanged,
            settings: None,
        }),
    )
    .await;
    let Response::Thread(unread) = response else {
        panic!("expected update result");
    };
    assert!(unread.summary.unread);
    assert_eq!(unread.summary.updated_at, initial.summary.updated_at);

    let response = rpc_ok(
        &client,
        Request::ThreadUpdate(methods::ThreadUpdate {
            id: thread.clone(),
            title: None,
            archived: None,
            unread: None,
            harness: Patch::Unchanged,
            settings: None,
        }),
    )
    .await;
    let Response::Thread(empty) = response else {
        panic!("expected update result");
    };
    assert_eq!(empty.summary.updated_at, initial.summary.updated_at);

    tokio::time::sleep(Duration::from_millis(20)).await;
    let settings = ThreadSettings {
        model: Some("deep".to_owned()),
        thinking: Some("low".to_owned()),
        options: BTreeMap::from([("speed".to_owned(), OptionValue::Select("fast".to_owned()))]),
    };
    let response = rpc_ok(
        &client,
        Request::ThreadUpdate(methods::ThreadUpdate {
            id: thread.clone(),
            title: Some("Patched".to_owned()),
            archived: Some(true),
            unread: Some(true),
            harness: Patch::Clear,
            settings: Some(settings.clone()),
        }),
    )
    .await;
    let Response::Thread(patched) = response else {
        panic!("expected update result");
    };
    assert_eq!(patched.summary.title, "Patched");
    assert!(patched.summary.archived);
    assert!(patched.summary.unread);
    assert_eq!(patched.summary.harness, None);
    assert_eq!(patched.summary.settings, settings);
    assert!(patched.summary.updated_at > initial.summary.updated_at);

    let response = rpc_ok(
        &client,
        Request::ThreadUpdate(methods::ThreadUpdate {
            id: thread.clone(),
            title: Some("Again".to_owned()),
            archived: None,
            unread: None,
            harness: Patch::Unchanged,
            settings: None,
        }),
    )
    .await;
    let Response::Thread(again) = response else {
        panic!("expected update result");
    };
    assert_eq!(again.summary.title, "Again");
    assert_eq!(
        again.summary.settings, settings,
        "settings: None keeps them"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn attachment_hydration_reaches_harness_prompt() {
    let daemon = Daemon::new(&echo_harness(""));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work");
    let (server, client) = daemon.start().await;
    let thread = launch(&client, &work).await;
    let turn = send_with(
        &client,
        &thread,
        "inspect-prompt",
        vec![attachment("pixel.png", "image/png", b"not really png")],
    )
    .await;
    let outcome = wait_turn(&client, &thread, &turn, 20_000).await;
    let answer = completed_answer_from(outcome);
    let payload = answer.strip_prefix("echo: ").expect("echo prefix");
    let parsed: serde_json::Value = serde_json::from_str(payload).expect("inspect json");
    let blocks = parsed["blocks"].as_array().expect("blocks");
    assert!(blocks.iter().any(|block| {
        block["type"] == "image" && block["mimeType"] == "image/png" && block["hasData"] == true
    }));
    let prompt_entry = entries(&client, &thread)
        .await
        .into_iter()
        .find(|entry| matches!(entry.data, EntryData::Prompt { .. }))
        .expect("prompt entry");
    assert!(matches!(
        prompt_entry.data,
        EntryData::Prompt { attachments, .. } if attachments.len() == 1
    ));
    server.shutdown().await;
}

#[tokio::test]
async fn entries_and_search_limits_are_bounded() {
    let daemon = Daemon::new(&echo_harness(""));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work");
    let (server, client) = daemon.start().await;
    let thread = launch(&client, &work).await;
    assert_eq!(
        completed_answer(&client, &thread, "limit needle").await,
        "echo: limit needle"
    );
    for limit in [0, 200 + 1] {
        let error = rpc_err(
            &client,
            Request::ThreadEntries(methods::ThreadEntries {
                id: thread.clone(),
                cursor: EntryCursor::Latest,
                limit: Some(limit),
            }),
        )
        .await;
        assert_eq!(error.code, ErrorCode::InvalidInput);
        let error = rpc_err(
            &client,
            Request::Search(methods::Search {
                query: "needle".to_owned(),
                thread_id: None,
                limit: Some(limit),
            }),
        )
        .await;
        assert_eq!(error.code, ErrorCode::InvalidInput);
    }
    let response = rpc_ok(
        &client,
        Request::ThreadEntries(methods::ThreadEntries {
            id: thread.clone(),
            cursor: EntryCursor::Latest,
            limit: Some(200),
        }),
    )
    .await;
    assert!(matches!(
        response,
        Response::Entries(viz_protocol::EntryPage { .. })
    ));
    let response = rpc_ok(
        &client,
        Request::Search(methods::Search {
            query: "needle".to_owned(),
            thread_id: Some(thread),
            limit: Some(200),
        }),
    )
    .await;
    assert!(matches!(response, Response::SearchHits { .. }));
    server.shutdown().await;
}

#[tokio::test]
async fn entry_cursor_paging_returns_entries_and_turn_summaries() {
    let daemon = Daemon::new(&echo_harness(""));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work");
    let (server, client) = daemon.start().await;
    let thread = launch(&client, &work).await;
    let mut turns = Vec::new();
    for text in ["turn a", "turn b", "turn c"] {
        let turn = send_turn(&client, &thread, text, Vec::new()).await;
        assert_eq!(
            completed_answer_from(wait_turn(&client, &thread, &turn.id, 20_000).await),
            format!("echo: {text}")
        );
        turns.push(turn);
    }
    let all = entries(&client, &thread).await;
    assert_eq!(all.len(), 6, "each turn has a prompt and answer entry");
    let expected = seqs(&all);
    assert!(expected.windows(2).all(|pair| pair[0] < pair[1]));

    let (latest, more, summaries) = page(&client, &thread, EntryCursor::Latest, 2).await;
    assert_eq!(seqs(&latest), expected[4..6]);
    assert!(more);
    assert_eq!(
        summaries
            .iter()
            .map(|turn| turn.id.clone())
            .collect::<Vec<_>>(),
        vec![turns[2].id.clone()]
    );

    let (before, more, summaries) = page(
        &client,
        &thread,
        EntryCursor::Before { seq: expected[4] },
        2,
    )
    .await;
    assert_eq!(seqs(&before), expected[2..4]);
    assert!(more);
    assert_eq!(
        summaries
            .iter()
            .map(|turn| turn.id.clone())
            .collect::<Vec<_>>(),
        vec![turns[1].id.clone()]
    );

    let oldest = page(
        &client,
        &thread,
        EntryCursor::Before { seq: expected[2] },
        2,
    )
    .await;
    assert_eq!(seqs(&oldest.0), expected[0..2]);
    assert!(!oldest.1);
    assert_eq!(
        oldest
            .2
            .iter()
            .map(|turn| turn.id.clone())
            .collect::<Vec<_>>(),
        vec![turns[0].id.clone()]
    );

    let forward = page(&client, &thread, EntryCursor::After { seq: expected[1] }, 2).await;
    assert_eq!(seqs(&forward.0), expected[2..4]);
    assert!(forward.1);
    assert_eq!(
        forward
            .2
            .iter()
            .map(|turn| turn.id.clone())
            .collect::<Vec<_>>(),
        vec![turns[1].id.clone()]
    );

    let tail = page(&client, &thread, EntryCursor::After { seq: expected[3] }, 2).await;
    assert_eq!(seqs(&tail.0), expected[4..6]);
    assert!(!tail.1);
    assert_eq!(
        tail.2
            .iter()
            .map(|turn| turn.id.clone())
            .collect::<Vec<_>>(),
        vec![turns[2].id.clone()]
    );
    assert!(
        tail.2
            .iter()
            .all(|turn| turn.status == TurnStatus::Completed)
    );

    let empty = page(&client, &thread, EntryCursor::After { seq: expected[5] }, 2).await;
    assert_eq!(empty.0.len(), 0);
    assert_eq!(empty.2.len(), 0);
    assert!(!empty.1);
    server.shutdown().await;
}

#[tokio::test]
async fn tool_call_updates_upsert_in_place() {
    let daemon = Daemon::new(&echo_harness(""));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work");
    let (server, client) = daemon.start().await;
    let thread = launch(&client, &work).await;
    let turn = send_turn(&client, &thread, "tool", Vec::new()).await;
    assert_eq!(
        completed_answer_from(wait_turn(&client, &thread, &turn.id, 20_000).await),
        "echo: tool"
    );
    let all = entries(&client, &thread).await;
    assert_eq!(all.len(), 4, "prompt, two tools, and answer");
    let tools: Vec<(&Entry, &ToolCall)> = all
        .iter()
        .filter_map(|entry| match &entry.data {
            EntryData::Tool(call) => Some((entry, call)),
            _ => None,
        })
        .collect();
    assert_eq!(
        tools.len(),
        2,
        "tool updates must replace, not duplicate entries"
    );
    let (first_entry, first) = tools[0];
    assert_eq!(first_entry.turn_id.as_ref(), Some(&turn.id));
    assert_eq!(first.title, "echo hi");
    assert_eq!(first.kind, ToolKind::Bash);
    assert_eq!(first.status, ToolStatus::Completed);
    assert_eq!(first.command.as_deref(), Some("echo hi"));
    assert_eq!(first.output.as_deref(), Some("hi"));
    assert!(!first.truncated);
    let (second_entry, second) = tools[1];
    assert_eq!(second.title, "false");
    assert_eq!(second.status, ToolStatus::Failed);
    assert_eq!(second.output.as_deref(), Some("exit status 1"));
    assert!(first_entry.seq < second_entry.seq);

    let hits = search_scoped(&client, "exit status", Some(thread.clone())).await;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].entry_id, second_entry.id);
    assert_eq!(hits[0].thread_id, thread);
    assert_eq!(hits[0].thread_title, "Test thread");
    server.shutdown().await;
}

#[tokio::test]
async fn fts_search_replaces_terms_filters_threads_and_bounds_snippets() {
    let daemon = Daemon::new(&echo_harness(""));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work");
    let (server, client) = daemon.start().await;
    let thread = launch(&client, &work).await;
    let turn = send_turn(&client, &thread, "search-update", Vec::new()).await;
    assert_eq!(
        completed_answer_from(wait_turn(&client, &thread, &turn.id, 20_000).await),
        "echo: search-update"
    );
    let tool_entry = entries(&client, &thread)
        .await
        .into_iter()
        .find(|entry| matches!(entry.data, EntryData::Tool(_)))
        .expect("updated tool entry");
    let tool = match &tool_entry.data {
        EntryData::Tool(tool) => tool,
        other => panic!("expected tool entry, got {other:?}"),
    };
    assert_eq!(tool.title, "newterm command");
    assert_eq!(tool.command.as_deref(), Some("newterm command"));
    assert_eq!(tool.status, ToolStatus::Completed);

    assert_eq!(search(&client, "oldterm").await, Vec::new());
    let hits = search(&client, "newterm").await;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].entry_id, tool_entry.id);
    assert!(hits[0].snippet.contains("newterm"), "{}", hits[0].snippet);

    let sibling = launch(&client, &work).await;
    assert_eq!(
        completed_answer(&client, &sibling, "newterm sibling").await,
        "echo: newterm sibling"
    );
    let all_hits = search(&client, "newterm").await;
    assert!(all_hits.iter().any(|hit| hit.thread_id == thread));
    assert!(all_hits.iter().any(|hit| hit.thread_id == sibling));
    let first_hits = search_scoped(&client, "newterm", Some(thread.clone())).await;
    assert_eq!(first_hits.len(), 1);
    assert_eq!(first_hits[0].entry_id, tool_entry.id);
    let sibling_hits = search_scoped(&client, "newterm", Some(sibling.clone())).await;
    assert_ne!(sibling_hits.len(), 0);
    assert!(sibling_hits.iter().all(|hit| hit.thread_id == sibling));

    let long_thread = launch(&client, &work).await;
    let long = format!("needle {}", "x".repeat(300));
    assert_eq!(
        completed_answer(&client, &long_thread, &long).await,
        format!("echo: {long}")
    );
    let long_hits = search_scoped(&client, "needle", Some(long_thread)).await;
    let prompt_hit = long_hits
        .iter()
        .find(|hit| hit.snippet.starts_with("needle "))
        .expect("prompt excerpt");
    assert!(prompt_hit.snippet.ends_with('…'));
    assert_eq!(prompt_hit.snippet.chars().count(), 161);
    assert!(
        long_hits
            .iter()
            .all(|hit| hit.snippet.chars().count() <= 161)
    );
    server.shutdown().await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one paging fixture covers Latest, Before, After, empty, and entryless-only threads"
)]
async fn entryless_turns_have_deterministic_disjoint_page_ownership() {
    let daemon = Daemon::new(&echo_harness(""));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work");
    let (server, client) = daemon.start().await;
    let thread = launch(&client, &work).await;
    let database = daemon.state.join("test/viz.sqlite");
    let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", database.display()))
        .await
        .expect("open raw database");
    let leading = TurnId::new();
    insert_turn(&pool, &leading, &thread, "interrupted", "leading").await;
    let first = send_turn(&client, &thread, "first entry", Vec::new()).await;
    assert_eq!(
        completed_answer_from(wait_turn(&client, &thread, &first.id, 20_000).await),
        "echo: first entry"
    );
    let failed = TurnId::new();
    let cancelled = TurnId::new();
    insert_turn(&pool, &failed, &thread, "failed", "failed between").await;
    insert_turn(&pool, &cancelled, &thread, "cancelled", "cancelled between").await;
    let second = send_turn(&client, &thread, "second entry", Vec::new()).await;
    assert_eq!(
        completed_answer_from(wait_turn(&client, &thread, &second.id, 20_000).await),
        "echo: second entry"
    );
    let trailing = TurnId::new();
    insert_turn(&pool, &trailing, &thread, "failed", "trailing").await;

    let (all_entries, _, latest_all) = page(&client, &thread, EntryCursor::Latest, 200).await;
    assert_eq!(
        latest_all
            .iter()
            .map(|turn| turn.id.clone())
            .collect::<Vec<_>>(),
        vec![
            leading.clone(),
            first.id.clone(),
            failed.clone(),
            cancelled.clone(),
            second.id.clone(),
            trailing.clone()
        ],
        "latest full page owns every turn in sequence order"
    );
    let first_seq = all_entries
        .iter()
        .find(
            |entry| matches!(&entry.data, EntryData::Prompt { text, .. } if text == "first entry"),
        )
        .expect("first prompt")
        .seq;
    let second_seq = all_entries
        .iter()
        .find(
            |entry| matches!(&entry.data, EntryData::Prompt { text, .. } if text == "second entry"),
        )
        .expect("second prompt")
        .seq;

    let (entries, _, latest_tail) = page(&client, &thread, EntryCursor::Latest, 2).await;
    assert_eq!(
        entries.iter().map(|entry| entry.seq).collect::<Vec<_>>(),
        vec![second_seq, second_seq + 1]
    );
    assert_eq!(
        latest_tail
            .iter()
            .map(|turn| turn.id.clone())
            .collect::<Vec<_>>(),
        vec![
            failed.clone(),
            cancelled.clone(),
            second.id.clone(),
            trailing.clone()
        ],
        "latest page owns middle entryless turns before its bearing turn plus trailing turns"
    );

    let (older_entries, _, older_turns) =
        page(&client, &thread, EntryCursor::Before { seq: second_seq }, 2).await;
    assert_eq!(
        older_entries
            .iter()
            .map(|entry| entry.seq)
            .collect::<Vec<_>>(),
        vec![first_seq, first_seq + 1]
    );
    assert_eq!(
        older_turns
            .iter()
            .map(|turn| turn.id.clone())
            .collect::<Vec<_>>(),
        vec![leading.clone(), first.id.clone()],
        "before page owns leading entryless turns and does not duplicate newer ones"
    );
    let (empty_entries, _, empty_turns) =
        page(&client, &thread, EntryCursor::Before { seq: first_seq }, 2).await;
    assert_eq!(empty_entries, Vec::<Entry>::new());
    assert_eq!(empty_turns, Vec::<TurnSummary>::new());

    let mut cursor = 0;
    let mut forward_entries = Vec::new();
    let mut forward_turns = Vec::new();
    let mut forward_pages = Vec::new();
    loop {
        let (page_entries, has_more, page_turns) =
            page(&client, &thread, EntryCursor::After { seq: cursor }, 2).await;
        for entry in &page_entries {
            forward_entries.push(entry.seq);
        }
        for turn in &page_turns {
            forward_turns.push(turn.id.clone());
        }
        let page_trailing = page_turns.iter().any(|turn| turn.id == trailing);
        forward_pages.push(page_trailing);
        if !has_more {
            break;
        }
        cursor = page_entries
            .last()
            .expect("non-final forward page has entries")
            .seq;
    }
    assert_eq!(
        forward_entries,
        vec![first_seq, first_seq + 1, second_seq, second_seq + 1],
        "forward paging reads every entry once"
    );
    assert_eq!(
        forward_turns,
        vec![
            leading.clone(),
            first.id.clone(),
            failed.clone(),
            cancelled.clone(),
            second.id.clone(),
            trailing.clone()
        ],
        "forward traversal from After(0) includes every entryless turn without duplicates"
    );
    assert_eq!(
        forward_pages,
        vec![false, true],
        "only the final forward page owns trailing entryless turns"
    );

    let empty_thread = launch(&client, &work).await;
    let (empty_entries, _, empty_turns) =
        page(&client, &empty_thread, EntryCursor::Latest, 10).await;
    assert_eq!(empty_entries, Vec::<Entry>::new());
    assert_eq!(empty_turns, Vec::<TurnSummary>::new());
    let (_, _, before_turns) =
        page(&client, &empty_thread, EntryCursor::Before { seq: 100 }, 10).await;
    assert_eq!(before_turns, Vec::<TurnSummary>::new());
    let (_, _, after_turns) = page(&client, &empty_thread, EntryCursor::After { seq: 0 }, 10).await;
    assert_eq!(after_turns, Vec::<TurnSummary>::new());

    let entryless_thread = launch(&client, &work).await;
    let only_failed = TurnId::new();
    let only_interrupted = TurnId::new();
    insert_turn(
        &pool,
        &only_failed,
        &entryless_thread,
        "failed",
        "only failed",
    )
    .await;
    insert_turn(
        &pool,
        &only_interrupted,
        &entryless_thread,
        "interrupted",
        "only interrupted",
    )
    .await;
    let (latest_entries, _, latest_turns) =
        page(&client, &entryless_thread, EntryCursor::Latest, 10).await;
    assert_eq!(latest_entries, Vec::<Entry>::new());
    assert_eq!(
        latest_turns
            .iter()
            .map(|turn| turn.id.clone())
            .collect::<Vec<_>>(),
        vec![only_failed.clone(), only_interrupted.clone()]
    );
    let (_, _, before_turns) = page(
        &client,
        &entryless_thread,
        EntryCursor::Before { seq: 100 },
        10,
    )
    .await;
    assert_eq!(before_turns, Vec::<TurnSummary>::new());
    let (_, _, after_turns) = page(
        &client,
        &entryless_thread,
        EntryCursor::After { seq: 0 },
        10,
    )
    .await;
    assert_eq!(
        after_turns
            .iter()
            .map(|turn| turn.id.clone())
            .collect::<Vec<_>>(),
        vec![only_failed, only_interrupted],
        "forward paging from the beginning includes entryless turns"
    );
    pool.close().await;
    server.shutdown().await;
}

#[tokio::test]
async fn plan_updates_persist_as_one_first_class_entry_per_turn() {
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
    let turn = send_turn(&client, &thread, "plan", Vec::new()).await;
    assert_eq!(
        completed_answer_from(wait_turn(&client, &thread, &turn.id, 20_000).await),
        "echo: plan"
    );

    let entries = entries(&client, &thread).await;
    let plans: Vec<_> = entries
        .iter()
        .filter_map(|entry| match &entry.data {
            EntryData::Plan { entries } => Some((entry.id.clone(), entries.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(plans.len(), 1, "one plan entry per turn: {entries:?}");
    let expected = vec![
        PlanEntry {
            content: "inspect".to_owned(),
            priority: PlanPriority::High,
            status: PlanStatus::Completed,
        },
        PlanEntry {
            content: "ship".to_owned(),
            priority: PlanPriority::Low,
            status: PlanStatus::Completed,
        },
    ];
    assert_eq!(plans[0].1, expected);
    assert!(
        entries
            .iter()
            .all(|entry| !matches!(&entry.data, EntryData::Tool(call) if call.title == "Plan")),
        "plan must not be stored as a stringified tool call: {entries:?}"
    );

    let mut plan_upserts = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let event = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("plan events before timeout")
            .expect("events open");
        match &event {
            Event::Thread {
                thread_id,
                change: ThreadEvent::EntryUpserted { entry },
                ..
            } if thread_id == &thread && matches!(entry.data, EntryData::Plan { .. }) => {
                plan_upserts.push(entry.id.clone());
            }
            Event::Thread {
                thread_id,
                change: ThreadEvent::TurnUpserted { turn: finished },
                ..
            } if thread_id == &thread
                && finished.id == turn.id
                && finished.status == TurnStatus::Completed =>
            {
                break;
            }
            _ => {}
        }
    }
    assert_eq!(
        plan_upserts.len(),
        2,
        "both plan updates emit EntryUpserted: {plan_upserts:?}"
    );
    assert_eq!(plan_upserts[0], plan_upserts[1], "plan reuses its entry id");
    assert_eq!(plan_upserts[0], plans[0].0);

    let interleaved = send_turn(&client, &thread, "plan-interleave", Vec::new()).await;
    let interleaved_outcome = wait_turn(&client, &thread, &interleaved.id, 20_000).await;
    assert!(
        matches!(
            interleaved_outcome,
            WaitOutcome::Completed {
                status: TurnOutcome::Completed,
                ..
            }
        ),
        "{interleaved_outcome:?}"
    );
    let interleaved_entries_all = common::entries(&client, &thread).await;
    let interleaved_entries: Vec<_> = interleaved_entries_all
        .iter()
        .filter(|entry| entry.turn_id.as_ref() == Some(&interleaved.id))
        .collect();
    let before = interleaved_entries
        .iter()
        .find_map(|entry| match &entry.data {
            EntryData::Text { text } if text == "before" => Some(*entry),
            _ => None,
        })
        .expect("text before plan");
    let after = interleaved_entries
        .iter()
        .find_map(|entry| match &entry.data {
            EntryData::Text { text } if text.starts_with("after") => Some(*entry),
            _ => None,
        })
        .expect("text after plan");
    let interleaved_plan = interleaved_entries
        .iter()
        .find_map(|entry| match &entry.data {
            EntryData::Plan { .. } => Some(*entry),
            _ => None,
        })
        .expect("interleaved plan entry");
    assert_ne!(
        before.id, after.id,
        "plan update starts a distinct text block entry"
    );
    assert_ne!(interleaved_plan.id, plans[0].0);
    assert!(
        before.seq < interleaved_plan.seq && interleaved_plan.seq < after.seq,
        "plan sits between the two text entries"
    );

    let empty_turn = send_turn(&client, &thread, "empty-plan", Vec::new()).await;
    assert_eq!(
        completed_answer_from(wait_turn(&client, &thread, &empty_turn.id, 20_000).await),
        "echo: empty-plan"
    );
    let final_entries = common::entries(&client, &thread).await;
    let empty_plan = final_entries
        .iter()
        .find_map(|entry| match &entry.data {
            EntryData::Plan { entries } if entry.turn_id.as_ref() == Some(&empty_turn.id) => {
                Some((entry.id.clone(), entries.clone()))
            }
            _ => None,
        })
        .expect("empty plan entry is preserved");
    assert_eq!(empty_plan.1, Vec::<PlanEntry>::new());
    assert_ne!(empty_plan.0, plans[0].0);
    assert_ne!(empty_plan.0, interleaved_plan.id);
    let plan_count = final_entries
        .iter()
        .filter(|entry| matches!(&entry.data, EntryData::Plan { .. }))
        .count();
    assert_eq!(
        plan_count, 3,
        "each turn owns its own plan entry, even with an empty plan"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn prefix_search_matches_and_snippets_center_on_the_match() {
    let daemon = Daemon::new(&echo_harness(""));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work");
    let (server, client) = daemon.start().await;

    let prefix_thread = launch(&client, &work).await;
    assert_eq!(
        completed_answer(&client, &prefix_thread, "hello").await,
        "echo: hello"
    );
    let prefix_hits = search_scoped(&client, "hel", Some(prefix_thread)).await;
    assert!(
        prefix_hits.iter().any(|hit| hit.snippet.contains("hello")),
        "the final FTS term matches by prefix: {prefix_hits:?}"
    );

    let long_thread = launch(&client, &work).await;
    let long = format!("{} needle {}", "a".repeat(300), "b".repeat(300));
    assert_eq!(
        completed_answer(&client, &long_thread, &long).await,
        format!("echo: {long}")
    );
    let long_hits = search_scoped(&client, "need", Some(long_thread)).await;
    assert_ne!(long_hits.len(), 0);
    for hit in &long_hits {
        assert!(
            hit.snippet.contains("needle"),
            "snippet centers on the matching term: {}",
            hit.snippet
        );
        assert!(hit.snippet.chars().count() <= 161, "{}", hit.snippet);
    }
    assert!(
        long_hits
            .iter()
            .any(|hit| hit.snippet.starts_with('…') && hit.snippet.ends_with('…')),
        "a mid-text match is windowed on both sides: {long_hits:?}"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn completed_turn_marks_thread_unread() {
    let daemon = Daemon::new(&echo_harness(""));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work");
    let (server, client) = daemon.start().await;
    let thread = launch(&client, &work).await;
    assert!(!thread_detail(&client, &thread).await.summary.unread);
    let turn = send_turn(&client, &thread, "background completion", Vec::new()).await;
    assert_eq!(
        completed_answer_from(wait_turn(&client, &thread, &turn.id, 20_000).await),
        "echo: background completion"
    );
    assert!(
        thread_detail(&client, &thread).await.summary.unread,
        "turn completion sets the unread flag"
    );
    server.shutdown().await;
}
