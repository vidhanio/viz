//! Blobs, attachments, durable receipts, deleted-target replay and expiry, blob
//! and scratch GC, drafts, file previews, and exclusive state ownership.

#![expect(
    clippy::too_many_lines,
    reason = "each test is one end-to-end workflow whose steps read in order; \
              splitting a scenario across helpers hides the sequence it proves"
)]

use crate::support::*;

#[tokio::test]
async fn keyed_submissions_replay_across_daemon_restart() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;

    let result = time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let key = IdempotencyKey::generate();
        let launch = LaunchThread {
            identity: LaunchIdentity::keyed(key.clone()),
            prompt: Some(Prompt::new("first prompt")),
            ..LaunchThread::default()
        };
        let (launched, replayed) =
            tokio::try_join!(client.request(&launch), client.request(&launch))?;
        ensure!(replayed == launched, "two launches committed under one key");
        let thread = launched.thread;
        let run = launched.run.context("launch did not create a run")?;
        let answer = wait_answer(&client, thread, run).await?;
        ensure!(answer == "echo: first prompt", "{answer:?}");

        let input = SendInput {
            thread,
            prompt: Some(Prompt::new("second prompt")),
            request_id: Some(IdempotencyKey::generate()),
        };
        ensure!(
            client
                .request(&SendInput {
                    request_id: Some(key),
                    ..input.clone()
                })
                .await
                .is_err(),
            "a launch's key was accepted for a send"
        );
        let sent = client.request(&input).await?;
        ensure!(
            client.request(&input).await? == sent,
            "retry enqueued a second send"
        );
        ensure!(wait_answer(&client, thread, sent.run).await? == "echo: second prompt");

        stop(&mut server).await?;
        server = daemon.spawn()?;
        let client = connect(&mut server, &endpoint).await?;
        ensure!(
            client.request(&launch).await? == launched,
            "launch idempotency lost after restart"
        );
        ensure!(
            client.request(&input).await? == sent,
            "send idempotency lost after restart"
        );

        check_request_namespaces(&daemon.endpoint(), &launch, launched).await
    })
    .await;
    stop(&mut server).await?;
    result.context("keyed submission idempotency test timed out")?
}

