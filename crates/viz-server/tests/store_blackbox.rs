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
    Daemon, completed_answer, completed_answer_from, echo_harness, entries, launch, rpc_err,
    rpc_ok, send, send_turn, send_with, thread_detail, wait_turn, wait_until,
};
use viz_protocol::{
    AttachmentData, AttachmentInput, EntryCursor, EntryData, ErrorCode, OptionValue, Patch,
    PermissionPolicy, Request, Response, SearchHit, ThreadId, ThreadStatus, TurnOutcome,
    TurnStatus, WaitOutcome, WorktreeMode,
};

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
        Request::AttachmentGet {
            thread_id: id.clone(),
            digest: digest.to_owned(),
        },
    )
    .await
    {
        Response::Attachment(data) => data,
        other => panic!("expected attachment: {other:?}"),
    }
}

async fn search(client: &viz_rpc::Client, query: &str) -> Vec<SearchHit> {
    match rpc_ok(
        client,
        Request::Search {
            query: query.to_owned(),
            thread_id: None,
            limit: Some(50),
        },
    )
    .await
    {
        Response::SearchHits { hits } => hits,
        other => panic!("expected search hits: {other:?}"),
    }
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
        Request::ThreadSend {
            id: thread.clone(),
            text: "NO_REPLY".to_owned(),
            attachments: vec![AttachmentInput {
                name: "bad.txt".to_owned(),
                mime: "text/plain".to_owned(),
                data_base64: "not base64!".to_owned(),
            }],
        },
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
        Request::ThreadSend {
            id: thread.clone(),
            text: "NO_REPLY".to_owned(),
            attachments: vec![AttachmentInput {
                name: "big.bin".to_owned(),
                mime: "application/octet-stream".to_owned(),
                data_base64: "A".repeat(max_encoded + 1),
            }],
        },
    )
    .await;
    assert!(matches!(
        oversized.code,
        ErrorCode::InvalidInput | ErrorCode::Conflict
    ));
    assert!(oversized.message.contains("exceeds"), "{oversized}");

    let over = rpc_err(
        &client,
        Request::ThreadSend {
            id: thread.clone(),
            text: "NO_REPLY".to_owned(),
            attachments: vec![attachment(
                "over.bin",
                "application/octet-stream",
                &vec![b'a'; cap + 1],
            )],
        },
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
    let request = Request::ThreadLaunch {
        cwd: work.to_string_lossy().into_owned(),
        parent: None,
        thread_id: Some(candidate.clone()),
        turn_id: Some(existing_turn.id.clone()),
        title: Some("Rollback".to_owned()),
        worktree_branch: None,
        harness: Some("echo".to_owned()),
        model: None,
        options: BTreeMap::new(),
        permissions: None,
        prompt: Some("rollback".to_owned()),
        attachments: vec![attachment("note.txt", "text/plain", b"hello")],
    };
    let error = rpc_err(&client, request).await;
    assert_eq!(error.code, ErrorCode::Internal);
    let missing = rpc_err(
        &client,
        Request::ThreadGet {
            id: candidate.clone(),
        },
    )
    .await;
    assert_eq!(missing.code, ErrorCode::NotFound);

    let retry = rpc_ok(
        &client,
        Request::ThreadLaunch {
            cwd: work.to_string_lossy().into_owned(),
            parent: None,
            thread_id: Some(candidate.clone()),
            turn_id: None,
            title: Some("Rolled back".to_owned()),
            worktree_branch: None,
            harness: Some("echo".to_owned()),
            model: None,
            options: BTreeMap::new(),
            permissions: None,
            prompt: Some("ok".to_owned()),
            attachments: Vec::new(),
        },
    )
    .await;
    let Response::Thread(detail) = retry else {
        panic!("expected thread");
    };
    assert_eq!(detail.summary.id, candidate);
    let retry_turn = send(&client, &candidate, "after rollback").await;
    assert_eq!(
        completed_answer_from(wait_turn(&client, &candidate, &retry_turn, 20_000).await),
        "echo: after rollback"
    );

    let invalid_candidate = ThreadId::new();
    let error = rpc_err(
        &client,
        Request::ThreadLaunch {
            cwd: work.to_string_lossy().into_owned(),
            parent: None,
            thread_id: Some(invalid_candidate.clone()),
            turn_id: None,
            title: Some("Invalid".to_owned()),
            worktree_branch: None,
            harness: Some("echo".to_owned()),
            model: None,
            options: BTreeMap::new(),
            permissions: None,
            prompt: Some("bad".to_owned()),
            attachments: vec![AttachmentInput {
                name: "bad.txt".to_owned(),
                mime: "text/plain".to_owned(),
                data_base64: "not base64!".to_owned(),
            }],
        },
    )
    .await;
    assert_eq!(error.code, ErrorCode::InvalidInput);
    let missing = rpc_err(
        &client,
        Request::ThreadGet {
            id: invalid_candidate,
        },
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
    let request = |index: usize| Request::AgentSpawn {
        parent_id: parent.clone(),
        prompt: format!("winner task {index}"),
        title: Some("Winner".to_owned()),
        env: None,
        worktree: WorktreeMode::Inherit,
        harness: Some("echo".to_owned()),
        model: None,
        dedup_key: Some("race-key".to_owned()),
    };
    let left_client = daemon.connect().await;
    let right_client = daemon.connect().await;
    let (left, right) = tokio::join!(left_client.call(request(1)), right_client.call(request(2)),);
    let mut winners = Vec::new();
    let results: [Result<Response, viz_rpc::Error>; 2] = (left, right).into();
    for result in results {
        match result {
            Ok(Response::Child(child)) => winners.push(child.child.thread_id),
            Ok(other) => panic!("unexpected response: {other:?}"),
            Err(viz_rpc::Error::Rpc(error)) => assert_eq!(error.code, ErrorCode::Conflict),
            Err(error) => panic!("unexpected transport error: {error:?}"),
        }
    }
    assert_ne!(winners.len(), 0, "one concurrent spawn must win");
    assert!(winners.iter().all(|id| id == &winners[0]));
    let child = winners[0].clone();
    let response = match rpc_ok(
        &client,
        Request::AgentList {
            parent_id: parent.clone(),
        },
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
    server.shutdown().await;
}

async fn wait_outcome_thread(client: &viz_rpc::Client, id: &ThreadId) -> WaitOutcome {
    match rpc_ok(
        client,
        Request::ThreadWait {
            id: id.clone(),
            timeout_ms: Some(20_000),
        },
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
        Request::AgentSpawn {
            parent_id: parent.clone(),
            prompt: "child task".to_owned(),
            title: Some("Child".to_owned()),
            env: None,
            worktree: WorktreeMode::Inherit,
            harness: Some("echo".to_owned()),
            model: None,
            dedup_key: None,
        },
    )
    .await
    else {
        panic!("expected child");
    };
    let child_id = child.child.thread_id;
    let _ = completed_answer_from(wait_outcome_thread(&client, &child_id).await);

    let Response::ThreadDeleted(outcome) =
        rpc_ok(&client, Request::ThreadDelete { id: parent.clone() }).await
    else {
        panic!("expected delete outcome");
    };
    assert_eq!(outcome, viz_protocol::ThreadDeleted::NoWorktree);
    assert_eq!(
        rpc_err(&client, Request::ThreadGet { id: parent.clone() })
            .await
            .code,
        ErrorCode::NotFound
    );
    assert_eq!(
        rpc_err(
            &client,
            Request::ThreadEntries {
                id: parent.clone(),
                cursor: EntryCursor::Latest,
                limit: Some(10),
            }
        )
        .await
        .code,
        ErrorCode::NotFound
    );
    assert_eq!(
        rpc_err(
            &client,
            Request::AttachmentGet {
                thread_id: parent.clone(),
                digest,
            }
        )
        .await
        .code,
        ErrorCode::NotFound
    );
    assert_eq!(
        rpc_err(
            &client,
            Request::AgentList {
                parent_id: parent.clone(),
            }
        )
        .await
        .code,
        ErrorCode::NotFound
    );
    assert_eq!(search(&client, "cascade").await, Vec::new());
    let orphan = thread_detail(&client, &child_id).await;
    assert_eq!(orphan.summary.id, child_id);
    assert!(matches!(
        rpc_err(&client, Request::AgentList { parent_id: parent })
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
        Request::ThreadWaitTurn {
            id: thread_b.clone(),
            turn_id: turn_a.id.clone(),
            timeout_ms: Some(5_000),
        },
    )
    .await;
    assert_eq!(wait_error.code, ErrorCode::NotFound);
    let cancel_error = rpc_err(
        &client,
        Request::ThreadCancelQueued {
            id: thread_b.clone(),
            turn_id: turn_a.id.clone(),
        },
    )
    .await;
    assert_eq!(cancel_error.code, ErrorCode::NotFound);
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
async fn fifo_queue_single_running_and_queued_cancellation() {
    let daemon = Daemon::new(&echo_harness(""));
    let work = daemon.root.join("work");
    fs::create_dir(&work).expect("work");
    let (server, client) = daemon.start().await;
    let thread = launch(&client, &work).await;
    let gate = daemon.root.join("fifo-gate");
    let started = daemon.root.join("fifo-gate.started");
    let first = send_turn(
        &client,
        &thread,
        &format!("hold {}", gate.display()),
        Vec::new(),
    )
    .await;
    wait_until(Duration::from_secs(10), || {
        let started = started.clone();
        async move { started.exists() }
    })
    .await;
    let second = send_turn(&client, &thread, "second", Vec::new()).await;
    let third = send_turn(&client, &thread, "third", Vec::new()).await;
    let fourth = send_turn(&client, &thread, "fourth", Vec::new()).await;
    assert_eq!(first.status, TurnStatus::Queued);
    assert_eq!(second.status, TurnStatus::Queued);
    assert_eq!(third.status, TurnStatus::Queued);
    assert_eq!(fourth.status, TurnStatus::Queued);

    let detail = thread_detail(&client, &thread).await;
    assert_eq!(detail.summary.status, ThreadStatus::Working);
    assert_eq!(
        detail.running_turn.as_ref().map(|turn| turn.id.clone()),
        Some(first.id.clone())
    );
    assert_eq!(
        detail
            .queued_turns
            .iter()
            .map(|turn| turn.id.clone())
            .collect::<Vec<_>>(),
        vec![second.id.clone(), third.id.clone(), fourth.id.clone()]
    );
    rpc_ok(
        &client,
        Request::ThreadCancelQueued {
            id: thread.clone(),
            turn_id: third.id.clone(),
        },
    )
    .await;
    let detail = thread_detail(&client, &thread).await;
    assert_eq!(
        detail
            .queued_turns
            .iter()
            .map(|turn| turn.id.clone())
            .collect::<Vec<_>>(),
        vec![second.id.clone(), fourth.id.clone()]
    );

    fs::write(&gate, "go").expect("release gate");
    assert_eq!(
        completed_answer_from(wait_turn(&client, &thread, &first.id, 20_000).await),
        format!("echo: hold {}", gate.display())
    );
    assert_eq!(
        completed_answer_from(wait_turn(&client, &thread, &second.id, 20_000).await),
        "echo: second"
    );
    let cancelled = wait_turn(&client, &thread, &third.id, 5_000).await;
    assert_eq!(
        cancelled,
        WaitOutcome::Completed {
            status: TurnOutcome::Cancelled,
            answer: None,
            error: None,
        }
    );
    assert_eq!(
        completed_answer_from(wait_turn(&client, &thread, &fourth.id, 20_000).await),
        "echo: fourth"
    );
    let detail = thread_detail(&client, &thread).await;
    assert_eq!(detail.summary.status, ThreadStatus::Idle);
    assert!(detail.running_turn.is_none());
    assert_eq!(detail.queued_turns.len(), 0);
    let prompts: Vec<String> = entries(&client, &thread)
        .await
        .into_iter()
        .filter_map(|entry| match entry.data {
            EntryData::Prompt { text, .. } => Some(text),
            _ => None,
        })
        .collect();
    assert_eq!(
        prompts,
        vec![
            format!("hold {}", gate.display()),
            "second".to_owned(),
            "fourth".to_owned(),
        ],
        "queued cancellation must not start or reorder turns"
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

    rpc_ok(&client, Request::ThreadDelete { id: doomed.clone() }).await;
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
    assert_eq!(initial.permissions, PermissionPolicy::Ask);
    tokio::time::sleep(Duration::from_millis(20)).await;

    let response = rpc_ok(
        &client,
        Request::ThreadUpdate {
            id: thread.clone(),
            title: None,
            archived: None,
            unread: Some(true),
            harness: Patch::Unchanged,
            model: Patch::Unchanged,
            options: None,
            permissions: None,
        },
    )
    .await;
    let Response::Thread(unread) = response else {
        panic!("expected update result");
    };
    assert!(unread.summary.unread);
    assert_eq!(unread.summary.updated_at, initial.summary.updated_at);

    let response = rpc_ok(
        &client,
        Request::ThreadUpdate {
            id: thread.clone(),
            title: None,
            archived: None,
            unread: None,
            harness: Patch::Unchanged,
            model: Patch::Unchanged,
            options: None,
            permissions: None,
        },
    )
    .await;
    let Response::Thread(empty) = response else {
        panic!("expected update result");
    };
    assert_eq!(empty.summary.updated_at, initial.summary.updated_at);

    tokio::time::sleep(Duration::from_millis(20)).await;
    let options = BTreeMap::from([("speed".to_owned(), OptionValue::Select("fast".to_owned()))]);
    let response = rpc_ok(
        &client,
        Request::ThreadUpdate {
            id: thread.clone(),
            title: Some("Patched".to_owned()),
            archived: Some(true),
            unread: Some(true),
            harness: Patch::Clear,
            model: Patch::Set("deep".to_owned()),
            options: Some(options.clone()),
            permissions: Some(PermissionPolicy::Allow),
        },
    )
    .await;
    let Response::Thread(patched) = response else {
        panic!("expected update result");
    };
    assert_eq!(patched.summary.title, "Patched");
    assert!(patched.summary.archived);
    assert!(patched.summary.unread);
    assert_eq!(patched.summary.harness, None);
    assert_eq!(patched.summary.model.as_deref(), Some("deep"));
    assert_eq!(patched.options, options);
    assert_eq!(patched.permissions, PermissionPolicy::Allow);
    assert!(patched.summary.updated_at > initial.summary.updated_at);

    let response = rpc_ok(
        &client,
        Request::ThreadUpdate {
            id: thread.clone(),
            title: Some("Again".to_owned()),
            archived: None,
            unread: None,
            harness: Patch::Unchanged,
            model: Patch::Unchanged,
            options: None,
            permissions: None,
        },
    )
    .await;
    let Response::Thread(again) = response else {
        panic!("expected update result");
    };
    assert_eq!(again.summary.title, "Again");
    assert_eq!(again.summary.model.as_deref(), Some("deep"));
    assert_eq!(again.options, options);
    assert_eq!(again.permissions, PermissionPolicy::Allow);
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
            Request::ThreadEntries {
                id: thread.clone(),
                cursor: EntryCursor::Latest,
                limit: Some(limit),
            },
        )
        .await;
        assert_eq!(error.code, ErrorCode::InvalidInput);
        let error = rpc_err(
            &client,
            Request::Search {
                query: "needle".to_owned(),
                thread_id: None,
                limit: Some(limit),
            },
        )
        .await;
        assert_eq!(error.code, ErrorCode::InvalidInput);
    }
    let response = rpc_ok(
        &client,
        Request::ThreadEntries {
            id: thread.clone(),
            cursor: EntryCursor::Latest,
            limit: Some(200),
        },
    )
    .await;
    assert!(matches!(response, Response::Entries { .. }));
    let response = rpc_ok(
        &client,
        Request::Search {
            query: "needle".to_owned(),
            thread_id: Some(thread),
            limit: Some(200),
        },
    )
    .await;
    assert!(matches!(response, Response::SearchHits { .. }));
    server.shutdown().await;
}
