use std::{collections::BTreeMap, time::Duration};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use tempfile::TempDir;
use viz_protocol::{
    AttachmentData, AttachmentInput, AttachmentRef, Entry, EntryCursor, EntryData, EntryId,
    MAX_ATTACHMENT_BYTES, OptionValue, Patch, Prompt, ThreadId, ThreadRef, ThreadStatus, Timer,
    TimerId, ToolCall, ToolKind, ToolStatus, TurnId, TurnOrigin, TurnStatus, TurnSummary, Usage,
};
use viz_server::store::{
    EntryPage, MAX_PAGE_SIZE, NewThread, Store, StoreError, StoredThread, ThreadPatch,
    ThreadUpdate, TurnCompletion,
};

struct TestStore {
    dir: TempDir,
    store: Store,
}

impl TestStore {
    async fn open() -> Self {
        let dir = tempfile::tempdir().expect("temporary directory");
        let store = Store::open(dir.path().join("viz.sqlite"))
            .await
            .expect("open store");
        Self { dir, store }
    }

    async fn reopen(self) -> Self {
        let Self { dir, store } = self;
        let path = dir.path().join("viz.sqlite");
        drop(store);
        let store = Store::open(path).await.expect("reopen store");
        Self { dir, store }
    }

    async fn raw_fts_matches(&self, term: &str) -> Vec<i64> {
        let pool = sqlx::SqlitePool::connect(&format!(
            "sqlite://{}",
            self.dir.path().join("viz.sqlite").display()
        ))
        .await
        .expect("open raw database");
        let rowids = sqlx::query_scalar::<_, i64>(
            "SELECT rowid FROM entries_fts WHERE entries_fts MATCH ?1 ORDER BY rowid",
        )
        .bind(term)
        .fetch_all(&pool)
        .await
        .expect("raw fts matches");
        pool.close().await;
        rowids
    }
}

fn prompt(text: &str) -> Prompt {
    Prompt {
        text: text.to_owned(),
        attachments: Vec::new(),
    }
}

