//! Per-thread draft isolation, revision-checked acknowledgements, retry
//! identities, and JSON persistence.
#![expect(
    clippy::too_many_lines,
    reason = "draft regression tests stay linear and readable"
)]

use viz_app::{
    EnvId, ThreadKey,
    drafts::{DraftSubmission, Drafts, DraftsError},
    protocol::{AttachmentInput, ThreadId, TurnId},
};
use viz_config::StateRoot;

fn key(env: &str, number: u64) -> ThreadKey {
    ThreadKey::new(
        EnvId::parse(env).expect("valid env"),
        ThreadId::parse(&format!("thr_01900000-0000-7000-8000-{number:012}"))
            .expect("valid thread"),
    )
}

fn attachment(name: &str) -> AttachmentInput {
    AttachmentInput {
        name: name.into(),
        mime: "text/plain".into(),
        data_base64: "aGVsbG8=".into(),
    }
}

#[test]
fn drafts_are_isolated_by_environment_and_thread_with_no_concatenation() {
    let mut drafts = Drafts::new();
    let local = EnvId::local();
    let studio = EnvId::parse("studio").expect("studio");
    let local_key = key("local", 1);
    let studio_key = key("studio", 1);
    let other_local = key("local", 2);

    let first_revision = drafts.set_text(&local_key, "first prompt");
    let second_revision = drafts.set_text(&local_key, "second prompt");
    assert!(second_revision > first_revision);
    assert_eq!(drafts.text(&local_key), "second prompt");
    assert_eq!(drafts.revision(&local_key), Some(second_revision));

    let _studio_revision = drafts.set_text(&studio_key, "studio prompt");
    let _other_revision = drafts.set_text(&other_local, "other prompt");
    assert_eq!(drafts.text(&local_key), "second prompt");
    assert_eq!(drafts.text(&studio_key), "studio prompt");
    assert_eq!(drafts.text(&other_local), "other prompt");
    assert_eq!(drafts.len(), 3);
    assert!(drafts.is_dirty(&local_key));

    let _new_local = drafts.set_new_text(&local, "new local");
    let _new_studio = drafts.set_new_text(&studio, "new studio");
    assert_eq!(drafts.new_text(&local), "new local");
    assert_eq!(drafts.new_text(&studio), "new studio");
    assert_eq!(drafts.new_text(&EnvId::parse("other").expect("other")), "");

    assert!(drafts.clear(&local_key));
    assert!(!drafts.clear(&local_key));
    assert!(!drafts.is_dirty(&local_key));
    assert_eq!(drafts.text(&studio_key), "studio prompt");
}

#[test]
fn edits_bump_revision_and_preserve_attachments() {
    let mut drafts = Drafts::new();
    let thread = key("local", 1);
    let text_revision = drafts.set_text(&thread, "look at this");
    let attach_revision = drafts.add_attachment(&thread, attachment("a.txt"));
    assert!(attach_revision > text_revision);
    let second_attach = drafts.add_attachment(&thread, attachment("b.txt"));
    assert!(second_attach > attach_revision);
    assert_eq!(drafts.attachments(&thread).len(), 2);
    let text_revision = drafts.set_text(&thread, "updated");
    assert!(text_revision > second_attach);
    assert_eq!(drafts.attachments(&thread).len(), 2);
    let removed = drafts
        .remove_attachment(&thread, 0)
        .expect("attachment removed");
    assert!(removed > text_revision);
    assert_eq!(drafts.attachments(&thread).len(), 1);
    assert_eq!(drafts.attachments(&thread)[0].name, "b.txt");
    assert!(drafts.remove_attachment(&thread, 9).is_none());
    let cleared = drafts
        .remove_attachment(&thread, 0)
        .expect("last attachment removed");
    assert!(cleared > removed);
    assert_eq!(drafts.text(&thread), "updated");
    assert!(!drafts.is_dirty(&key("local", 2)));
}

