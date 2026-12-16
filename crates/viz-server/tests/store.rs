use std::collections::BTreeMap;

use tempfile::TempDir;
use viz_protocol::{
    AttachmentData, AttachmentInput, AttachmentRef, Entry, EntryCursor, EntryData, EntryId,
    OptionValue, Patch, Project, Prompt, SearchHit, ThreadId, ThreadRef, ThreadStatus, Timer,
    ToolCall, ToolKind, ToolStatus, TurnId, TurnOrigin, TurnOutcome, TurnStatus, TurnSummary,
    Usage,
};
use viz_server::store::{
    ChildLink, EntryPage, NewThread, NewTimer, Store, StoreError, StoredThread, ThreadPatch,
};

struct TestStore {
    _dir: TempDir,
    store: Store,
}

async fn open_store() -> TestStore {
    let dir = tempfile::tempdir().expect("create temporary directory");
    let store = Store::open(dir.path().join("viz.sqlite"))
        .await
        .expect("open store");
    TestStore { _dir: dir, store }
}

fn prompt(text: &str) -> Prompt {
    Prompt {
        text: text.to_owned(),
        attachments: Vec::new(),
    }
}

const fn usage() -> Usage {
    Usage {
        context_used: Some(12),
        context_size: Some(200),
        input_tokens: Some(3),
        output_tokens: Some(4),
        cached_read_tokens: Some(1),
        cost_usd: Some(0.25),
    }
}

async fn create_thread(store: &Store, title: &str) -> StoredThread {
    let mut thread = NewThread::new("/tmp/work");
    thread.title = title.to_owned();
    store.create_thread(thread).await.expect("create thread")
}

async fn enqueue(store: &Store, thread: &ThreadId, text: &str, origin: TurnOrigin) -> TurnSummary {
    store
        .enqueue_turn(thread.clone(), prompt(text), origin, None)
        .await
        .expect("enqueue turn")
}

async fn start_next(store: &Store, thread: &ThreadId) -> Option<TurnSummary> {
    store
        .start_next_turn(thread.clone())
        .await
        .expect("start next turn")
}

async fn insert_text(
    store: &Store,
    thread: &ThreadId,
    turn_id: Option<&TurnId>,
    text: &str,
) -> Entry {
    store
        .upsert_entry(
            thread.clone(),
            EntryId::new(),
            turn_id.cloned(),
            EntryData::Text {
                text: text.to_owned(),
            },
        )
        .await
        .expect("insert text entry")
}

async fn search(
    store: &Store,
    query: &str,
    thread: Option<&ThreadId>,
    limit: u32,
) -> Vec<SearchHit> {
    store
        .search(query, thread.cloned(), limit)
        .await
        .expect("search")
}

fn tool_entry(status: ToolStatus, output: Option<&str>) -> EntryData {
    EntryData::Tool(ToolCall {
        title: "Run command".to_owned(),
        kind: ToolKind::Bash,
        status,
        command: Some("echo done".to_owned()),
        path: None,
        output: output.map(str::to_owned),
        diff: None,
        truncated: false,
    })
}

fn seqs(page: &EntryPage) -> Vec<i64> {
    page.entries.iter().map(|entry| entry.seq).collect()
}