/// A keyed launch's receipt outlives its deleted thread: retrying the same
/// request replays the original launch without creating another thread, a
/// changed request under the same key is a conflict, and a receipt older than
/// 14 days is pruned so its key is forgotten.
#[tokio::test]
async fn deleted_target_receipt_replays_and_expires_after_fourteen_days() -> Result<()> {
    use viz_client::protocol::ThreadDeleted;

    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;

    let result = time::timeout(Duration::from_secs(60), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let key = IdempotencyKey::generate();
        let launch = LaunchThread {
            identity: LaunchIdentity::keyed(key.clone()),
            title: Some("receipted".to_owned()),
            prompt: Some(Prompt::new("first prompt")),
            ..LaunchThread::default()
        };
        let launched = client.request(&launch).await?;
        let thread = launched.thread;
        let run = launched.run.context("launch did not create a run")?;
        ensure!(wait_answer(&client, thread, run).await? == "echo: first prompt");

        let deleted = client
            .request(&DeleteThread {
                thread,
                remove_worktree: false,
            })
            .await?;
        ensure!(
            deleted == ThreadDeleted::Kept,
            "unexpected deletion: {deleted:?}"
        );

        let replayed = client.request(&launch).await?;
        ensure!(
            replayed == launched,
            "a deleted thread's keyed launch did not replay its receipt: \
             {replayed:?} != {launched:?}"
        );
        let listed = client.request(&ListThreads::default()).await?;
        ensure!(
            listed.threads.is_empty(),
            "replaying a receipt recreated a thread: {:?}",
            listed.threads
        );

        let reused = LaunchThread {
            title: Some("mutated".to_owned()),
            ..launch.clone()
        };
        ensure!(
            matches!(
                client.request(&reused).await,
                Err(Error::Rpc {
                    code: ErrorCode::INVALID_PARAMS,
                    ..
                })
            ),
            "a receipt key was accepted for different parameters"
        );

        let other = client.request(&LaunchThread::default()).await?.thread;
        let reused_command = SendInput {
            thread: other,
            prompt: Some(Prompt::new("different command")),
            request_id: Some(key),
        };
        ensure!(
            matches!(
                client.request(&reused_command).await,
                Err(Error::Rpc {
                    code: ErrorCode::INVALID_PARAMS,
                    ..
                })
            ),
            "a launch receipt key was accepted for a send"
        );

        drop(client);
        stop(&mut server).await?;

        let fifteen_days_ago = unix_ms() - 15 * 24 * 60 * 60 * 1000;
        {
            use sqlx::Connection as _;
            let url = format!("sqlite://{}", daemon.database.display());
            let mut db = sqlx::SqliteConnection::connect(&url).await?;
            sqlx::query("UPDATE receipts SET created_at = ?1")
                .bind(fifteen_days_ago)
                .execute(&mut db)
                .await?;
        }

        server = daemon.spawn()?;
        let client = connect(&mut server, &endpoint).await?;
        let relaunched = client.request(&launch).await?;
        ensure!(
            relaunched.thread != thread,
            "an expired receipt still replayed the deleted thread"
        );
        let run = relaunched
            .run
            .context("the expired receipt's retry created no run")?;
        ensure!(
            wait_answer(&client, relaunched.thread, run).await? == "echo: first prompt",
            "the expired receipt's retry did not run"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("deleted-target receipt replay test timed out")?
}

/// Saving a file over the transfer cap reports the cap instead of sending the
/// value.
#[tokio::test]
async fn saving_an_oversized_file_reports_the_limit() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let driver = connect(&mut server, &daemon.endpoint()).await?;
        let path = daemon.root.path().join("too-large.bin");
        fs::File::create(&path)?.set_len((limits::ATTACHMENT_TOTAL_BYTES + 1) as u64)?;
        let path = path.to_str().context("non-UTF-8 fixture path")?;
        let client = driver.requests();
        let error = viz_client::content::download_file(&client, None, path, &mut tokio::io::sink())
            .await
            .expect_err("an oversized file was saved");
        ensure!(
            error
                .to_string()
                .contains("file too large to transfer (21 MiB > 20 MiB)"),
            "unexpected save error: {error}"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await;
    stop(&mut server).await?;
    result.context("oversized file test timed out")?
}

/// A blob uploaded with `blob.put` survives daemon restart, can be referenced
/// in a prompt, and reads back identically via `blob.read`.
#[tokio::test]
async fn a_put_blob_round_trips_through_a_prompt_across_restart() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(20), async {
        let endpoint = daemon.endpoint();
        let driver = connect(&mut server, &endpoint).await?;
        let bytes = b"uploaded before restart";
        let requests = driver.requests();
        let blob =
            viz_client::content::put_blob(&requests, "note.txt", "text/plain", bytes).await?;
        drop(driver);
        stop(&mut server).await?;
        server = daemon.spawn()?;

        let driver = connect(&mut server, &endpoint).await?;
        let digest = blob.reference.blob;
        let mut prompt = Prompt::new("read this");
        prompt.append_reference(
            "note.txt",
            PromptRef::Attachment {
                id: digest.clone(),
                name: blob.reference.name,
                mime: blob.reference.mime,
            },
        );
        let launched = driver
            .request(&LaunchThread {
                prompt: Some(prompt),
                ..LaunchThread::default()
            })
            .await?;
        let run = launched.run.context("launch did not create a run")?;
        let answer = wait_answer(&driver, launched.thread, run).await?;
        ensure!(
            answer.contains("read this"),
            "unexpected answer: {answer:?}"
        );
        let requests = driver.requests();
        let download = viz_client::content::read_blob(&requests, &digest, bytes.len()).await?;
        ensure!(download.bytes == bytes);
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("put-blob round-trip test timed out")?
}

/// Mark-and-sweep GC deletes unreferenced blobs (and disk-only orphans) older
/// than one hour, while preserving referenced blobs of any age.
#[tokio::test]
async fn reconcile_gc_sweeps_old_unreferenced_blobs_and_keeps_referenced_ones() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(20), async {
        let endpoint = daemon.endpoint();
        let driver = connect(&mut server, &endpoint).await?;
        let requests = driver.requests();

        let kept_bytes = b"referenced attachment bytes";
        let kept =
            viz_client::content::put_blob(&requests, "kept.txt", "text/plain", kept_bytes).await?;
        let orphan_bytes = b"unreferenced orphan bytes";
        let orphan =
            viz_client::content::put_blob(&requests, "orphan.txt", "text/plain", orphan_bytes)
                .await?;

        let mut prompt = Prompt::new("keep this attachment");
        prompt.append_reference(
            "kept.txt",
            PromptRef::Attachment {
                id: kept.reference.blob.clone(),
                name: kept.reference.name.clone(),
                mime: kept.reference.mime.clone(),
            },
        );
        let launched = driver
            .request(&LaunchThread {
                prompt: Some(prompt),
                ..LaunchThread::default()
            })
            .await?;
        let run = launched.run.context("launch did not create a run")?;
        wait_answer(&driver, launched.thread, run).await?;

        let blobs_root = daemon.database.with_file_name("blobs").join("sha256");
        let kept_id = kept.reference.blob.as_str();
        let orphan_id = orphan.reference.blob.as_str();
        let kept_path = blobs_root.join(&kept_id[..2]).join(kept_id);
        let orphan_path = blobs_root.join(&orphan_id[..2]).join(orphan_id);
        let disk_only_id = "0".repeat(64);
        let disk_only_dir = blobs_root.join("00");
        let disk_only_path = disk_only_dir.join(&disk_only_id);

        drop(driver);
        stop(&mut server).await?;

        // Age both committed blobs and a disk-only orphan past the 1h GC
        // window.
        let two_hours_ago = SystemTime::now() - Duration::from_hours(2);
        fs::create_dir_all(&disk_only_dir)?;
        fs::write(&disk_only_path, b"disk only orphan")?;
        for path in [&kept_path, &orphan_path, &disk_only_path] {
            fs::OpenOptions::new()
                .write(true)
                .open(path)?
                .set_modified(two_hours_ago)?;
        }
        {
            use sqlx::Connection as _;
            let url = format!("sqlite://{}", daemon.database.display());
            let mut db = sqlx::SqliteConnection::connect(&url).await?;
            let old_ms = 1_i64;
            sqlx::query("UPDATE blobs SET created_at = ?1")
                .bind(old_ms)
                .execute(&mut db)
                .await?;
        }

        // Restart triggers startup reconciliation (mark-and-sweep GC).
        server = daemon.spawn()?;
        let driver = connect(&mut server, &endpoint).await?;
        let requests = driver.requests();

        ensure!(
            !orphan_path.exists(),
            "old unreferenced blob file survived GC"
        );
        ensure!(
            !disk_only_path.exists(),
            "old disk-only orphan blob file survived GC"
        );
        ensure!(kept_path.exists(), "referenced blob file was swept by GC");

        let read_orphan =
            viz_client::content::read_blob(&requests, &orphan.reference.blob, orphan_bytes.len())
                .await;
        ensure!(
            matches!(
                read_orphan,
                Err(Error::Rpc {
                    code: ErrorCode::NOT_FOUND,
                    ..
                })
            ),
            "swept blob was still readable: {read_orphan:?}"
        );

        let read_kept =
            viz_client::content::read_blob(&requests, &kept.reference.blob, kept_bytes.len())
                .await?;
        ensure!(
            read_kept.bytes == kept_bytes,
            "referenced blob bytes changed"
        );

        // Re-uploading the previously swept digest works cleanly.
        let reuploaded =
            viz_client::content::put_blob(&requests, "orphan.txt", "text/plain", orphan_bytes)
                .await?;
        ensure!(reuploaded == orphan, "re-uploading swept digest failed");
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("blob mark-and-sweep GC test timed out")?
}

/// Deleting a thread cascades its entries, runs, and drafts, releasing every
/// blob reference they held so GC collects their blobs once old enough.
#[tokio::test]
async fn deleting_a_thread_releases_its_blobs_for_collection() -> Result<()> {
    use viz_client::protocol::{Draft, DraftId, DraftWritten, SaveDraft, ThreadDeleted};

    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(60), async {
        let endpoint = daemon.endpoint();
        let driver = connect(&mut server, &endpoint).await?;
        let requests = driver.requests();

        let prompt_bytes = b"referenced by the launched prompt";
        let prompt_blob =
            viz_client::content::put_blob(&requests, "prompt.txt", "text/plain", prompt_bytes)
                .await?;
        let draft_bytes = b"referenced by the thread's draft";
        let draft_blob =
            viz_client::content::put_blob(&requests, "draft.txt", "text/plain", draft_bytes)
                .await?;

        let mut prompt = Prompt::new("keep this attachment");
        prompt.append_reference(
            "prompt.txt",
            PromptRef::Attachment {
                id: prompt_blob.reference.blob.clone(),
                name: prompt_blob.reference.name.clone(),
                mime: prompt_blob.reference.mime.clone(),
            },
        );
        let launched = driver
            .request(&LaunchThread {
                prompt: Some(prompt),
                ..LaunchThread::default()
            })
            .await?;
        let run = launched.run.context("launch did not create a run")?;
        wait_answer(&driver, launched.thread, run).await?;

        let mut draft_prompt = Prompt::new("draft");
        draft_prompt.append_reference(
            "draft.txt",
            PromptRef::Attachment {
                id: draft_blob.reference.blob.clone(),
                name: draft_blob.reference.name.clone(),
                mime: draft_blob.reference.mime.clone(),
            },
        );
        let written = driver
            .request(&SaveDraft {
                draft: Draft {
                    id: DraftId::for_thread(launched.thread),
                    prompt: draft_prompt,
                    updated_at: 1,
                },
                expected_revision: None,
            })
            .await?;
        ensure!(
            matches!(written, DraftWritten::Saved { .. }),
            "the thread draft was not saved: {written:?}"
        );

        let deleted = driver
            .request(&DeleteThread {
                thread: launched.thread,
                remove_worktree: false,
            })
            .await?;
        ensure!(
            deleted == ThreadDeleted::Kept,
            "unexpected deletion: {deleted:?}"
        );

        drop(driver);
        stop(&mut server).await?;

        let blobs_root = daemon.database.with_file_name("blobs").join("sha256");
        let two_hours_ago = SystemTime::now() - Duration::from_hours(2);
        for blob in [&prompt_blob.reference.blob, &draft_blob.reference.blob] {
            let id = blob.as_str();
            let path = blobs_root.join(&id[..2]).join(id);
            ensure!(
                path.exists(),
                "the blob was missing before GC: {}",
                path.display()
            );
            fs::OpenOptions::new()
                .write(true)
                .open(&path)?
                .set_modified(two_hours_ago)?;
        }
        {
            use sqlx::Connection as _;
            let url = format!("sqlite://{}", daemon.database.display());
            let mut db = sqlx::SqliteConnection::connect(&url).await?;
            let refs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM blob_refs")
                .fetch_one(&mut db)
                .await?;
            ensure!(
                refs == 0,
                "deleting the thread left {refs} blob references behind"
            );
            sqlx::query("UPDATE blobs SET created_at = 1")
                .execute(&mut db)
                .await?;
        }

        server = daemon.spawn()?;
        let driver = connect(&mut server, &endpoint).await?;
        let requests = driver.requests();
        for blob in [&prompt_blob.reference.blob, &draft_blob.reference.blob] {
            let id = blob.as_str();
            let path = blobs_root.join(&id[..2]).join(id);
            let read = viz_client::content::read_blob(&requests, blob, 1024).await;
            ensure!(
                matches!(
                    read,
                    Err(Error::Rpc {
                        code: ErrorCode::NOT_FOUND,
                        ..
                    })
                ),
                "a blob whose thread was deleted remained readable: {read:?}"
            );
            ensure!(
                !path.exists(),
                "GC left the deleted thread's blob file behind: {}",
                path.display()
            );
        }
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("deleted-thread blob GC test timed out")?
}

/// `viz thread draft` changes a thread's draft only at the revision it
/// read, as the composers do, and reports a conflict otherwise.
#[tokio::test]
async fn drafts_change_only_at_the_revision_read() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        connect(&mut server, &daemon.endpoint()).await?;
        let (_, launched) = daemon.cli_json(&["thread", "new", "--json"]).await?;
        let thread = launched["thread"].as_str().context("no thread")?.to_owned();
        let draft = async |command: &str, rest: &[&str]| {
            let mut args = vec!["thread", "draft", command, "--json", &thread];
            args.extend_from_slice(rest);
            daemon.cli_json(&args).await
        };
        let (_, saved) = draft("set", &["first"]).await?;
        let first = saved["saved"]["revision"]
            .as_u64()
            .context("no revision")?
            .to_string();
        let (code, conflict) = draft("set", &["second"]).await?;
        ensure!(
            code == Some(EXIT_CONFLICT),
            "a draft was overwritten: {conflict}"
        );
        let (_, saved) = draft("set", &["--revision", &first, "second"]).await?;
        let second = saved["saved"]["revision"].as_u64().context("no revision")?;
        let (_, read) = draft("read", &[]).await?;
        ensure!(read["revision"].as_u64() == Some(second), "{read}");
        let (code, _) = draft("clear", &["--revision", &first]).await?;
        ensure!(
            code == Some(EXIT_CONFLICT),
            "a stale revision discarded the draft"
        );
        draft("clear", &["--revision", &second.to_string()]).await?;
        let (_, gone) = draft("read", &[]).await?;
        ensure!(gone.is_null(), "the draft survived: {gone}");
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("draft test timed out")?
}

/// Each keyed send merged into one queued prompt keeps its own key: a
/// retry of the second after a lost reply replays it instead of appending
/// it again, and its key is refused for a different input.
#[tokio::test]
async fn a_merged_send_replays_under_its_own_key() -> Result<()> {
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

        let keyed = |text: &str| SendInput {
            thread,
            prompt: Some(Prompt::new(text)),
            request_id: Some(IdempotencyKey::generate()),
        };
        let first = client.request(&keyed("first")).await?.run;
        let second_input = keyed("second");
        let second = client.request(&second_input).await?.run;
        ensure!(first == second, "the second send did not merge");
        ensure!(
            client.request(&second_input).await?.run == second,
            "the retried send was not replayed"
        );
        let reused = SendInput {
            prompt: Some(Prompt::new("different")),
            ..second_input
        };
        ensure!(
            client.request(&reused).await.is_err(),
            "a key was accepted for a different input"
        );

        fs::write(&release, "")?;
        let answer = wait_answer(&client, thread, first).await?;
        ensure!(
            answer == "echo: first\n\nsecond",
            "the retry changed the merged prompt: {answer:?}"
        );
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("merged send replay test timed out")?
}

/// Stopping a busy thread with pending steering input cancels that pending run
/// and moves its prompt into the thread's server draft (appended to any
/// existing draft) in the same transaction.
#[tokio::test]
async fn stop_moves_pending_input_into_thread_draft() -> Result<()> {
    stop_pending_input_into_draft(Some("existing draft"), "existing draft\n\nfirst\n\nsecond").await
}

/// With an empty composer, the stopped prompt becomes the thread's draft,
/// the one its composer opens.
#[tokio::test]
async fn stop_into_an_empty_composer_creates_the_thread_draft() -> Result<()> {
    stop_pending_input_into_draft(None, "first\n\nsecond").await
}

#[tokio::test]
async fn workspace_bootstrap_lists_large_drafts_after_restart() -> Result<()> {
    use viz_client::protocol::{Draft, DraftId, ReadDraft, SaveDraft};

    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let mut driver = connect(&mut server, &endpoint).await?;
        let mut ids = Vec::new();
        for index in 0..3 {
            let id = DraftId::for_thread(driver.request(&LaunchThread::default()).await?.thread);
            ids.push(id);
            driver
                .request(&SaveDraft {
                    draft: Draft {
                        id,
                        prompt: Prompt::new("D".repeat(800_000)),
                        updated_at: index,
                    },
                    expected_revision: None,
                })
                .await?;
        }
        let directory = driver.watch_workspace().await?;
        ensure!(directory.state.draft_summaries.len() == ids.len());
        ensure!(
            directory
                .state
                .draft_summaries
                .iter()
                .all(|summary| summary.preview.len() < 1_000),
            "the directory lists drafts without their prompts"
        );
        drop(driver);
        stop(&mut server).await?;
        server = daemon.spawn()?;
        let mut driver = connect(&mut server, &endpoint).await?;
        let restarted = driver.watch_workspace().await?;
        ensure!(restarted.state.draft_summaries == directory.state.draft_summaries);
        for draft in ids {
            let loaded = driver
                .request(&ReadDraft { draft })
                .await?
                .context("draft missing")?;
            ensure!(loaded.prompt.text.len() == 800_000);
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("large directory and restart test timed out")??;
    stop(&mut server).await
}

/// A dedicated launch connection forwards the handshake and drops the
/// successful reply before the submitting client can observe it.
#[tokio::test]
async fn offline_launch_survives_a_lost_reply_and_a_newer_edit() -> Result<()> {
    use viz_client::protocol::DraftId;
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(30), async {
        let id = DraftId::new();
        let mut tui = Editor::open(&daemon, Msg::Launch(id)).await?;
        stop(&mut server).await?;
        while tui.core.online().is_some() {
            tui.follow().await?;
        }
        let file = viz_client::draft::DraftAttachment::new(
            "note.txt".into(),
            "text/plain".into(),
            "hello".into(),
        );
        tui.data.attachments.push(file.clone());
        tui.type_and_save("launch once").await?;
        drop(tui);
        server = daemon.spawn()?;
        let mut desktop = Editor::open(&daemon, Msg::Launch(id)).await?;
        ensure!(desktop.data.text == "launch once");
        ensure!(desktop.data.attachments == [file]);
        let socket = daemon.root.path().join("drop.sock");
        let listener = tokio::net::UnixListener::bind(&socket)?;
        let upstream = daemon.socket.clone();
        let bridge = tokio::spawn(drop_launch_reply(listener, upstream));
        let connection =
            Client::connect(&Endpoint::Unix(viz_config::SocketPath::new(socket)?), None).await?;
        desktop.submit(&connection.client).await?;
        let thread = bridge.await??;
        ensure!(desktop.core.thread().is_none());
        desktop.type_and_save("keep this newer edit").await?;
        drop(desktop);
        let resume = DraftMsg::Resume {
            project: None,
            fresh: DraftId::new(),
            overrides: Box::default(),
        };
        let mut retry = Editor::open(&daemon, Msg::Draft(Box::new(resume))).await?;
        ensure!(retry.core.drafts().open_id() == Some(id));
        ensure!(retry.data.text == "keep this newer edit" && retry.core.retry_launch());
        let live = retry.handle.live().context("no retry connection")?;
        retry.submit(&live.client).await?;
        let threads = live.client.request(&ListThreads::default()).await?.threads;
        ensure!(
            threads.len() == 1,
            "retry launched {} threads",
            threads.len()
        );
        ensure!(retry.core.thread() == Some(thread));
        let reopened = Editor::open(&daemon, Msg::Launch(id)).await?;
        ensure!(reopened.data.text == "keep this newer edit" && !reopened.core.retry_launch());
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("offline launch timed out")??;
    stop(&mut server).await
}

/// Two editors of one draft see each other's saves; an editor holding
/// unsaved text keeps it; a reopened editor loads the last save.
#[tokio::test]
async fn two_editors_follow_one_draft() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    time::timeout(Duration::from_secs(30), async {
        let endpoint = daemon.endpoint();
        let client = connect(&mut server, &endpoint).await?;
        let thread = client.request(&LaunchThread::default()).await?.thread;
        let id = viz_client::protocol::DraftId::for_thread(thread);
        let mut tui = Editor::open(&daemon, Msg::Open(thread)).await?;
        let mut desktop = Editor::open(&daemon, Msg::Open(thread)).await?;

        tui.type_and_save("plan the release").await?;
        desktop.shows("plan the release").await?;

        desktop
            .type_and_save("plan the release, then tag it")
            .await?;
        tui.shows("plan the release, then tag it").await?;

        // Unsaved text outlives a newer save from elsewhere, then wins.
        tui.type_text("typed, not yet saved").await?;
        desktop.type_and_save("saved elsewhere meanwhile").await?;
        while tui
            .core
            .workspace()
            .draft_summary(id)
            .is_none_or(|summary| summary.revision < 3)
        {
            tui.follow().await?;
        }
        ensure!(tui.data.text == "typed, not yet saved");
        tui.type_and_save("typed, now saved").await?;
        desktop.shows("typed, now saved").await?;

        let reopened = Editor::open(&daemon, Msg::Open(thread)).await?;
        ensure!(reopened.data.text == "typed, now saved");
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("shared draft test timed out")??;
    stop(&mut server).await
}

/// A second server refuses a state directory already owned by a live one, and
/// a state directory whose database disappeared beside managed files is
/// refused rather than replaced by an empty database.
#[tokio::test]
async fn state_directory_is_exclusive_and_never_recreated_beside_managed_files() -> Result<()> {
    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(20), async {
        connect(&mut server, &daemon.endpoint()).await?;
        let config = fs::read_to_string(&daemon.config)?;
        let second_socket = daemon.root.path().join("second.sock");
        let second_config = daemon.root.path().join("second.toml");
        let old_socket = format!("socket = {}", toml_string(daemon.socket.as_path())?);
        let new_socket = format!("socket = {}", toml_string(&second_socket)?);
        ensure!(
            config.contains(&old_socket),
            "the daemon config lost its socket line"
        );
        fs::write(&second_config, config.replace(&old_socket, &new_socket))?;
        let second = daemon.command_with_config(&second_config)?.output().await?;
        ensure!(
            !second.status.success(),
            "a second server claimed an owned state directory"
        );
        let stderr = String::from_utf8_lossy(&second.stderr);
        ensure!(
            stderr.contains("another viz server is using"),
            "unexpected second-server error: {stderr}"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await;
    stop(&mut server).await?;
    result.context("state directory double-claim test timed out")??;

    let missing = Daemon::new()?;
    let state = missing
        .database
        .parent()
        .context("the database has a parent directory")?;
    let managed = state.join("blobs/sha256/ab");
    fs::create_dir_all(&managed)?;
    fs::write(managed.join("orphan"), b"bytes")?;
    let output = missing.command()?.output().await?;
    ensure!(
        !output.status.success(),
        "a server replaced a missing database beside managed files"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    ensure!(
        stderr.contains("viz.sqlite is missing") && stderr.contains("refusing"),
        "unexpected missing-database error: {stderr}"
    );
    Ok(())
}

/// A stale scratch directory nobody adopted is swept at startup, while one
/// registered as a project survives every later pass.
#[tokio::test]
async fn reconcile_gc_sweeps_stale_scratch_and_keeps_adopted_projects() -> Result<()> {
    use viz_client::protocol::CreateProject;

    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let scratch = daemon
            .database
            .parent()
            .context("the database has a parent directory")?
            .join("scratch");
        let swept = scratch.join("swept-root");
        let adopted = scratch.join("adopted-root");
        for dir in [&swept, &adopted] {
            fs::create_dir_all(dir)?;
        }
        let path = adopted
            .to_str()
            .context("non-UTF-8 scratch path")?
            .to_owned();
        let adopted_path = client
            .request(&CreateProject {
                path,
                name: Some("Adopted".to_owned()),
            })
            .await?
            .project
            .path;
        drop(client);
        stop(&mut server).await?;
        // Age both while stopped, so the background collector cannot race the
        // adoption registered above.
        let old = SystemTime::now() - Duration::from_hours(2);
        for dir in [&swept, &adopted] {
            fs::File::open(dir)?.set_modified(old)?;
        }
        server = daemon.spawn()?;
        let client = connect(&mut server, &daemon.endpoint()).await?;
        ensure!(
            !swept.exists(),
            "an unreferenced stale scratch directory survived"
        );
        ensure!(adopted.is_dir(), "an adopted scratch directory was swept");
        let listed = client.request(&ListProjects {}).await?;
        ensure!(
            listed
                .projects
                .iter()
                .any(|project| project.path == adopted_path),
            "the adopted project disappeared: {listed:?}"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await;
    stop(&mut server).await?;
    result.context("stale scratch GC test timed out")?
}

/// File previews read bounded line windows, report binary content, resolve
/// relative paths against a project, and reject directories and bad paths.
#[tokio::test]
async fn file_preview_windows_binary_and_rejects_invalid_paths() -> Result<()> {
    use viz_client::protocol::{CreateProject, FileBody, FileRoot, LineWindow, ReadFile};

    let daemon = Daemon::new()?;
    let mut server = daemon.spawn()?;
    let result = time::timeout(Duration::from_secs(30), async {
        let client = connect(&mut server, &daemon.endpoint()).await?;
        let root = daemon.root.path();
        let notes = root.join("notes.txt");
        fs::write(&notes, "one\ntwo\nthree\nfour\n")?;
        let absolute = notes.to_str().context("non-UTF-8 fixture path")?.to_owned();

        let windowed = client
            .request(&ReadFile {
                root: None,
                path: absolute.clone(),
                window: Some(LineWindow { start: 2, count: 2 }),
            })
            .await?;
        ensure!(
            windowed.path == absolute && windowed.size == 19,
            "unexpected file metadata: {windowed:?}"
        );
        let FileBody::Text {
            text,
            start_line,
            line_count,
            total_lines,
            truncated,
            has_more,
        } = &windowed.body
        else {
            bail!("a text file did not preview as text: {:?}", windowed.body);
        };
        ensure!(
            text == "two\nthree\n"
                && *start_line == 2
                && *line_count == 2
                && total_lines.is_none()
                && *truncated
                && *has_more,
            "unexpected windowed preview: {windowed:?}"
        );

        let tail = client
            .request(&ReadFile {
                root: None,
                path: absolute,
                window: Some(LineWindow { start: 3, count: 5 }),
            })
            .await?;
        let FileBody::Text {
            text,
            total_lines,
            has_more,
            truncated,
            ..
        } = &tail.body
        else {
            bail!("a text file did not preview as text: {:?}", tail.body);
        };
        ensure!(
            text == "three\nfour\n" && *total_lines == Some(4) && !*has_more && *truncated,
            "unexpected tail preview: {tail:?}"
        );

        let binary_path = root.join("blob.bin");
        fs::write(&binary_path, [0x00, 0xff, 0x01, 0x02])?;
        let binary = client
            .request(&ReadFile {
                root: None,
                path: binary_path
                    .to_str()
                    .context("non-UTF-8 fixture path")?
                    .to_owned(),
                window: None,
            })
            .await?;
        ensure!(
            matches!(binary.body, FileBody::Binary { too_large: false }),
            "a binary file did not preview as binary: {binary:?}"
        );

        let directory = client
            .request(&ReadFile {
                root: None,
                path: root.to_str().context("non-UTF-8 fixture path")?.to_owned(),
                window: None,
            })
            .await;
        ensure!(
            matches!(
                directory,
                Err(Error::Rpc {
                    code: ErrorCode::INVALID_PARAMS,
                    ref message,
                    ..
                }) if message.contains("not a regular file")
            ),
            "a directory preview was not refused: {directory:?}"
        );

        let project = root.join("project");
        fs::create_dir(&project)?;
        fs::write(project.join("relative.txt"), "alpha\nbeta\n")?;
        let project_path = client
            .request(&CreateProject {
                path: project
                    .to_str()
                    .context("non-UTF-8 fixture path")?
                    .to_owned(),
                name: Some("Files".to_owned()),
            })
            .await?
            .project
            .path;
        let relative = client
            .request(&ReadFile {
                root: Some(FileRoot::Project {
                    project: project_path.clone(),
                }),
                path: "./relative.txt".to_owned(),
                window: None,
            })
            .await?;
        ensure!(
            relative.path == format!("{project_path}/relative.txt"),
            "relative path resolved to {relative:?}"
        );
        let FileBody::Text {
            text,
            total_lines,
            truncated,
            has_more,
            ..
        } = &relative.body
        else {
            bail!(
                "a relative text file did not preview as text: {:?}",
                relative.body
            );
        };
        ensure!(
            text == "alpha\nbeta\n" && *total_lines == Some(2) && !*truncated && !*has_more,
            "unexpected relative preview: {relative:?}"
        );

        for path in [
            "relative.txt".to_owned(),
            String::new(),
            "/tmp/bad\0path".to_owned(),
        ] {
            let invalid = client
                .request(&ReadFile {
                    root: None,
                    path: path.clone(),
                    window: None,
                })
                .await;
            ensure!(
                matches!(
                    invalid,
                    Err(Error::Rpc {
                        code: ErrorCode::INVALID_PARAMS,
                        ..
                    })
                ),
                "path {path:?} was accepted: {invalid:?}"
            );
        }
        Ok(())
    })
    .await;
    stop(&mut server).await?;
    result.context("file preview test timed out")?
}