#[test]
fn new_draft_attachments_survive_text_edits_and_removal() {
    let mut drafts = Drafts::new();
    let env = EnvId::local();
    let _attached = drafts.add_new_attachment(&env, attachment("shot.png"));
    let _edited = drafts.set_new_text(&env, "look at this");
    assert_eq!(drafts.new_text(&env), "look at this");
    assert_eq!(drafts.new_attachments(&env).len(), 1);
    assert_eq!(drafts.new_attachments(&env)[0].name, "shot.png");
    let removed = drafts
        .remove_new_attachment(&env, 0)
        .expect("new attachment removed");
    assert!(removed > 0);
    assert_eq!(drafts.new_text(&env), "look at this");
    assert_eq!(drafts.new_attachments(&env).len(), 0);
    assert!(drafts.remove_new_attachment(&env, 9).is_none());
}

#[test]
fn ack_is_revision_checked_so_edits_during_send_are_preserved() {
    let mut drafts = Drafts::new();
    let thread = key("local", 1);
    let _revision = drafts.set_text(&thread, "first message");
    let submission = drafts.begin_submission(&thread).expect("submission");
    assert_eq!(submission.text, "first message");
    assert_eq!(
        submission.revision,
        drafts.revision(&thread).expect("revision")
    );

    let edited = drafts.set_text(&thread, "typing the next message");
    assert!(edited > submission.revision);
    assert!(
        !drafts.ack_submission(&thread, submission.revision),
        "stale acknowledgement must not clear a newer edit"
    );
    assert_eq!(drafts.text(&thread), "typing the next message");
    assert!(drafts.is_dirty(&thread));

    let next_submission = drafts.begin_submission(&thread).expect("next submission");
    assert_ne!(next_submission.turn_id, submission.turn_id);
    assert!(drafts.ack_submission(&thread, next_submission.revision));
    assert!(!drafts.is_dirty(&thread));
    assert_eq!(drafts.text(&thread), "");
    assert!(!drafts.ack_submission(&thread, next_submission.revision));
}

#[test]
fn retry_reuses_turn_id_across_failures_and_threads_stay_isolated() {
    let mut drafts = Drafts::new();
    let alpha = key("local", 1);
    let beta = key("local", 2);
    let _alpha_revision = drafts.set_text(&alpha, "alpha");
    let _beta_revision = drafts.set_text(&beta, "beta");

    let first_attempt = drafts.begin_submission(&alpha).expect("alpha submission");
    let retry_after_failure = drafts.begin_submission(&alpha).expect("alpha retry");
    assert_eq!(
        retry_after_failure.turn_id, first_attempt.turn_id,
        "unchanged draft retry reuses its idempotency key"
    );
    assert_eq!(retry_after_failure, first_attempt);

    let beta_attempt = drafts.begin_submission(&beta).expect("beta submission");
    assert_ne!(beta_attempt.turn_id, first_attempt.turn_id);

    let _alpha_edit = drafts.set_text(&alpha, "alpha edited");
    let after_edit = drafts.begin_submission(&alpha).expect("edited submission");
    assert_ne!(after_edit.turn_id, first_attempt.turn_id);
    let beta_retry = drafts.begin_submission(&beta).expect("beta retry");
    assert_eq!(
        beta_retry.turn_id, beta_attempt.turn_id,
        "another thread's send does not clobber beta's retry identity"
    );

    assert!(drafts.ack_submission(&alpha, after_edit.revision));
    let _alpha_revision = drafts.set_text(&alpha, "alpha edited");
    let after_accept = drafts.begin_submission(&alpha).expect("after accept");
    assert_ne!(after_accept.turn_id, after_edit.turn_id);

    assert!(drafts.ack_submission(&beta, beta_attempt.revision));
    let _beta_revision = drafts.set_text(&beta, "beta");
    let beta_after_accept = drafts.begin_submission(&beta).expect("beta after accept");
    assert_ne!(beta_after_accept.turn_id, beta_attempt.turn_id);
}