#[tokio::test]
async fn one_running_turn_invariant_and_finish() {
    let TestStore { _dir, store } = open_store().await;
    let thread = create_thread(&store, "busy").await;
    let id = thread.summary.id;
    let first = enqueue(&store, &id, "first", TurnOrigin::User).await;
    let second = enqueue(&store, &id, "second", TurnOrigin::Agent).await;
    assert_eq!(first.status, TurnStatus::Queued);
    assert_eq!(second.origin, TurnOrigin::Agent);
    let started = start_next(&store, &id).await.expect("a queued turn starts");
    assert_eq!(started.id, first.id);
    assert_eq!(started.status, TurnStatus::Running);
    assert!(start_next(&store, &id).await.is_none());
    let working = store
        .get_thread(id.clone())
        .await
        .expect("get")
        .expect("thread");
    assert_eq!(working.summary.status, ThreadStatus::Working);
    let usage = usage();
    let finished = store
        .finish_turn(first.id.clone(), TurnOutcome::Completed, None, Some(&usage))
        .await
        .expect("finish completed");
    assert_eq!(finished.status, TurnStatus::Completed);
    assert_eq!(finished.usage, Some(usage));
    assert!(finished.ended_at.is_some());
    let next = start_next(&store, &id).await.expect("second starts");
    assert_eq!(next.id, second.id);
    let invalid = store
        .finish_turn(second.id.clone(), TurnOutcome::Failed, None, None)
        .await;
    assert!(matches!(invalid, Err(StoreError::Invalid(_))));
    let failed = store
        .finish_turn(second.id.clone(), TurnOutcome::Failed, Some("boom"), None)
        .await
        .expect("finish failed");
    assert_eq!(failed.status, TurnStatus::Failed);
    assert_eq!(failed.error.as_deref(), Some("boom"));
    assert!(start_next(&store, &id).await.is_none());
    let turns = store.list_turns(id.clone()).await.expect("list turns");
    let expected = vec![first.id, second.id];
    assert_eq!(
        turns.iter().map(|turn| turn.id.clone()).collect::<Vec<_>>(),
        expected
    );
    let erring = store.get_thread(id).await.expect("get").expect("thread");
    assert_eq!(erring.summary.status, ThreadStatus::Error);
}

#[tokio::test]
async fn startup_marks_running_turns_interrupted() {
    let TestStore { _dir, store } = open_store().await;
    let first = create_thread(&store, "first").await;
    let second = create_thread(&store, "second").await;
    let third = create_thread(&store, "third").await;
    let turn_a = enqueue(&store, &first.summary.id, "a", TurnOrigin::User).await;
    start_next(&store, &first.summary.id).await;
    let turn_b = enqueue(&store, &second.summary.id, "b", TurnOrigin::User).await;
    let turn_c = enqueue(&store, &second.summary.id, "c", TurnOrigin::User).await;
    start_next(&store, &second.summary.id).await;
    let turn_d = enqueue(&store, &third.summary.id, "d", TurnOrigin::User).await;
    start_next(&store, &third.summary.id).await;
    store
        .finish_turn(turn_d.id.clone(), TurnOutcome::Completed, None, None)
        .await
        .expect("finish d");
    let changed = store
        .mark_running_interrupted()
        .await
        .expect("mark interrupted");
    assert_eq!(changed, 2);
    let first_turns = store
        .list_turns(first.summary.id.clone())
        .await
        .expect("first turns");
    assert_eq!(first_turns.len(), 1);
    assert_eq!(first_turns[0].id, turn_a.id);
    assert_eq!(first_turns[0].status, TurnStatus::Interrupted);
    assert!(first_turns[0].ended_at.is_some());
    let second_turns = store
        .list_turns(second.summary.id.clone())
        .await
        .expect("second turns");
    assert_eq!(second_turns[0].id, turn_b.id);
    assert_eq!(second_turns[0].status, TurnStatus::Interrupted);
    assert_eq!(second_turns[1].id, turn_c.id);
    assert_eq!(second_turns[1].status, TurnStatus::Queued);
    let third_turns = store
        .list_turns(third.summary.id.clone())
        .await
        .expect("third turns");
    assert_eq!(third_turns[0].status, TurnStatus::Completed);
    let restarted = start_next(&store, &second.summary.id)
        .await
        .expect("queued turn starts after crash");
    assert_eq!(restarted.id, turn_c.id);
    let idle = store
        .get_thread(first.summary.id.clone())
        .await
        .expect("get")
        .expect("thread");
    assert_eq!(idle.summary.status, ThreadStatus::Idle);
}

