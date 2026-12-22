//! Integration tests for unified `@` completion ranking and tokens.

#[path = "../../viz-client/tests/support/mod.rs"]
mod support;

use support::{
    ServerData, TestServer, fast_options, sample_bot, sample_harness, sample_snapshot,
    sample_thread,
};
use tokio::sync::mpsc;
use viz_app::{
    completion::{
        MentionItem, MentionKind, MentionSources, accept_mention, complete_mention, mention_token,
        rank_mentions, short_thread_id,
    },
    protocol::{FileEntry, FileEntryKind, Request, ThreadId, ThreadSummary, methods},
};
use viz_client::WorkspaceClient;

fn file_entry(path: &str, kind: FileEntryKind) -> FileEntry {
    let name = path.rsplit('/').next().unwrap_or(path).to_owned();
    FileEntry {
        name,
        path: path.into(),
        kind,
        size: 0,
    }
}

const fn file_sources(files: &[FileEntry]) -> MentionSources<'_> {
    MentionSources {
        files,
        threads: &[],
        bots: &[],
        harnesses: &[],
    }
}

#[test]
fn files_rank_by_name_path_and_kind() {
    let files = vec![
        file_entry("src/main.rs", FileEntryKind::File),
        file_entry("src/lib.rs", FileEntryKind::File),
        file_entry("src/domain/mod.rs", FileEntryKind::File),
        file_entry("README.md", FileEntryKind::File),
        file_entry("src", FileEntryKind::Directory),
    ];
    let items = rank_mentions("main", &file_sources(&files), 10);
    assert_ne!(items.len(), 0);
    assert_eq!(items[0].label, "main.rs");
    assert_eq!(
        items[0].kind,
        MentionKind::File {
            path: "src/main.rs".into(),
            kind: FileEntryKind::File,
        }
    );
    assert_eq!(items[0].detail.as_deref(), Some("src"));
    assert_eq!(items[0].insert, "@src/main.rs");

    let readme = rank_mentions("readme", &file_sources(&files), 10);
    assert_eq!(readme.len(), 1);
    assert_eq!(readme[0].label, "README.md");
    assert_eq!(readme[0].insert, "@README.md");

    assert_eq!(rank_mentions("zzzz", &file_sources(&files), 10).len(), 0);

    let limited = rank_mentions("", &file_sources(&files), 2);
    assert_eq!(limited.len(), 2);
    assert!(
        limited
            .iter()
            .all(|item| matches!(item.kind, MentionKind::File { .. }))
    );

    let directory = rank_mentions("src", &file_sources(&files), 10)
        .into_iter()
        .find(|item| {
            item.kind
                == MentionKind::File {
                    path: "src".into(),
                    kind: FileEntryKind::Directory,
                }
        })
        .expect("directory candidate");
    assert_eq!(directory.insert, "@src/");
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one test covers threads, bots, and model ranking across sources"
)]
fn threads_bots_and_models_rank_and_filter() {
    let thread = ThreadId::new();
    let mut active = sample_thread(thread.clone(), "Fix Raft election");
    active.status = viz_app::protocol::ThreadStatus::Working;
    let mut archived = sample_thread(ThreadId::new(), "Raft archived");
    archived.archived = true;
    let mut bot_thread = sample_thread(ThreadId::new(), "Raft bot home");
    bot_thread.bot = Some("keeper".into());
    let threads: Vec<ThreadSummary> = vec![active, archived, bot_thread];

    let sources = MentionSources {
        files: &[],
        threads: &threads,
        bots: &[],
        harnesses: &[],
    };
    let items = rank_mentions("raft", &sources, 10);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].label, "Fix Raft election");
    assert_eq!(items[0].kind, MentionKind::Thread { id: thread.clone() });
    assert_eq!(
        items[0].detail.as_deref(),
        Some(short_thread_id(&thread).as_str())
    );
    assert_eq!(items[0].insert, format!("@{}", thread.as_str()));

    let bots = vec![sample_bot("keeper", "Keeper", ThreadId::new())];
    let sources = MentionSources {
        files: &[],
        threads: &[],
        bots: &bots,
        harnesses: &[],
    };
    let bot_items = rank_mentions("keep", &sources, 10);
    assert_eq!(bot_items.len(), 1);
    assert_eq!(
        bot_items[0].kind,
        MentionKind::Bot {
            handle: "keeper".into(),
        }
    );
    assert_eq!(bot_items[0].insert, "@keeper");
    assert_eq!(bot_items[0].label, "Keeper");

    let harnesses = vec![sample_harness()];
    let sources = MentionSources {
        files: &[],
        threads: &[],
        bots: &[],
        harnesses: &harnesses,
    };
    let opus = rank_mentions("opus", &sources, 10);
    assert_eq!(opus.len(), 1);
    assert_eq!(
        opus[0].kind,
        MentionKind::Model {
            harness: "echo".into(),
            value: "claude-opus-4".into(),
        }
    );
    assert_eq!(opus[0].label, "Claude Opus 4");
    assert_eq!(opus[0].insert, "@claude-opus-4");
    assert!(
        opus[0]
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("Echo"))
    );
    assert_eq!(rank_mentions("claude", &sources, 10).len(), 2);
}