#[test]
fn submission_converts_to_prompt_submission_and_new_slots_ack_by_revision() {
    let mut drafts = Drafts::new();
    let local = EnvId::local();
    let thread = key("local", 1);
    let _revision = drafts.set_text(&thread, "hello");
    let _attach = drafts.add_attachment(&thread, attachment("note.txt"));
    let submission: DraftSubmission = drafts.begin_submission(&thread).expect("submission");
    assert_eq!(submission.attachments.len(), 1);
    let prompt = submission.clone().into_prompt_submission(thread.id.clone());
    assert_eq!(prompt.thread_id, thread.id);
    assert_eq!(prompt.turn_id, submission.turn_id);
    assert_eq!(prompt.text, "hello");
    assert_eq!(prompt.attachments, submission.attachments);

    let _new_rev = drafts.set_new_text(&local, "brand new");
    let first = drafts.begin_new_submission(&local).expect("new submission");
    let retry = drafts.begin_new_submission(&local).expect("new retry");
    assert_eq!(first.turn_id, retry.turn_id);
    let _edited = drafts.set_new_text(&local, "brand new edited");
    assert!(!drafts.ack_new_submission(&local, first.revision));
    assert_eq!(drafts.new_text(&local), "brand new edited");
    let edited = drafts.begin_new_submission(&local).expect("edited new");
    assert!(drafts.ack_new_submission(&local, edited.revision));
    assert!(!drafts.is_new_dirty(&local));
}

#[test]
fn drafts_persist_atomically_as_json_and_round_trip() {
    let directory = tempfile::tempdir().expect("tempdir");
    let path = directory.path().join("client").join("drafts");
    let state = StateRoot::new(Some(directory.path().to_owned())).expect("state root");
    assert_eq!(Drafts::path_for(&state), state.client().join("drafts"));

    let mut drafts = Drafts::new();
    let local_key = key("local", 1);
    let studio_key = key("studio", 1);
    let _local_rev = drafts.set_text(&local_key, "local draft");
    let _attach = drafts.add_attachment(&local_key, attachment("spec.md"));
    let _studio_rev = drafts.set_text(&studio_key, "studio draft");
    let _new_rev = drafts.set_new_text(&EnvId::local(), "new thread draft");
    let _new_attach = drafts.add_new_attachment(&EnvId::local(), attachment("new-note.txt"));
    drafts.save_to(&path).expect("save drafts");
    assert!(!path.join("drafts.json").exists());
    let draft_files: Vec<_> = std::fs::read_dir(&path)
        .expect("drafts directory")
        .flatten()
        .filter(|entry| entry.path().extension().and_then(|ext| ext.to_str()) == Some("json"))
        .collect();
    assert_eq!(draft_files.len(), 3, "one JSON file per draft");
    assert!(!path.join("blobs").exists());
    let blob_dirs: Vec<_> = std::fs::read_dir(&path)
        .expect("drafts directory")
        .flatten()
        .filter(|entry| entry.path().extension().and_then(|ext| ext.to_str()) == Some("blobs"))
        .collect();
    assert_eq!(blob_dirs.len(), 2, "each attached draft owns its blob dir");
    for directory in &blob_dirs {
        assert_eq!(
            std::fs::read_dir(directory.path())
                .expect("blob dir")
                .flatten()
                .count(),
            1
        );
    }
    for file in &draft_files {
        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(file.path()).expect("draft file"))
                .expect("valid JSON");
        assert!(json.get("kind").is_some());
        assert!(json.get("text").is_some());
    }

    let loaded = Drafts::load_from(&path).expect("load drafts");
    assert_eq!(loaded.text(&local_key), "local draft");
    assert_eq!(loaded.attachments(&local_key).len(), 1);
    assert_eq!(loaded.text(&studio_key), "studio draft");
    assert_eq!(loaded.new_text(&EnvId::local()), "new thread draft");
    assert_eq!(loaded.new_attachments(&EnvId::local()).len(), 1);
    assert_eq!(loaded.revision(&local_key), drafts.revision(&local_key));
    assert_eq!(loaded.revision(&studio_key), drafts.revision(&studio_key));

    let loaded_via_state = Drafts::load(&state).expect("load via state root");
    assert_eq!(loaded_via_state.len(), 2);
    assert_eq!(loaded_via_state.text(&local_key), "local draft");

    let missing = Drafts::load_from(directory.path().join("missing")).expect("missing is ok");
    assert!(missing.is_empty());
}