#[tokio::test]
async fn entry_upsert_updates_tool_call_in_place() {
    let TestStore { _dir, store } = open_store().await;
    let thread = create_thread(&store, "tools").await;
    let id = thread.summary.id;
    let turn = enqueue(&store, &id, "run tool", TurnOrigin::User).await;
    let entry_id = EntryId::new();
    let running = tool_entry(ToolStatus::Running, None);
    let first = store
        .upsert_entry(id.clone(), entry_id.clone(), Some(turn.id.clone()), running)
        .await
        .expect("insert tool");
    let done = tool_entry(ToolStatus::Completed, Some("done output"));
    let second = store
        .upsert_entry(
            id.clone(),
            entry_id.clone(),
            Some(turn.id.clone()),
            done.clone(),
        )
        .await
        .expect("update tool");
    assert_eq!(second.seq, first.seq);
    assert_eq!(second.created_at, first.created_at);
    assert_eq!(second.data, done);
    let page = store
        .read_entries(id.clone(), EntryCursor::Latest, 10)
        .await
        .expect("read entries");
    assert_eq!(page.entries.len(), 1);
    assert_eq!(page.entries[0].seq, first.seq);
    assert_eq!(page.entries[0].data, done);
    assert_eq!(page.turns.len(), 1);
    assert_eq!(page.turns[0].id, turn.id);
    let hits = search(&store, "done output", None, 10).await;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].entry_id, entry_id);
}

#[tokio::test]
async fn cursor_paging_returns_entries_and_turn_summaries() {
    let TestStore { _dir, store } = open_store().await;
    let id = create_thread(&store, "paged").await.summary.id;
    let turn_a = enqueue(&store, &id, "turn a", TurnOrigin::User).await;
    let turn_b = enqueue(&store, &id, "turn b", TurnOrigin::Agent).await;
    let mut inserted = Vec::new();
    for index in 0..6_i64 {
        let turn = if index < 3 { &turn_a } else { &turn_b };
        let entry = insert_text(&store, &id, Some(&turn.id), &format!("entry {index}")).await;
        inserted.push(entry.seq);
    }
    let latest = store
        .read_entries(id.clone(), EntryCursor::Latest, 2)
        .await
        .expect("latest");
    assert_eq!(seqs(&latest), vec![inserted[4], inserted[5]]);
    assert!(latest.has_more);
    assert_eq!(latest.turns.len(), 1);
    assert_eq!(latest.turns[0].id, turn_b.id);
    assert_eq!(latest.turns[0].prompt, prompt("turn b"));
    let before = store
        .read_entries(id.clone(), EntryCursor::Before { seq: inserted[4] }, 2)
        .await
        .expect("before");
    assert_eq!(seqs(&before), vec![inserted[2], inserted[3]]);
    assert!(before.has_more);
    assert_eq!(
        before
            .turns
            .iter()
            .map(|turn| turn.id.clone())
            .collect::<Vec<_>>(),
        vec![turn_a.id.clone(), turn_b.id.clone()]
    );
    let oldest = store
        .read_entries(id.clone(), EntryCursor::Before { seq: inserted[2] }, 2)
        .await
        .expect("oldest");
    assert_eq!(seqs(&oldest), vec![inserted[0], inserted[1]]);
    assert!(!oldest.has_more);
    assert_eq!(oldest.turns.len(), 1);
    assert_eq!(oldest.turns[0].id, turn_a.id);
    let after = store
        .read_entries(id.clone(), EntryCursor::After { seq: inserted[1] }, 2)
        .await
        .expect("after");
    assert_eq!(seqs(&after), vec![inserted[2], inserted[3]]);
    assert!(after.has_more);
    let tail = store
        .read_entries(id.clone(), EntryCursor::After { seq: inserted[3] }, 2)
        .await
        .expect("tail");
    assert_eq!(seqs(&tail), vec![inserted[4], inserted[5]]);
    assert!(!tail.has_more);
    let empty = store
        .read_entries(id, EntryCursor::After { seq: inserted[5] }, 2)
        .await
        .expect("after end");
    assert_eq!(empty.entries.len(), 0);
    assert_eq!(empty.turns.len(), 0);
    assert!(!empty.has_more);
}