#[test]
fn fallback_id_model_option_appears_in_mention_completion() {
    let mut harness = sample_harness();
    harness.options[0].category = None;
    let sources = MentionSources {
        files: &[],
        threads: &[],
        bots: &[],
        harnesses: std::slice::from_ref(&harness),
    };
    let items = rank_mentions("opus", &sources, 10);
    assert_eq!(items.len(), 1);
    assert_eq!(
        items[0].kind,
        MentionKind::Model {
            harness: "echo".into(),
            value: "claude-opus-4".into(),
        }
    );
}

#[test]
fn unified_ranking_merges_every_source_and_limit() {
    let thread = sample_thread(ThreadId::new(), "Thread one");
    let bot = sample_bot("keeper", "Keeper", ThreadId::new());
    let harness = sample_harness();
    let file = file_entry("main.rs", FileEntryKind::File);
    let sources = MentionSources {
        files: std::slice::from_ref(&file),
        threads: std::slice::from_ref(&thread),
        bots: std::slice::from_ref(&bot),
        harnesses: std::slice::from_ref(&harness),
    };
    let items = rank_mentions("", &sources, 50);
    assert!(
        items
            .iter()
            .any(|item| matches!(item.kind, MentionKind::File { .. }))
    );
    assert!(
        items
            .iter()
            .any(|item| matches!(item.kind, MentionKind::Thread { .. }))
    );
    assert!(
        items
            .iter()
            .any(|item| matches!(item.kind, MentionKind::Bot { .. }))
    );
    assert!(
        items
            .iter()
            .any(|item| matches!(item.kind, MentionKind::Model { .. }))
    );
    assert_eq!(rank_mentions("", &sources, 2).len(), 2);
    assert_eq!(rank_mentions("", &sources, 0).len(), 0);
}

#[test]
fn mention_token_tracks_caret_range_and_query() {
    let text = "ask @src/ma please";
    let token = mention_token(text, 11).expect("token at caret");
    assert_eq!(token.range, 4..11);
    assert_eq!(token.query, "src/ma");
    let after_at = mention_token(text, 5).expect("token after at sign");
    assert_eq!(after_at.range, 4..11);
    assert_eq!(after_at.query, "");
    assert!(mention_token("no mention here", 8).is_none());
    assert!(mention_token("mail foo@bar", 13).is_none());
    assert!(mention_token("é @ré", 7).is_some_and(|token| {
        token.range.start == 3 && token.range.end == 7 && token.query == "ré"
    }));
    assert!(mention_token("hello", 99).is_none());
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario covers file browsing and all workspace mention sources"
)]
async fn complete_mention_browses_files_with_workspace_sources() {
    let thread = sample_thread(ThreadId::new(), "Raft thread");
    let mut data = ServerData::new(thread.clone());
    data.snapshot = sample_snapshot(
        vec![thread.clone()],
        vec![sample_bot("keeper", "Keeper", thread.id.clone())],
    );
    data.files = vec![
        file_entry("main.rs", FileEntryKind::File),
        file_entry("src/main.rs", FileEntryKind::File),
    ];
    let (log_tx, mut log_rx) = mpsc::unbounded_channel();
    data.log = Some(log_tx);
    let server = TestServer::start(data);
    let client = WorkspaceClient::connect(server.endpoint(), fast_options());
    client.wait_connected().await.expect("connect");

    let files = complete_mention(&client, Some("/repo"), "main", 10)
        .await
        .expect("file completion");
    assert!(files.iter().any(|item| {
        item.kind
            == MentionKind::File {
                path: "src/main.rs".into(),
                kind: FileEntryKind::File,
            }
    }));
    let nested = complete_mention(&client, Some("/repo"), "src/ma", 10)
        .await
        .expect("nested file completion");
    assert!(nested.iter().any(|item| item.insert == "@src/main.rs"));
    let threads = complete_mention(&client, Some("/repo"), "raft", 10)
        .await
        .expect("thread completion");
    assert!(threads.iter().any(|item| {
        item.kind
            == MentionKind::Thread {
                id: thread.id.clone(),
            }
    }));
    let bots = complete_mention(&client, Some("/repo"), "keep", 10)
        .await
        .expect("bot completion");
    assert!(
        bots.iter()
            .any(|item| matches!(&item.kind, MentionKind::Bot { handle } if handle == "keeper"))
    );
    let models = complete_mention(&client, Some("/repo"), "opus", 10)
        .await
        .expect("model completion");
    assert!(models.iter().any(|item| {
        item.kind
            == MentionKind::Model {
                harness: "echo".into(),
                value: "claude-opus-4".into(),
            }
    }));

    let mut requested = Vec::new();
    while let Ok(request) = log_rx.try_recv() {
        requested.push(request);
    }
    let browse_paths: Vec<Option<String>> = requested
        .iter()
        .filter_map(|request| {
            if let Request::FileBrowse(methods::FileBrowse { root, path }) = request {
                assert_eq!(root, "/repo");
                Some(path.clone())
            } else {
                None
            }
        })
        .collect();
    assert!(browse_paths.contains(&None));
    assert!(browse_paths.contains(&Some("src".to_owned())));
}