#[test]
fn invalid_draft_json_reports_parse_error_without_panicking() {
    let directory = tempfile::tempdir().expect("tempdir");
    let path = directory.path().join("drafts");
    std::fs::create_dir_all(&path).expect("drafts dir");
    std::fs::write(path.join("thread-local-broken.json"), "{not json").expect("write invalid json");
    let error = Drafts::load_from(&path).expect_err("invalid json fails");
    assert!(matches!(error, DraftsError::Parse { .. }));
}

#[cfg(unix)]
#[test]
fn failed_save_preserves_existing_draft_file() {
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir().expect("tempdir");
    let path = directory.path().join("client").join("drafts");
    let mut drafts = Drafts::new();
    let thread = key("local", 1);
    let _revision = drafts.set_text(&thread, "keep me");
    drafts.save_to(&path).expect("initial save");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o500))
        .expect("read-only folder");
    let _next = drafts.set_text(&thread, "lost update");
    let failed = drafts.save_to(&path);
    let existing = std::fs::read_dir(&path).ok().map(|entries| {
        entries
            .flatten()
            .filter(|entry| entry.path().extension().and_then(|ext| ext.to_str()) == Some("json"))
            .count()
    });
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
        .expect("restore folder");
    assert!(failed.is_err());
    assert_eq!(existing, Some(1));
    let loaded = Drafts::load_from(&path).expect("preserved file loads");
    assert_eq!(loaded.text(&thread), "keep me");
}

#[cfg(unix)]
#[test]
fn failed_manifest_write_preserves_blobs_referenced_by_existing_manifest() {
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir().expect("tempdir");
    let path = directory.path().join("client").join("drafts");
    let mut drafts = Drafts::new();
    let thread = key("local", 1);
    let _text = drafts.set_text(&thread, "keep attachment");
    let _attached = drafts.add_attachment(&thread, attachment("old.txt"));
    drafts.save_to(&path).expect("initial save");
    let file = path.join("thread-local-thr_01900000-0000-7000-8000-000000000001.json");
    let blobs = file.with_extension("blobs");
    let old_blob = std::fs::read_dir(&blobs)
        .expect("blobs")
        .flatten()
        .map(|entry| entry.path())
        .next()
        .expect("old blob");
    assert!(old_blob.is_file());

    let _removed = drafts.remove_attachment(&thread, 0);
    let _added = drafts.add_attachment(
        &thread,
        AttachmentInput {
            name: "new.txt".into(),
            mime: "text/plain".into(),
            data_base64: "bmV3".into(),
        },
    );
    std::fs::set_permissions(&blobs, std::fs::Permissions::from_mode(0o700))
        .expect("blobs writable");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o500))
        .expect("drafts manifest dir read-only");
    let failed = drafts.save_to(&path);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
        .expect("restore drafts dir");
    assert!(failed.is_err(), "manifest write must fail");
    assert!(
        old_blob.is_file(),
        "failed manifest write must not delete a blob referenced by the existing manifest"
    );
    let loaded = Drafts::load_from(&path).expect("load preserved draft");
    assert_eq!(loaded.text(&thread), "keep attachment");
    assert_eq!(loaded.attachments(&thread).len(), 1);
    assert_eq!(loaded.attachments(&thread)[0].name, "old.txt");
}