#[tokio::test]
async fn fts_search_tracks_updates_and_delete_trigger() {
    let TestStore { _dir, store } = open_store().await;
    let id = create_thread(&store, "Searchable").await.summary.id;
    let other = create_thread(&store, "Other").await.summary.id;
    let entry_id = EntryId::new();
    let entry = store
        .upsert_entry(
            id.clone(),
            entry_id.clone(),
            None,
            EntryData::Text {
                text: "the quick brown fox".to_owned(),
            },
        )
        .await
        .expect("insert entry");
    let hits = search(&store, "quick", None, 10).await;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].thread_id, id);
    assert_eq!(hits[0].entry_id, entry_id);
    assert_eq!(hits[0].entry_seq, entry.seq);
    assert_eq!(hits[0].thread_title, "Searchable");
    assert!(hits[0].snippet.contains("quick"));
    assert_eq!(hits[0].created_at, entry.created_at);
    assert_eq!(search(&store, "quick", Some(&other), 10).await.len(), 0);
    assert_eq!(search(&store, "quick dog", None, 10).await.len(), 0);
    assert_eq!(search(&store, "quick fox", None, 10).await.len(), 1);
    let updated = store
        .upsert_entry(
            id.clone(),
            entry_id.clone(),
            None,
            EntryData::Text {
                text: "slow turtle".to_owned(),
            },
        )
        .await
        .expect("update entry");
    assert_eq!(updated.seq, entry.seq);
    assert_eq!(search(&store, "quick", None, 10).await.len(), 0);
    let hits = search(&store, "turtle", None, 10).await;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].entry_id, entry_id);
    assert!(store.delete_thread(id.clone()).await.expect("delete"));
    assert_eq!(search(&store, "turtle", None, 10).await.len(), 0);
    let page = store
        .read_entries(id, EntryCursor::Latest, 10)
        .await
        .expect("empty page");
    assert_eq!(page.entries.len(), 0);
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario verifies dedup key, primary key, and per-parent scoping"
)]
async fn children_dedup_key_returns_existing_row() {
    let TestStore { _dir, store } = open_store().await;
    let parent = create_thread(&store, "parent").await.summary.id;
    let other_parent = create_thread(&store, "other parent").await.summary.id;
    let first_child = ThreadRef {
        env: "peer".to_owned(),
        thread_id: ThreadId::new(),
    };
    let first = store
        .add_child(
            parent.clone(),
            first_child.clone(),
            Some("spawn-1"),
            "first",
        )
        .await
        .expect("add first child");
    let duplicate = store
        .add_child(
            parent.clone(),
            ThreadRef {
                env: "local".to_owned(),
                thread_id: ThreadId::new(),
            },
            Some("spawn-1"),
            "ignored duplicate",
        )
        .await
        .expect("dedup child");
    assert_eq!(duplicate, first);
    let second = store
        .add_child(
            parent.clone(),
            ThreadRef {
                env: "local".to_owned(),
                thread_id: ThreadId::new(),
            },
            None,
            "second",
        )
        .await
        .expect("second child");
    let third = store
        .add_child(
            parent.clone(),
            ThreadRef {
                env: "local".to_owned(),
                thread_id: ThreadId::new(),
            },
            None,
            "third",
        )
        .await
        .expect("third child");
    assert_ne!(second.child, third.child);
    let same_child = store
        .add_child(parent.clone(), first_child, None, "same child")
        .await
        .expect("duplicate primary key");
    assert_eq!(same_child, first);
    let other = store
        .add_child(
            other_parent.clone(),
            ThreadRef {
                env: "local".to_owned(),
                thread_id: ThreadId::new(),
            },
            Some("spawn-1"),
            "other parent",
        )
        .await
        .expect("same key other parent");
    assert_eq!(other.dedup_key.as_deref(), Some("spawn-1"));
    let children: Vec<ChildLink> = store.list_children(parent).await.expect("list children");
    assert_eq!(children.len(), 3);
    assert!(children.contains(&first));
    assert!(children.contains(&second));
    assert!(children.contains(&third));
    assert_eq!(
        store
            .list_children(other_parent)
            .await
            .expect("list other parent children")
            .len(),
        1
    );
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario deletes a thread and checks every cascading child table"
)]
async fn deleting_thread_cascades_related_rows() {
    let TestStore { _dir, store } = open_store().await;
    let project = store
        .add_project("/tmp/proj", "Proj")
        .await
        .expect("add project");
    let mut new_thread = NewThread::new("/tmp/proj");
    new_thread.title = "cascade".to_owned();
    new_thread.project = Some(project.path);
    new_thread.worktree = Some("/tmp/worktree".to_owned());
    let id = store
        .create_thread(new_thread)
        .await
        .expect("create thread")
        .summary
        .id;
    let turn = enqueue(&store, &id, "cascade prompt", TurnOrigin::User).await;
    insert_text(&store, &id, Some(&turn.id), "cascade searchable").await;
    let input = AttachmentInput {
        name: "note.txt".to_owned(),
        mime: "text/plain".to_owned(),
        data_base64: "aGVsbG8=".to_owned(),
    };
    let attachment: AttachmentRef = store
        .put_attachment(id.clone(), &input)
        .await
        .expect("put attachment");
    store
        .add_child(
            id.clone(),
            ThreadRef {
                env: "local".to_owned(),
                thread_id: ThreadId::new(),
            },
            None,
            "child",
        )
        .await
        .expect("add child");
    assert!(store.delete_thread(id.clone()).await.expect("delete"));
    assert!(!store.delete_thread(id.clone()).await.expect("delete again"));
    assert!(store.get_thread(id.clone()).await.expect("get").is_none());
    assert_eq!(store.list_threads().await.expect("threads").len(), 0);
    assert_eq!(store.list_turns(id.clone()).await.expect("turns").len(), 0);
    assert_eq!(
        store
            .read_entries(id.clone(), EntryCursor::Latest, 10)
            .await
            .expect("entries")
            .entries
            .len(),
        0
    );
    assert!(
        store
            .get_attachment(id.clone(), &attachment.digest)
            .await
            .expect("attachment")
            .is_none()
    );
    assert_eq!(store.list_children(id).await.expect("children").len(), 0);
    assert_eq!(search(&store, "cascade", None, 10).await.len(), 0);
    assert!(
        store
            .remove_project("/tmp/proj")
            .await
            .expect("remove project")
    );
    assert_eq!(store.list_projects().await.expect("projects").len(), 0);
}