fn text(value: &str) -> EntryData {
    EntryData::Text {
        text: value.to_owned(),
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

trait PutAttachment {
    async fn put_attachment(
        &self,
        thread_id: ThreadId,
        input: &AttachmentInput,
    ) -> Result<AttachmentRef, StoreError>;
}

impl PutAttachment for Store {
    async fn put_attachment(
        &self,
        thread_id: ThreadId,
        input: &AttachmentInput,
    ) -> Result<AttachmentRef, StoreError> {
        let batch = Self::validate_attachments(std::slice::from_ref(input))?;
        Ok(self
            .put_attachments(thread_id, &batch)
            .await?
            .pop()
            .expect("validated attachment"))
    }
}

async fn create_thread(store: &Store, title: &str) -> StoredThread {
    let mut thread = NewThread::new("/tmp/work", "/tmp/work");
    thread.title = title.to_owned();
    store.create_thread(thread).await.expect("create thread")
}

async fn enqueue(store: &Store, thread: &ThreadId, content: &str) -> TurnSummary {
    store
        .enqueue_turn(thread.clone(), prompt(content), TurnOrigin::User, None)
        .await
        .expect("enqueue turn")
}

async fn insert_text(
    store: &Store,
    thread: &ThreadId,
    turn_id: Option<&TurnId>,
    content: &str,
) -> Entry {
    store
        .upsert_entry(
            thread.clone(),
            EntryId::new(),
            turn_id.cloned(),
            text(content),
        )
        .await
        .expect("insert text entry")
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

fn child(env: &str) -> ThreadRef {
    ThreadRef {
        env: env.to_owned(),
        thread_id: ThreadId::new(),
    }
}

fn timer(bot: &str, due_at: i64, content: &str) -> Timer {
    Timer {
        id: TimerId::new(),
        bot: bot.to_owned(),
        due_at,
        recurrence: None,
        prompt: content.to_owned(),
        reply_to: None,
    }
}

fn seqs(page: &EntryPage) -> Vec<i64> {
    page.entries.iter().map(|entry| entry.seq).collect()
}

#[tokio::test]
async fn thread_creation_and_read() {
    let TestStore { dir: _dir, store } = TestStore::open().await;
    let mut new_thread = NewThread::new("/tmp/proj/src", "/tmp/proj");
    new_thread.title = "Hello".to_owned();
    new_thread.harness = Some("claude".to_owned());
    new_thread.model = Some("sonnet".to_owned());
    new_thread.session_id = Some("sess-0".to_owned());
    new_thread
        .options
        .insert("model".to_owned(), OptionValue::Select("sonnet".to_owned()));
    let created = store.create_thread(new_thread).await.expect("create");
    assert_eq!(created.summary.title, "Hello");
    assert_eq!(created.summary.repo, "/tmp/proj");
    assert_eq!(created.summary.cwd, "/tmp/proj/src");
    assert_eq!(created.summary.harness.as_deref(), Some("claude"));
    assert_eq!(created.summary.status, ThreadStatus::Idle);
    assert_eq!(created.session_id.as_deref(), Some("sess-0"));
    assert_eq!(created.options.len(), 1);
    assert_eq!(
        store
            .get_thread(created.summary.id.clone())
            .await
            .expect("get thread")
            .expect("thread exists"),
        created
    );
    assert_eq!(
        store.list_threads().await.expect("list threads"),
        vec![created.summary.clone()]
    );
}

#[tokio::test]
async fn thread_update_patch_semantics() {
    let TestStore { dir: _dir, store } = TestStore::open().await;
    let mut new_thread = NewThread::new("/tmp/work", "/tmp/work");
    new_thread.harness = Some("claude".to_owned());
    new_thread.model = Some("sonnet".to_owned());
    new_thread.session_id = Some("sess-0".to_owned());
    new_thread
        .options
        .insert("model".to_owned(), OptionValue::Select("sonnet".to_owned()));
    let id = store
        .create_thread(new_thread)
        .await
        .expect("create")
        .summary
        .id;
    let options = BTreeMap::from([("model".to_owned(), OptionValue::Select("opus".to_owned()))]);
    let ThreadUpdate {
        thread: patched,
        execution_changed,
    } = store
        .update_thread(
            id.clone(),
            ThreadPatch {
                title: Some("Patched".to_owned()),
                archived: Some(true),
                unread: Some(true),
                harness: Patch::Clear,
                model: Patch::Set("opus".to_owned()),
                options: Some(options.clone()),
                permissions: None,
            },
        )
        .await
        .expect("update thread");
    assert_eq!(patched.summary.title, "Patched");
    assert!(patched.summary.archived);
    assert!(patched.summary.unread);
    assert_eq!(patched.summary.harness, None);
    assert_eq!(patched.summary.model.as_deref(), Some("opus"));
    assert_eq!(patched.options, options);
    assert!(execution_changed);
    assert_eq!(patched.session_id, None);
    let unchanged = store
        .update_thread(
            id.clone(),
            ThreadPatch {
                title: Some("Again".to_owned()),
                ..ThreadPatch::default()
            },
        )
        .await
        .expect("update thread")
        .thread;
    assert_eq!(unchanged.summary.title, "Again");
    assert_eq!(unchanged.summary.model.as_deref(), Some("opus"));
    assert_eq!(unchanged.options, options);
    assert_eq!(unchanged.session_id, None);
}

#[tokio::test]
async fn active_execution_update_rolls_back_settings_and_session() {
    let TestStore { dir: _dir, store } = TestStore::open().await;
    let mut new_thread = NewThread::new("/tmp/work", "/tmp/work");
    new_thread.harness = Some("claude".to_owned());
    new_thread.model = Some("sonnet".to_owned());
    new_thread.session_id = Some("sess-0".to_owned());
    let id = store
        .create_thread(new_thread)
        .await
        .expect("create thread")
        .summary
        .id;
    let _turn = enqueue(&store, &id, "work").await;
    store
        .start_next_turn(id.clone())
        .await
        .expect("start turn")
        .expect("running turn");
    let before = store
        .get_thread(id.clone())
        .await
        .expect("get thread")
        .expect("thread");
    let error = store
        .update_thread(
            id.clone(),
            ThreadPatch {
                model: Patch::Set("opus".to_owned()),
                ..ThreadPatch::default()
            },
        )
        .await
        .expect_err("active execution update rejected");
    assert!(matches!(error, StoreError::Invalid(_)));
    let after = store
        .get_thread(id)
        .await
        .expect("get thread")
        .expect("thread");
    assert_eq!(after.summary.model, before.summary.model);
    assert_eq!(after.session_id, before.session_id);
    assert_eq!(after.summary.updated_at, before.summary.updated_at);
}

#[tokio::test]
async fn session_id_update_is_narrow() {
    let TestStore { dir: _dir, store } = TestStore::open().await;
    let mut thread = NewThread::new("/tmp/work", "/tmp/work");
    thread.title = "narrow".to_owned();
    thread.options = BTreeMap::from([("model".to_owned(), OptionValue::Select("opus".to_owned()))]);
    thread.session_id = Some("old".to_owned());
    let id = store
        .create_thread(thread)
        .await
        .expect("create thread")
        .summary
        .id;
    let before = store
        .get_thread(id.clone())
        .await
        .expect("get thread")
        .expect("thread");
    store
        .set_session_id(id.clone(), Some("new"))
        .await
        .expect("set session");
    let after = store
        .get_thread(id.clone())
        .await
        .expect("get thread")
        .expect("thread");
    assert_eq!(after.session_id.as_deref(), Some("new"));
    assert_eq!(after.summary.updated_at, before.summary.updated_at);
    assert_eq!(after.options, before.options);
    assert_eq!(after.permissions, before.permissions);
    assert!(matches!(
        store.set_session_id(ThreadId::new(), Some("missing")).await,
        Err(StoreError::NoThread(_))
    ));
}

#[tokio::test]
async fn thread_patch_skips_updated_at_for_empty_or_unread_only() {
    let TestStore { dir: _dir, store } = TestStore::open().await;
    let created = create_thread(&store, "untouched").await;
    std::thread::sleep(Duration::from_millis(5));
    let unread = store
        .update_thread(
            created.summary.id.clone(),
            ThreadPatch {
                unread: Some(true),
                ..ThreadPatch::default()
            },
        )
        .await
        .expect("update thread")
        .thread;
    assert!(unread.summary.unread);
    assert_eq!(unread.summary.updated_at, created.summary.updated_at);
    let empty = store
        .update_thread(created.summary.id.clone(), ThreadPatch::default())
        .await
        .expect("update thread")
        .thread;
    assert_eq!(empty.summary.updated_at, created.summary.updated_at);
    std::thread::sleep(Duration::from_millis(5));
    let titled = store
        .update_thread(
            created.summary.id.clone(),
            ThreadPatch {
                title: Some("Changed".to_owned()),
                ..ThreadPatch::default()
            },
        )
        .await
        .expect("update thread")
        .thread;
    assert_eq!(titled.summary.title, "Changed");
    assert!(titled.summary.updated_at > created.summary.updated_at);
}

#[tokio::test]
async fn move_updates_cwd_and_repo() {
    let TestStore { dir: _dir, store } = TestStore::open().await;
    let id = create_thread(&store, "movable").await.summary.id;
    let moved = store
        .move_thread(id.clone(), "/tmp/other/src", "/tmp/other")
        .await
        .expect("move");
    assert_eq!(moved.summary.cwd, "/tmp/other/src");
    assert_eq!(moved.summary.repo, "/tmp/other");
    let fetched = store
        .get_thread(id)
        .await
        .expect("get thread")
        .expect("thread exists");
    assert_eq!(fetched.summary, moved.summary);
    assert!(matches!(
        store
            .move_thread(ThreadId::new(), "/tmp/nowhere", "/tmp/nowhere")
            .await,
        Err(StoreError::NoThread(_))
    ));
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario covers FIFO claiming, completion, status, and listing"
)]
async fn one_running_turn_invariant_and_completion() {
    let TestStore { dir: _dir, store } = TestStore::open().await;
    let id = create_thread(&store, "busy").await.summary.id;
    let first = enqueue(&store, &id, "first").await;
    let second = store
        .enqueue_turn(id.clone(), prompt("second"), TurnOrigin::Agent, None)
        .await
        .expect("enqueue turn");
    assert_eq!(first.status, TurnStatus::Queued);
    assert_eq!(second.origin, TurnOrigin::Agent);
    let started = store
        .start_next_turn(id.clone())
        .await
        .expect("start next turn")
        .expect("a queued turn starts");
    assert_eq!(started.summary.id, first.id);
    assert_eq!(started.summary.status, TurnStatus::Running);
    assert!(
        store
            .start_next_turn(id.clone())
            .await
            .expect("start next turn")
            .is_none()
    );
    assert_eq!(
        store
            .get_thread(id.clone())
            .await
            .expect("get thread")
            .expect("thread exists")
            .summary
            .status,
        ThreadStatus::Working
    );
    let usage = usage();
    let finished = store
        .finish_turn(first.id.clone(), TurnCompletion::Completed, Some(&usage))
        .await
        .expect("finish completed");
    assert_eq!(finished.status, TurnStatus::Completed);
    assert_eq!(finished.usage, Some(usage));
    assert!(finished.ended_at.is_some());
    let next = store
        .start_next_turn(id.clone())
        .await
        .expect("start next turn")
        .expect("second starts");
    assert_eq!(next.summary.id, second.id);
    let failed = store
        .finish_turn(
            second.id.clone(),
            TurnCompletion::Failed {
                error: "boom".to_owned(),
            },
            None,
        )
        .await
        .expect("finish failed");
    assert_eq!(failed.status, TurnStatus::Failed);
    assert_eq!(failed.error.as_deref(), Some("boom"));
    assert!(
        store
            .start_next_turn(id.clone())
            .await
            .expect("start next turn")
            .is_none()
    );
    let turns = store.list_turns(id.clone()).await.expect("list turns");
    assert_eq!(
        turns.iter().map(|turn| turn.id.clone()).collect::<Vec<_>>(),
        vec![first.id, second.id]
    );
    assert_eq!(
        store
            .get_thread(id.clone())
            .await
            .expect("get thread")
            .expect("thread exists")
            .summary
            .status,
        ThreadStatus::Error
    );
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario covers interruption, FIFO preservation, and Discord routing across reopen"
)]
async fn restart_interrupts_and_preserves_fifo_and_discord_routing() {
    let test = TestStore::open().await;
    let id = create_thread(&test.store, "restart").await.summary.id;
    let running = enqueue(&test.store, &id, "running").await;
    test.store
        .start_next_turn(id.clone())
        .await
        .expect("start next turn");
    let discord = test
        .store
        .enqueue_turn(
            id.clone(),
            prompt("hello dm"),
            TurnOrigin::Discord,
            Some("dm-42"),
        )
        .await
        .expect("enqueue turn");
    let third = enqueue(&test.store, &id, "third").await;
    let test = test.reopen().await;
    assert_eq!(
        test.store
            .mark_running_interrupted()
            .await
            .expect("mark interrupted"),
        1
    );
    let turns = test.store.list_turns(id.clone()).await.expect("turns");
    assert_eq!(turns[0].id, running.id);
    assert_eq!(turns[0].status, TurnStatus::Interrupted);
    assert!(turns[0].ended_at.is_some());
    assert_eq!(turns[1].id, discord.id);
    assert_eq!(turns[1].status, TurnStatus::Queued);
    assert_eq!(turns[2].id, third.id);
    assert_eq!(turns[2].status, TurnStatus::Queued);
    let started = test
        .store
        .start_next_turn(id.clone())
        .await
        .expect("start next turn")
        .expect("first queued turn after restart");
    assert_eq!(started.summary.id, discord.id);
    assert_eq!(started.summary.origin, TurnOrigin::Discord);
    assert_eq!(started.reply_to.as_deref(), Some("dm-42"));
    assert!(
        test.store
            .start_next_turn(id.clone())
            .await
            .expect("start next turn")
            .is_none()
    );
    test.store
        .finish_turn(discord.id.clone(), TurnCompletion::Completed, None)
        .await
        .expect("finish discord turn");
    let next = test
        .store
        .start_next_turn(id.clone())
        .await
        .expect("start next turn")
        .expect("third queued turn starts");
    assert_eq!(next.summary.id, third.id);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_start_next_claims_one_turn() {
    let TestStore { dir: _dir, store } = TestStore::open().await;
    let id = create_thread(&store, "race").await.summary.id;
    let first = enqueue(&store, &id, "first").await;
    enqueue(&store, &id, "second").await;
    let left = tokio::spawn({
        let store = store.clone();
        let id = id.clone();
        async move { store.start_next_turn(id).await }
    });
    let right = tokio::spawn({
        let store = store.clone();
        let id = id.clone();
        async move { store.start_next_turn(id).await }
    });
    let left = left.await.expect("join left").expect("claim left");
    let right = right.await.expect("join right").expect("claim right");
    assert_ne!(left.is_some(), right.is_some());
    assert_eq!(left.or(right).expect("one starts").summary.id, first.id);
    let turns = store.list_turns(id).await.expect("list turns");
    let count = |status| turns.iter().filter(|turn| turn.status == status).count();
    assert_eq!(count(TurnStatus::Running), 1);
    assert_eq!(count(TurnStatus::Queued), 1);
}

#[tokio::test]
async fn entry_upsert_updates_tool_call_in_place() {
    let TestStore { dir: _dir, store } = TestStore::open().await;
    let id = create_thread(&store, "tools").await.summary.id;
    let turn = enqueue(&store, &id, "run tool").await;
    let entry_id = EntryId::new();
    let first = store
        .upsert_entry(
            id.clone(),
            entry_id.clone(),
            Some(turn.id.clone()),
            tool_entry(ToolStatus::Running, None),
        )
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
    assert_eq!(page.entries[0].data, done);
    assert_eq!(page.turns[0].id, turn.id);
    let hits = store.search("done output", None, 10).await.expect("search");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].entry_id, entry_id);
}