#[cfg(unix)]
#[test]
fn failed_new_manifest_write_preserves_blobs_referenced_by_existing_manifest() {
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir().expect("tempdir");
    let path = directory.path().join("client").join("drafts");
    let mut drafts = Drafts::new();
    let env = EnvId::local();
    let _text = drafts.set_new_text(&env, "keep new attachment");
    let _attached = drafts.add_new_attachment(&env, attachment("old.txt"));
    drafts.save_to(&path).expect("initial save");
    let file = path.join("new-local.json");
    let blobs = file.with_extension("blobs");
    let old_blob = std::fs::read_dir(&blobs)
        .expect("blobs")
        .flatten()
        .map(|entry| entry.path())
        .next()
        .expect("old blob");
    assert!(old_blob.is_file());

    let _removed = drafts.remove_new_attachment(&env, 0);
    let _added = drafts.add_new_attachment(
        &env,
        AttachmentInput {
            name: "new.txt".into(),
            mime: "text/plain".into(),
            data_base64: "bmV3".into(),
        },
    );
    std::fs::set_permissions(&blobs, std::fs::Permissions::from_mode(0o700))
        .expect("blobs writable");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o500))
        .expect("drafts manifest dir read-only");
    let failed = drafts.save_to(&path);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
        .expect("restore drafts dir");
    assert!(failed.is_err(), "manifest write must fail");
    assert!(
        old_blob.is_file(),
        "failed manifest write must not delete a blob referenced by the existing manifest"
    );
    let loaded = Drafts::load_from(&path).expect("load preserved new draft");
    assert_eq!(loaded.new_text(&env), "keep new attachment");
    assert_eq!(loaded.new_attachments(&env).len(), 1);
    assert_eq!(loaded.new_attachments(&env)[0].name, "old.txt");
}

#[test]
fn draft_submission_turn_id_is_stable_and_prefix_valid() {
    let turn_id = TurnId::new();
    assert!(turn_id.as_str().starts_with("trn_"));
}

#[test]
fn clear_removes_attachment_only_and_mixed_drafts_and_new_attachment_apis_match() {
    let mut drafts = Drafts::new();
    let thread = key("local", 1);
    let attachment_only_revision = drafts.add_attachment(&thread, attachment("only.txt"));
    assert!(drafts.is_dirty(&thread));
    assert_eq!(drafts.attachments(&thread).len(), 1);
    assert_eq!(drafts.revision(&thread), Some(attachment_only_revision));
    assert!(drafts.clear(&thread));
    assert!(!drafts.is_dirty(&thread));
    assert_eq!(drafts.attachments(&thread).len(), 0);
    assert_eq!(drafts.text(&thread), "");
    assert_eq!(drafts.revision(&thread), None);

    let next_revision = drafts.add_attachment(&thread, attachment("next.txt"));
    assert!(next_revision > attachment_only_revision);
    let _text_revision = drafts.set_text(&thread, "mixed draft");
    let mixed_submission = drafts.begin_submission(&thread).expect("mixed submission");
    assert_eq!(mixed_submission.text, "mixed draft");
    assert_eq!(mixed_submission.attachments.len(), 1);
    assert!(drafts.clear(&thread));
    assert!(!drafts.is_dirty(&thread));
    assert_eq!(drafts.attachments(&thread).len(), 0);
    assert_eq!(drafts.text(&thread), "");
    assert!(!drafts.ack_submission(&thread, mixed_submission.revision));
    let _reset_revision = drafts.set_text(&thread, "after clear");
    let after_clear = drafts.begin_submission(&thread).expect("after clear");
    assert_ne!(after_clear.turn_id, mixed_submission.turn_id);
    assert!(drafts.clear(&thread));

    let directory = tempfile::tempdir().expect("tempdir");
    let path = directory.path().join("drafts");
    drafts.save_to(&path).expect("save cleared drafts");
    let loaded = Drafts::load_from(&path).expect("load cleared drafts");
    assert!(!loaded.is_dirty(&thread));
    assert!(loaded.is_empty());

    let env = EnvId::local();
    let new_text_revision = drafts.set_new_text(&env, "new thread text");
    let new_attach_revision = drafts.add_new_attachment(&env, attachment("new.txt"));
    assert!(new_attach_revision > new_text_revision);
    assert_eq!(drafts.new_attachments(&env).len(), 1);
    assert_eq!(drafts.new_revision(&env), Some(new_attach_revision));
    let new_submission = drafts
        .begin_new_submission(&env)
        .expect("new submission with attachment");
    assert_eq!(new_submission.text, "new thread text");
    assert_eq!(new_submission.attachments.len(), 1);
    assert!(drafts.clear_new(&env));
    assert!(!drafts.is_new_dirty(&env));
    assert_eq!(drafts.new_text(&env), "");
    assert_eq!(drafts.new_attachments(&env).len(), 0);
    assert_eq!(drafts.new_revision(&env), None);
    assert!(!drafts.ack_new_submission(&env, new_submission.revision));

    let _new_attachment_only = drafts.add_new_attachment(&env, attachment("only-new.txt"));
    let attachment_only = drafts
        .begin_new_submission(&env)
        .expect("attachment-only new submission");
    assert_eq!(attachment_only.text, "");
    assert_eq!(attachment_only.attachments.len(), 1);
    assert!(drafts.ack_new_submission(&env, attachment_only.revision));
    assert!(!drafts.is_new_dirty(&env));

    let _new_mixed_attachment = drafts.add_new_attachment(&env, attachment("mixed-new.txt"));
    let _mixed_text_revision = drafts.set_new_text(&env, "mixed new");
    assert_eq!(drafts.new_attachments(&env).len(), 1);
    let removed_new = drafts
        .remove_new_attachment(&env, 0)
        .expect("new attachment removed");
    assert!(removed_new > new_attach_revision);
    assert_eq!(drafts.new_attachments(&env).len(), 0);
    assert_eq!(drafts.new_text(&env), "mixed new");
    let cleared_new = drafts.clear_new(&env);
    assert!(cleared_new);
}