#[test]
fn thread_mentions_insert_full_ids_for_shared_uuidv7_prefix() {
    let first = ThreadId::parse("thr_01900000-0000-7000-8000-000000000001").expect("id one");
    let second = ThreadId::parse("thr_01900000-0000-7000-8000-000000000002").expect("id two");
    assert_ne!(short_thread_id(&first), short_thread_id(&second));
    let threads = vec![
        sample_thread(first.clone(), "Alpha"),
        sample_thread(second.clone(), "Beta"),
    ];
    let sources = MentionSources {
        files: &[],
        threads: &threads,
        bots: &[],
        harnesses: &[],
    };
    let items = rank_mentions("", &sources, 10);
    let inserts: Vec<String> = items.iter().map(|item| item.insert.clone()).collect();
    assert!(inserts.contains(&format!("@{}", first.as_str())));
    assert!(inserts.contains(&format!("@{}", second.as_str())));
    assert_ne!(
        format!("@{}", first.as_str()),
        format!("@{}", second.as_str())
    );
    let details: Vec<&str> = items
        .iter()
        .filter_map(|item| item.detail.as_deref())
        .collect();
    assert!(details.contains(&short_thread_id(&first).as_str()));
    assert!(details.contains(&short_thread_id(&second).as_str()));
}

#[test]
fn completion_insert_adds_a_trailing_space_except_for_directories() {
    let file = MentionItem {
        kind: MentionKind::File {
            path: "src/view.rs".into(),
            kind: FileEntryKind::File,
        },
        label: "view.rs".into(),
        detail: None,
        insert: "@src/view.rs".into(),
        score: 1,
    };
    assert_eq!(file.completion_insert(), "@src/view.rs ");
    let directory = MentionItem {
        kind: MentionKind::File {
            path: "src".into(),
            kind: FileEntryKind::Directory,
        },
        label: "src".into(),
        detail: None,
        insert: "@src/".into(),
        score: 1,
    };
    assert_eq!(directory.completion_insert(), "@src/");
    let thread = MentionItem {
        kind: MentionKind::Thread {
            id: ThreadId::new(),
        },
        label: "Thread".into(),
        detail: None,
        insert: "@thr_x".into(),
        score: 1,
    };
    assert_eq!(thread.completion_insert(), "@thr_x ");
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario verifies unicode token replacement and every badge kind"
)]
fn accept_mention_replaces_only_the_token_range_at_unicode_carets() {
    let dir = MentionItem {
        kind: MentionKind::File {
            path: "src".into(),
            kind: FileEntryKind::Directory,
        },
        label: "src".into(),
        detail: None,
        insert: "@src/".into(),
        score: 1,
    };
    let file = MentionItem {
        kind: MentionKind::File {
            path: "src/main.rs".into(),
            kind: FileEntryKind::File,
        },
        label: "main.rs".into(),
        detail: Some("src".into()),
        insert: "@src/main.rs".into(),
        score: 1,
    };
    let text = "é @src/ please";
    let token = mention_token(text, 8).expect("token");
    let (updated, caret) = accept_mention(text, &token, &dir).expect("accept dir");
    assert_eq!(updated, "é @src/ please");
    assert_eq!(caret, "é @src/".len());
    assert_eq!(&updated[..caret], "é @src/");
    assert_eq!(&updated[caret..], " please");

    let text = "检查 @sr ok";
    let token = mention_token(text, "检查 @sr".len()).expect("token");
    assert_eq!(token.query, "sr");
    let (updated, caret) = accept_mention(text, &token, &file).expect("accept file");
    assert_eq!(updated, "检查 @src/main.rs  ok");
    assert_eq!(caret, "检查 @src/main.rs ".len());
    assert_eq!(&updated[caret..], " ok");

    assert_eq!(file.badge(), "file");
    assert_eq!(dir.badge(), "dir");
    let bot = MentionItem {
        kind: MentionKind::Bot {
            handle: "keeper".into(),
        },
        label: "Keeper".into(),
        detail: None,
        insert: "@keeper".into(),
        score: 1,
    };
    assert_eq!(bot.badge(), "bot");
    let thread = MentionItem {
        kind: MentionKind::Thread {
            id: ThreadId::new(),
        },
        label: "Thread".into(),
        detail: None,
        insert: "@thr_x".into(),
        score: 1,
    };
    assert_eq!(thread.badge(), "thread");
    let model = MentionItem {
        kind: MentionKind::Model {
            harness: "echo".into(),
            value: "opus".into(),
        },
        label: "Opus".into(),
        detail: None,
        insert: "@opus".into(),
        score: 1,
    };
    assert_eq!(model.badge(), "model");
}