#[tokio::test]
async fn entry_rejects_cross_thread_turns_and_turn_reassignment() {
    let TestStore { dir: _dir, store } = TestStore::open().await;
    let thread_a = create_thread(&store, "a").await.summary.id;
    let thread_b = create_thread(&store, "b").await.summary.id;
    let turn_a = enqueue(&store, &thread_a, "a").await;
    let turn_a2 = enqueue(&store, &thread_a, "a2").await;
    let turn_b = enqueue(&store, &thread_b, "b").await;
    let entry_id = EntryId::new();
    let error = store
        .upsert_entry(
            thread_a.clone(),
            entry_id.clone(),
            Some(turn_b.id.clone()),
            text("cross thread"),
        )
        .await
        .expect_err("cross-thread insert rejected");
    assert!(matches!(error, StoreError::Invalid(_)));
    let empty = store
        .read_entries(thread_a.clone(), EntryCursor::Latest, 10)
        .await
        .expect("read entries");
    assert_eq!(empty.entries.len(), 0);
    let inserted = store
        .upsert_entry(
            thread_a.clone(),
            entry_id.clone(),
            Some(turn_a.id.clone()),
            text("original"),
        )
        .await
        .expect("insert");
    for turn_id in [Some(turn_a2.id.clone()), Some(turn_b.id.clone()), None] {
        let error = store
            .upsert_entry(thread_a.clone(), entry_id.clone(), turn_id, text("changed"))
            .await
            .expect_err("turn association immutable");
        assert!(matches!(error, StoreError::Invalid(_)));
    }
    let updated = store
        .upsert_entry(
            thread_a.clone(),
            entry_id,
            Some(turn_a.id.clone()),
            text("updated"),
        )
        .await
        .expect("same turn update");
    assert_eq!(updated.seq, inserted.seq);
    let page = store
        .read_entries(thread_a.clone(), EntryCursor::Latest, 10)
        .await
        .expect("read entries");
    assert_eq!(page.entries.len(), 1);
    assert_eq!(page.entries[0].turn_id.as_ref(), Some(&turn_a.id));
    assert_eq!(page.entries[0].data, updated.data);
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario covers latest, before, and after paging with turn summaries"
)]
async fn cursor_paging_returns_entries_and_turn_summaries() {
    let TestStore { dir: _dir, store } = TestStore::open().await;
    let id = create_thread(&store, "paged").await.summary.id;
    let turn_a = enqueue(&store, &id, "turn a").await;
    let turn_b = store
        .enqueue_turn(id.clone(), prompt("turn b"), TurnOrigin::Agent, None)
        .await
        .expect("enqueue turn");
    let mut inserted = Vec::new();
    for index in 0..6_i64 {
        let turn = if index < 3 { &turn_a } else { &turn_b };
        let entry = insert_text(&store, &id, Some(&turn.id), &format!("entry {index}")).await;
        inserted.push(entry.seq);
    }
    let latest = store
        .read_entries(id.clone(), EntryCursor::Latest, 2)
        .await
        .expect("read entries");
    assert_eq!(seqs(&latest), vec![inserted[4], inserted[5]]);
    assert!(latest.has_more);
    assert_eq!(latest.turns.len(), 1);
    assert_eq!(latest.turns[0].id, turn_b.id);
    let before = store
        .read_entries(id.clone(), EntryCursor::Before { seq: inserted[4] }, 2)
        .await
        .expect("read entries");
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
        .expect("read entries");
    assert_eq!(seqs(&oldest), vec![inserted[0], inserted[1]]);
    assert!(!oldest.has_more);
    assert_eq!(oldest.turns.len(), 1);
    let after = store
        .read_entries(id.clone(), EntryCursor::After { seq: inserted[1] }, 2)
        .await
        .expect("read entries");
    assert_eq!(seqs(&after), vec![inserted[2], inserted[3]]);
    assert!(after.has_more);
    let tail = store
        .read_entries(id.clone(), EntryCursor::After { seq: inserted[3] }, 2)
        .await
        .expect("read entries");
    assert_eq!(seqs(&tail), vec![inserted[4], inserted[5]]);
    assert!(!tail.has_more);
    let empty = store
        .read_entries(id.clone(), EntryCursor::After { seq: inserted[5] }, 2)
        .await
        .expect("read entries");
    assert_eq!(empty.entries.len(), 0);
    assert_eq!(empty.turns.len(), 0);
    assert!(!empty.has_more);
}