#[test]
fn concurrent_instances_preserve_each_others_drafts() {
    let directory = tempfile::tempdir().expect("tempdir");
    let state = StateRoot::new(Some(directory.path().to_owned())).expect("state root");
    let thread_x = key("local", 10);
    let thread_y = key("local", 11);
    let thread_z = key("local", 12);
    let mut process_a = Drafts::load(&state).expect("load a");
    let mut process_b = Drafts::load(&state).expect("load b");
    let revision = process_a.set_text(&thread_x, "from process a");
    process_a.save(&state).expect("save a");

    let _revision = process_b.set_text(&thread_y, "from process b");
    process_b.save(&state).expect("save b");
    let loaded = Drafts::load(&state).expect("load merged");
    assert_eq!(loaded.text(&thread_x), "from process a");
    assert_eq!(loaded.text(&thread_y), "from process b");

    let mut process_c = Drafts::load(&state).expect("load c");
    assert_eq!(process_c.text(&thread_x), "from process a");
    let _revision = process_c.set_text(&thread_z, "from process c");
    process_c.save(&state).expect("save c");
    let loaded = Drafts::load(&state).expect("load all");
    assert_eq!(loaded.text(&thread_x), "from process a");
    assert_eq!(loaded.text(&thread_y), "from process b");
    assert_eq!(loaded.text(&thread_z), "from process c");

    let mut process_d = Drafts::load(&state).expect("load d");
    let _edited = process_d.set_text(&thread_x, "a again");
    let _attached = process_d.add_attachment(&thread_x, attachment("x.txt"));
    process_d.save(&state).expect("save d");
    let mut process_e = Drafts::load(&state).expect("load e");
    let _cleared = process_e.clear(&thread_y);
    process_e.save(&state).expect("save e");
    let loaded = Drafts::load(&state).expect("load final");
    assert_eq!(loaded.text(&thread_x), "a again");
    assert_eq!(loaded.attachments(&thread_x).len(), 1);
    assert_eq!(loaded.text(&thread_y), "");
    assert_eq!(loaded.text(&thread_z), "from process c");
    assert!(
        loaded
            .revision(&thread_x)
            .is_some_and(|current| current > revision),
        "revisions stay monotonic"
    );
}

