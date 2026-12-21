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
    let path = directory.path().join("client").join("drafts.json");
    let state = StateRoot::new(Some(directory.path().to_owned())).expect("state root");
    assert_eq!(Drafts::path_for(&state), state.client().join("drafts.json"));

    let mut drafts = Drafts::new();
    let local_key = key("local", 1);
    let studio_key = key("studio", 1);
    let _local_rev = drafts.set_text(&local_key, "local draft");
    let _attach = drafts.add_attachment(&local_key, attachment("spec.md"));
    let _studio_rev = drafts.set_text(&studio_key, "studio draft");
    let _new_rev = drafts.set_new_text(&EnvId::local(), "new thread draft");
    let _new_attach = drafts.add_new_attachment(&EnvId::local(), attachment("new-note.txt"));
    drafts.save_to(&path).expect("save drafts");
    let bytes = std::fs::read(&path).expect("drafts file exists");
    let json: serde_json::Value = serde_json::from_slice(&bytes).expect("valid JSON");
    assert!(json.get("drafts").is_some());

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

    let missing = Drafts::load_from(directory.path().join("missing.json")).expect("missing is ok");
    assert!(missing.is_empty());
}

#[test]
fn invalid_draft_json_reports_parse_error_without_panicking() {
    let directory = tempfile::tempdir().expect("tempdir");
    let path = directory.path().join("drafts.json");
    std::fs::write(&path, "{not json").expect("write invalid json");
    let error = Drafts::load_from(&path).expect_err("invalid json fails");
    assert!(matches!(error, DraftsError::Parse { .. }));
}

#[cfg(unix)]
#[test]
fn failed_save_preserves_existing_draft_file() {
    use std::os::unix::fs::PermissionsExt as _;

    let directory = tempfile::tempdir().expect("tempdir");
    let folder = directory.path().join("client");
    std::fs::create_dir_all(&folder).expect("client dir");
    let path = folder.join("drafts.json");
    let mut drafts = Drafts::new();
    let thread = key("local", 1);
    let _revision = drafts.set_text(&thread, "keep me");
    drafts.save_to(&path).expect("initial save");
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o500))
        .expect("read-only folder");
    let _next = drafts.set_text(&thread, "lost update");
    let failed = drafts.save_to(&path);
    let existing = std::fs::read_to_string(&path).ok();
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700))
        .expect("restore folder");
    assert!(failed.is_err());
    assert!(existing.is_some());
    let loaded = Drafts::load_from(&path).expect("preserved file loads");
    assert_eq!(loaded.text(&thread), "keep me");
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
    let path = directory.path().join("drafts.json");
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