#[tokio::test]
async fn page_and_search_limits_are_bounded_and_nonzero() {
    let TestStore { dir: _dir, store } = TestStore::open().await;
    let id = create_thread(&store, "limits").await.summary.id;
    insert_text(&store, &id, None, "needle").await;
    for limit in [0, MAX_PAGE_SIZE + 1] {
        let page_error = store
            .read_entries(id.clone(), EntryCursor::Latest, limit)
            .await
            .expect_err("invalid page limit");
        assert!(matches!(page_error, StoreError::Invalid(_)));
        let search_error = store
            .search("needle", None, limit)
            .await
            .expect_err("invalid search limit");
        assert!(matches!(search_error, StoreError::Invalid(_)));
    }
    let max_page = store
        .read_entries(id.clone(), EntryCursor::Latest, MAX_PAGE_SIZE)
        .await
        .expect("read entries");
    assert_eq!(max_page.entries.len(), 1);
    assert_eq!(
        store
            .search("needle", None, MAX_PAGE_SIZE)
            .await
            .expect("search")
            .len(),
        1
    );
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario covers search filters, updates, and bounded excerpts"
)]
async fn fts_search_tracks_updates_and_filters() {
    let TestStore { dir: _dir, store } = TestStore::open().await;
    let id = create_thread(&store, "Searchable").await.summary.id;
    let other = create_thread(&store, "Other").await.summary.id;
    let entry_id = EntryId::new();
    let entry = store
        .upsert_entry(
            id.clone(),
            entry_id.clone(),
            None,
            text("the quick brown fox"),
        )
        .await
        .expect("insert entry");
    let hits = store.search("quick", None, 10).await.expect("search");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].thread_id, id);
    assert_eq!(hits[0].entry_id, entry_id);
    assert_eq!(hits[0].entry_seq, entry.seq);
    assert_eq!(hits[0].thread_title, "Searchable");
    assert!(hits[0].snippet.contains("quick"));
    assert_eq!(
        store
            .search("quick", Some(other.clone()), 10)
            .await
            .expect("search")
            .len(),
        0
    );
    assert_eq!(
        store
            .search("quick dog", None, 10)
            .await
            .expect("search")
            .len(),
        0
    );
    assert_eq!(
        store
            .search("quick fox", None, 10)
            .await
            .expect("search")
            .len(),
        1
    );
    let updated = store
        .upsert_entry(id.clone(), entry_id.clone(), None, text("slow turtle"))
        .await
        .expect("update entry");
    assert_eq!(updated.seq, entry.seq);
    assert_eq!(
        store.search("quick", None, 10).await.expect("search").len(),
        0
    );
    assert_eq!(
        store
            .search("turtle", None, 10)
            .await
            .expect("search")
            .len(),
        1
    );
    let long = format!("needle {}", "x".repeat(300));
    insert_text(&store, &id, None, &long).await;
    let hits = store.search("needle", None, 10).await.expect("search");
    assert_eq!(hits.len(), 1);
    assert!(hits[0].snippet.starts_with("needle "));
    assert!(hits[0].snippet.ends_with('…'));
    assert_eq!(hits[0].snippet.chars().count(), 161);
}