#[tokio::test]
async fn projects_add_rename_list_and_remove() {
    let TestStore { _dir, store } = open_store().await;
    let project = store
        .add_project("/tmp/proj", "Proj")
        .await
        .expect("add project");
    assert_eq!(
        project,
        Project {
            path: "/tmp/proj".to_owned(),
            name: "Proj".to_owned(),
        }
    );
    let renamed = store
        .add_project("/tmp/proj", "Renamed")
        .await
        .expect("rename project");
    assert_eq!(renamed.name, "Renamed");
    let second = store
        .add_project("/tmp/alpha", "Alpha")
        .await
        .expect("add second");
    let listed = store.list_projects().await.expect("list projects");
    assert_eq!(
        listed,
        vec![
            Project {
                path: "/tmp/alpha".to_owned(),
                name: "Alpha".to_owned(),
            },
            renamed.clone(),
        ]
    );
    assert!(store.remove_project("/tmp/alpha").await.expect("remove"));
    assert!(
        !store
            .remove_project("/tmp/alpha")
            .await
            .expect("remove again")
    );
    assert_eq!(
        store.list_projects().await.expect("remaining"),
        vec![renamed]
    );
    assert_ne!(second.path, project.path);
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario covers all thread update Patch variants plus archive and move"
)]
async fn thread_creation_and_update_patch_semantics() {
    let TestStore { _dir, store } = open_store().await;
    store
        .add_project("/tmp/proj", "Proj")
        .await
        .expect("add project");
    let mut new_thread = NewThread::new("/tmp/proj");
    new_thread.title = "Hello".to_owned();
    new_thread.project = Some("/tmp/proj".to_owned());
    new_thread.harness = Some("claude".to_owned());
    new_thread.model = Some("sonnet".to_owned());
    new_thread.session_id = Some("sess-0".to_owned());
    new_thread
        .options
        .insert("model".to_owned(), OptionValue::Select("sonnet".to_owned()));
    new_thread
        .options
        .insert("fast".to_owned(), OptionValue::Boolean(true));
    let created = store.create_thread(new_thread).await.expect("create");
    assert_eq!(created.summary.title, "Hello");
    assert_eq!(created.summary.project.as_deref(), Some("/tmp/proj"));
    assert_eq!(created.summary.harness.as_deref(), Some("claude"));
    assert_eq!(created.summary.model.as_deref(), Some("sonnet"));
    assert_eq!(created.summary.status, ThreadStatus::Idle);
    assert_eq!(created.session_id.as_deref(), Some("sess-0"));
    assert_eq!(created.options.len(), 2);
    let options = BTreeMap::from([("model".to_owned(), OptionValue::Select("opus".to_owned()))]);
    let id = created.summary.id;
    let patched = store
        .update_thread(
            id.clone(),
            ThreadPatch {
                title: Some("Patched".to_owned()),
                archived: Some(true),
                unread: Some(true),
                harness: Patch::Clear,
                model: Patch::Set("opus".to_owned()),
                options: Some(options.clone()),
                session_id: Patch::Set("sess-1".to_owned()),
            },
        )
        .await
        .expect("patch");
    assert_eq!(patched.summary.title, "Patched");
    assert!(patched.summary.archived);
    assert!(patched.summary.unread);
    assert_eq!(patched.summary.harness, None);
    assert_eq!(patched.summary.model.as_deref(), Some("opus"));
    assert_eq!(patched.options, options);
    assert_eq!(patched.session_id.as_deref(), Some("sess-1"));
    let unchanged = store
        .update_thread(
            id.clone(),
            ThreadPatch {
                title: Some("Again".to_owned()),
                ..ThreadPatch::default()
            },
        )
        .await
        .expect("unchanged patch");
    assert_eq!(unchanged.summary.title, "Again");
    assert_eq!(unchanged.summary.harness, None);
    assert_eq!(unchanged.summary.model.as_deref(), Some("opus"));
    assert_eq!(unchanged.options, options);
    assert_eq!(unchanged.session_id.as_deref(), Some("sess-1"));
    let cleared = store
        .update_thread(
            id,
            ThreadPatch {
                model: Patch::Clear,
                ..ThreadPatch::default()
            },
        )
        .await
        .expect("clear model");
    assert_eq!(cleared.summary.model, None);
    let missing = store
        .update_thread(ThreadId::new(), ThreadPatch::default())
        .await;
    assert!(matches!(missing, Err(StoreError::NoThread(_))));
}