#[test]
fn text_edits_do_not_rewrite_attachment_blobs() {
    let directory = tempfile::tempdir().expect("tempdir");
    let state = StateRoot::new(Some(directory.path().to_owned())).expect("state root");
    let thread = key("local", 20);
    let payload = "A".repeat(64 * 1024);
    let mut drafts = Drafts::new();
    let _text = drafts.set_text(&thread, "before");
    let _attached = drafts.add_attachment(
        &thread,
        AttachmentInput {
            name: "large.bin".into(),
            mime: "application/octet-stream".into(),
            data_base64: payload.clone(),
        },
    );
    drafts.save(&state).expect("save attachment");
    let drafts_root = Drafts::path_for(&state);
    let draft_files: Vec<_> = std::fs::read_dir(&drafts_root)
        .expect("drafts")
        .flatten()
        .filter(|entry| entry.path().extension().and_then(|ext| ext.to_str()) == Some("json"))
        .map(|entry| entry.path())
        .collect();
    assert_eq!(draft_files.len(), 1);
    let draft_file = &draft_files[0];
    let blobs: Vec<_> = std::fs::read_dir(draft_file.with_extension("blobs"))
        .expect("blobs")
        .flatten()
        .map(|entry| entry.path())
        .collect();
    assert_eq!(blobs.len(), 1);
    let blob = &blobs[0];
    let before = std::fs::metadata(blob)
        .and_then(|meta| meta.modified())
        .expect("blob mtime");
    let draft_json = std::fs::read_to_string(draft_file).expect("draft json");
    assert!(
        !draft_json.contains(&payload),
        "draft JSON must reference blobs instead of embedding attachment payloads"
    );

    std::thread::sleep(std::time::Duration::from_millis(20));
    let _edited = drafts.set_text(&thread, "after");
    drafts.save(&state).expect("save edit");
    let after = std::fs::metadata(blob)
        .and_then(|meta| meta.modified())
        .expect("blob mtime");
    assert_eq!(
        before, after,
        "editing text must not rewrite attachment blobs"
    );

    let loaded = Drafts::load(&state).expect("load");
    assert_eq!(loaded.text(&thread), "after");
    assert_eq!(loaded.attachments(&thread).len(), 1);
    assert_eq!(loaded.attachments(&thread)[0].data_base64, payload);
}

#[test]
fn identical_text_does_not_bump_draft_or_new_revision() {
    let mut drafts = Drafts::new();
    let thread = key("local", 30);
    let revision = drafts.set_text(&thread, "stable");
    assert_eq!(drafts.set_text(&thread, "stable"), revision);
    assert_eq!(drafts.revision(&thread), Some(revision));
    let env = EnvId::local();
    let new_revision = drafts.set_new_text(&env, "stable new");
    assert_eq!(drafts.set_new_text(&env, "stable new"), new_revision);
    assert_eq!(drafts.new_revision(&env), Some(new_revision));
}

#[test]
fn saved_drafts_do_not_replay_previous_dirty_or_removed_keys() {
    let directory = tempfile::tempdir().expect("tempdir");
    let state = StateRoot::new(Some(directory.path().to_owned())).expect("state root");
    let thread_x = key("local", 40);
    let thread_y = key("local", 41);
    let mut process_a = Drafts::load(&state).expect("load a");
    let _revision = process_a.set_text(&thread_x, "a first");
    process_a.save(&state).expect("save a first");

    let mut process_b = Drafts::load(&state).expect("load b");
    let _revision = process_b.set_text(&thread_x, "b newer");
    process_b.save(&state).expect("save b");

    let _revision = process_a.set_text(&thread_y, "a unrelated");
    process_a.save(&state).expect("save a unrelated");
    let loaded = Drafts::load(&state).expect("load");
    assert_eq!(loaded.text(&thread_x), "b newer");
    assert_eq!(loaded.text(&thread_y), "a unrelated");

    let mut process_c = Drafts::load(&state).expect("load c");
    let _revision = process_c.set_text(&thread_x, "a old");
    process_c.save(&state).expect("save c");
    let mut process_d = Drafts::load(&state).expect("load d");
    let _revision = process_d.set_text(&thread_x, "b new");
    process_d.save(&state).expect("save d");
    let _cleared = process_c.clear(&thread_x);
    process_c.save(&state).expect("save clear");
    let _revision = process_d.set_text(&thread_x, "b after clear");
    process_d.save(&state).expect("save d after clear");
    let _revision = process_c.set_text(&thread_y, "c unrelated");
    process_c.save(&state).expect("save c unrelated");
    let loaded = Drafts::load(&state).expect("load after clear");
    assert_eq!(
        loaded.text(&thread_x),
        "b after clear",
        "an earlier clear must not delete a newer draft written by another process"
    );
    assert_eq!(loaded.text(&thread_y), "c unrelated");
}