#[tokio::test]
async fn fts_deletion_cleans_index_without_breaking_ranking() {
    let test = TestStore::open().await;
    let store = &test.store;
    let doomed = create_thread(store, "doomed").await.summary.id;
    let doomed_entry = insert_text(store, &doomed, None, "doomed searchable phrase").await;
    let blank = store
        .upsert_entry(doomed.clone(), EntryId::new(), None, text(""))
        .await
        .expect("insert blank entry");
    assert_ne!(blank.seq, doomed_entry.seq);
    let survivor = create_thread(store, "survivor").await.summary.id;
    let first = insert_text(store, &survivor, None, "survivor alpha").await;
    let second = insert_text(store, &survivor, None, "survivor beta").await;
    assert_eq!(test.raw_fts_matches("doomed").await, vec![doomed_entry.seq]);
    assert_eq!(
        test.raw_fts_matches("survivor").await,
        vec![first.seq, second.seq]
    );
    assert!(store.delete_thread(doomed).await.expect("delete doomed"));
    assert_eq!(test.raw_fts_matches("doomed").await.len(), 0);
    assert_eq!(
        test.raw_fts_matches("survivor").await,
        vec![first.seq, second.seq]
    );
    let hits = store.search("survivor", None, 10).await.expect("search");
    assert_eq!(hits.len(), 2);
    assert!(hits.iter().all(|hit| hit.thread_id == survivor));
    assert_eq!(
        store
            .search("doomed", None, 10)
            .await
            .expect("search")
            .len(),
        0
    );
}