#[tokio::test]
async fn archive_move_and_project_removal() {
    let TestStore { _dir, store } = open_store().await;
    store
        .add_project("/tmp/proj", "Proj")
        .await
        .expect("add project");
    store
        .add_project("/tmp/other", "Other")
        .await
        .expect("add other");
    let mut new_thread = NewThread::new("/tmp/proj");
    new_thread.project = Some("/tmp/proj".to_owned());
    let id = store
        .create_thread(new_thread)
        .await
        .expect("create")
        .summary
        .id;
    let active = store
        .archive_thread(id.clone(), false)
        .await
        .expect("unarchive");
    assert!(!active.summary.archived);
    let archived = store
        .archive_thread(id.clone(), true)
        .await
        .expect("archive");
    assert!(archived.summary.archived);
    let moved = store
        .move_thread(id.clone(), "/tmp/other", Some("/tmp/other"))
        .await
        .expect("move");
    assert_eq!(moved.summary.cwd, "/tmp/other");
    assert_eq!(moved.summary.project.as_deref(), Some("/tmp/other"));
    assert!(
        store
            .remove_project("/tmp/other")
            .await
            .expect("remove other")
    );
    let unlinked = store
        .get_thread(id.clone())
        .await
        .expect("get")
        .expect("thread");
    assert_eq!(unlinked.summary.project, None);
    let listed = store.list_threads().await.expect("list");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, id);
    let missing = store
        .move_thread(ThreadId::new(), "/tmp/nowhere", None)
        .await;
    assert!(matches!(missing, Err(StoreError::NoThread(_))));
}