#[test]
fn clearing_a_draft_removes_its_attachment_blobs() {
    let directory = tempfile::tempdir().expect("tempdir");
    let state = StateRoot::new(Some(directory.path().to_owned())).expect("state root");
    let thread = key("local", 50);
    let mut drafts = Drafts::new();
    let _text = drafts.set_text(&thread, "clear me");
    let _attached = drafts.add_attachment(&thread, attachment("clear.txt"));
    drafts.save(&state).expect("save");
    let root = Drafts::path_for(&state);
    let draft_file = root.join("thread-local-thr_01900000-0000-7000-8000-000000000050.json");
    assert!(draft_file.is_file());
    let blobs = draft_file.with_extension("blobs");
    assert!(blobs.is_dir());
    assert_eq!(
        std::fs::read_dir(&blobs).expect("blobs").flatten().count(),
        1
    );

    let _cleared = drafts.clear(&thread);
    drafts.save(&state).expect("save clear");
    assert!(!draft_file.exists());
    assert!(!blobs.exists(), "cleared draft's owned blobs are removed");
}

#[test]
fn vanished_draft_files_and_broken_blobs_are_isolated() {
    let directory = tempfile::tempdir().expect("tempdir");
    let state = StateRoot::new(Some(directory.path().to_owned())).expect("state root");
    let root = Drafts::path_for(&state);
    let good = key("local", 60);
    let missing = key("local", 61);
    let corrupt = key("local", 62);
    let mut drafts = Drafts::new();
    let _text = drafts.set_text(&good, "good");
    let _attached = drafts.add_attachment(&good, attachment("good.txt"));
    let _text = drafts.set_text(&missing, "missing blob");
    let _attached = drafts.add_attachment(&missing, attachment("missing.txt"));
    let _text = drafts.set_text(&corrupt, "corrupt blob");
    let _attached = drafts.add_attachment(&corrupt, attachment("corrupt.txt"));
    let _extra = drafts.set_text(&key("local", 63), "vanished");
    drafts.save(&state).expect("save");

    let vanished = root.join("thread-local-thr_01900000-0000-7000-8000-000000000063.json");
    std::fs::remove_file(&vanished).expect("remove draft file");

    let missing_file = root.join("thread-local-thr_01900000-0000-7000-8000-000000000061.json");
    std::fs::remove_dir_all(missing_file.with_extension("blobs")).expect("remove missing blobs");

    let corrupt_file = root.join("thread-local-thr_01900000-0000-7000-8000-000000000062.json");
    let corrupt_blob = std::fs::read_dir(corrupt_file.with_extension("blobs"))
        .expect("blobs")
        .flatten()
        .next()
        .expect("corrupt blob")
        .path();
    std::fs::write(&corrupt_blob, b"not the attachment contents").expect("corrupt blob");

    let loaded = Drafts::load_from(&root).expect("load tolerates missing and broken blobs");
    assert_eq!(loaded.text(&good), "good");
    assert_eq!(loaded.attachments(&good).len(), 1);
    assert_eq!(loaded.text(&missing), "missing blob");
    assert_eq!(loaded.attachments(&missing).len(), 0);
    assert_eq!(loaded.text(&corrupt), "corrupt blob");
    assert_eq!(loaded.attachments(&corrupt).len(), 0);
    assert!(!loaded.is_dirty(&key("local", 63)));
}