#[tokio::test]
async fn children_dedup_key_returns_existing_row() {
    let TestStore { dir: _dir, store } = TestStore::open().await;
    let parent = create_thread(&store, "parent").await.summary.id;
    let first_child = child("peer");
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
        .add_child(parent.clone(), child("local"), Some("spawn-1"), "duplicate")
        .await
        .expect("dedup child");
    assert_eq!(duplicate, first);
    let second = store
        .add_child(parent.clone(), child("local"), None, "second")
        .await
        .expect("second child");
    let third = store
        .add_child(parent.clone(), child("local"), None, "third")
        .await
        .expect("third child");
    assert_ne!(second.child, third.child);
    let conflict = store
        .add_child(
            parent.clone(),
            second.child.clone(),
            Some("other-key"),
            "conflict",
        )
        .await
        .expect_err("different dedup key rejected");
    assert!(matches!(conflict, StoreError::Invalid(_)));
    let children = store.list_children(parent).await.expect("list children");
    assert_eq!(children.len(), 3);
    assert!(children.contains(&first));
    assert!(children.contains(&second));
    assert!(children.contains(&third));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_child_dedup_returns_winner() {
    let TestStore { dir: _dir, store } = TestStore::open().await;
    let parent = create_thread(&store, "parent").await.summary.id;
    let left = tokio::spawn({
        let store = store.clone();
        let parent = parent.clone();
        async move {
            store
                .add_child(parent, child("local"), Some("key"), "left")
                .await
        }
    });
    let right = tokio::spawn({
        let store = store.clone();
        let parent = parent.clone();
        async move {
            store
                .add_child(parent, child("peer"), Some("key"), "right")
                .await
        }
    });
    let left = left.await.expect("join left").expect("left child");
    let right = right.await.expect("join right").expect("right child");
    assert_eq!(left, right);
    assert_eq!(
        store.list_children(parent).await.expect("children"),
        vec![left]
    );
}

#[tokio::test]
async fn deleting_thread_cascades_related_rows() {
    let TestStore { dir: _dir, store } = TestStore::open().await;
    let mut new_thread = NewThread::new("/tmp/work", "/tmp/work");
    new_thread.title = "cascade".to_owned();
    new_thread.worktree = Some("/tmp/worktree".to_owned());
    let id = store
        .create_thread(new_thread)
        .await
        .expect("create thread")
        .summary
        .id;
    let turn = enqueue(&store, &id, "cascade prompt").await;
    insert_text(&store, &id, Some(&turn.id), "cascade searchable").await;
    let input = AttachmentInput {
        name: "note.txt".to_owned(),
        mime: "text/plain".to_owned(),
        data_base64: "aGVsbG8=".to_owned(),
    };
    let attachment = store
        .put_attachment(id.clone(), &input)
        .await
        .expect("put attachment");
    store
        .add_child(id.clone(), child("local"), None, "child")
        .await
        .expect("add child");
    assert!(store.delete_thread(id.clone()).await.expect("delete"));
    assert!(!store.delete_thread(id.clone()).await.expect("delete again"));
    assert!(store.get_thread(id.clone()).await.expect("get").is_none());
    assert_eq!(store.list_threads().await.expect("threads").len(), 0);
    assert_eq!(store.list_turns(id.clone()).await.expect("turns").len(), 0);
    let entries = store
        .read_entries(id.clone(), EntryCursor::Latest, 10)
        .await
        .expect("read entries");
    assert_eq!(entries.entries.len(), 0);
    let missing = store
        .get_attachment(id.clone(), &attachment.digest)
        .await
        .expect("attachment");
    assert!(missing.is_none());
    assert_eq!(store.list_children(id).await.expect("children").len(), 0);
    assert_eq!(
        store
            .search("cascade", None, 10)
            .await
            .expect("search")
            .len(),
        0
    );
}

#[tokio::test]
async fn attachments_round_trip() {
    let TestStore { dir: _dir, store } = TestStore::open().await;
    let id = create_thread(&store, "attachments").await.summary.id;
    let input = AttachmentInput {
        name: "note.txt".to_owned(),
        mime: "text/plain".to_owned(),
        data_base64: "aGVsbG8=".to_owned(),
    };
    let reference: AttachmentRef = store
        .put_attachment(id.clone(), &input)
        .await
        .expect("put attachment");
    assert_eq!(
        reference.digest,
        "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
    );
    let duplicate = AttachmentInput {
        name: "other.bin".to_owned(),
        mime: "image/png".to_owned(),
        data_base64: "aGVsbG8=".to_owned(),
    };
    assert_eq!(
        store
            .put_attachment(id.clone(), &duplicate)
            .await
            .expect("first metadata wins"),
        reference
    );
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
    let invalid = AttachmentInput {
        name: "bad.txt".to_owned(),
        mime: "text/plain".to_owned(),
        data_base64: "not base64!".to_owned(),
    };
    let error = store
        .put_attachment(id, &invalid)
        .await
        .expect_err("invalid base64 rejected");
    assert!(matches!(error, StoreError::Invalid(_)));
}

#[tokio::test]
async fn attachment_cap_boundary() {
    let TestStore { dir: _dir, store } = TestStore::open().await;
    let id = create_thread(&store, "limits").await.summary.id;
    let cap = usize::try_from(MAX_ATTACHMENT_BYTES).expect("cap fits usize");
    let max_encoded = cap.div_ceil(3) * 4;
    let oversized = AttachmentInput {
        name: "big.bin".to_owned(),
        mime: "application/octet-stream".to_owned(),
        data_base64: "A".repeat(max_encoded + 1),
    };
    let error = store
        .put_attachment(id.clone(), &oversized)
        .await
        .expect_err("oversized encoded length rejected");
    assert!(matches!(error, StoreError::Invalid(ref message) if message.contains("exceeds")));
    let exact = AttachmentInput {
        name: "exact.bin".to_owned(),
        mime: "application/octet-stream".to_owned(),
        data_base64: STANDARD.encode(vec![b'a'; cap]),
    };
    let exact_ref = store
        .put_attachment(id.clone(), &exact)
        .await
        .expect("cap accepted");
    assert_eq!(exact_ref.size, MAX_ATTACHMENT_BYTES);
    let too_big = AttachmentInput {
        name: "over.bin".to_owned(),
        mime: "application/octet-stream".to_owned(),
        data_base64: STANDARD.encode(vec![b'a'; cap + 1]),
    };
    let error = store
        .put_attachment(id, &too_big)
        .await
        .expect_err("cap plus one rejected");
    assert!(matches!(error, StoreError::Invalid(_)));
}

#[tokio::test]
async fn timers_lifecycle() {
    let TestStore { dir: _dir, store } = TestStore::open().await;
    let first = store
        .upsert_timer(timer("bot", 100, "first"))
        .await
        .expect("add first timer");
    let mut second_input = timer("bot", 50, "second");
    second_input.recurrence = Some("0 * * * *".to_owned());
    second_input.reply_to = Some("dm-1".to_owned());
    let second = store.upsert_timer(second_input).await.expect("add second");
    let third = store
        .upsert_timer(timer("other", 200, "third"))
        .await
        .expect("add third");
    let expected: Vec<Timer> = vec![second.clone(), first.clone()];
    assert_eq!(store.due_timers(100).await.expect("due timers"), expected);
    assert_eq!(second.recurrence.as_deref(), Some("0 * * * *"));
    assert_eq!(second.reply_to.as_deref(), Some("dm-1"));
    assert_eq!(store.list_timers(Some("bot")).await.expect("bot").len(), 2);
    let all = store.list_timers(None).await.expect("all timers");
    assert_eq!(all.len(), 3);
    assert!(all.contains(&third));
    assert!(store.delete_timer(first.id.clone()).await.expect("delete"));
    assert!(!store.delete_timer(first.id).await.expect("delete again"));
    assert_eq!(store.list_timers(None).await.expect("remaining").len(), 2);
}