#[tokio::test]
async fn attachments_round_trip() {
    let TestStore { _dir, store } = open_store().await;
    let id = create_thread(&store, "attachments").await.summary.id;
    let input = AttachmentInput {
        name: "note.txt".to_owned(),
        mime: "text/plain".to_owned(),
        data_base64: "aGVsbG8=".to_owned(),
    };
    let reference = store
        .put_attachment(id.clone(), &input)
        .await
        .expect("put attachment");
    assert_eq!(reference.digest.len(), 64);
    assert_eq!(reference.name, "note.txt");
    assert_eq!(reference.mime, "text/plain");
    assert_eq!(reference.size, 5);
    let data: AttachmentData = store
        .get_attachment(id.clone(), &reference.digest)
        .await
        .expect("get attachment")
        .expect("attachment exists");
    assert_eq!(data.digest, reference.digest);
    assert_eq!(data.name, "note.txt");
    assert_eq!(data.mime, "text/plain");
    assert_eq!(data.size, 5);
    assert_eq!(data.data_base64, "aGVsbG8=");
    assert!(
        store
            .get_attachment(id, "missing")
            .await
            .expect("missing attachment")
            .is_none()
    );
}

#[tokio::test]
async fn timers_lifecycle() {
    let TestStore { _dir, store } = open_store().await;
    let first = store
        .add_timer(NewTimer::new("bot", 100, "first"))
        .await
        .expect("add first timer");
    let mut second_input = NewTimer::new("bot", 50, "second");
    second_input.recurrence = Some("0 * * * *".to_owned());
    second_input.reply_to = Some("dm-1".to_owned());
    let second = store.add_timer(second_input).await.expect("add second");
    let third = store
        .add_timer(NewTimer::new("other", 200, "third"))
        .await
        .expect("add third");
    let expected: Vec<Timer> = vec![second.clone(), first.clone()];
    assert_eq!(store.due_timers(100).await.expect("due timers"), expected);
    assert_eq!(second.recurrence.as_deref(), Some("0 * * * *"));
    assert_eq!(second.reply_to.as_deref(), Some("dm-1"));
    let bot_timers = store.list_timers(Some("bot")).await.expect("bot timers");
    assert_eq!(bot_timers.len(), 2);
    let all = store.list_timers(None).await.expect("all timers");
    assert_eq!(all.len(), 3);
    assert!(all.contains(&third));
    assert!(
        store
            .delete_timer(first.id.clone())
            .await
            .expect("delete timer")
    );
    assert!(
        !store
            .delete_timer(first.id)
            .await
            .expect("delete timer again")
    );
    assert_eq!(store.list_timers(None).await.expect("remaining").len(), 2);
}
