//! Sessions against the real `echo_acp.py` fixture harness.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use rmcp::{
    ErrorData, RoleServer, ServerHandler,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, JsonObject,
        ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
    },
    service::RequestContext,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use viz_acp::{
    Attachment, Error, Events, HarnessConfig, HarnessEvent, McpStdio, McpTools, PendingQuestion,
    PromptInput, Session, SessionSetup, TurnEnd,
};
use viz_protocol::{
    DeltaKind, EntryId, HarnessOption, NoticeLevel, OptionKind, OptionValue, PermissionChoice,
    PermissionKind, PermissionPolicy, Question, QuestionAnswer, ToolKind, ToolStatus,
};

const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../viz/tests/fixtures/echo_acp.py"
);

/// How long any one event may take.
const PATIENCE: Duration = Duration::from_secs(20);

/// The fixture harness, run with `vars` set in its environment.
fn fixture(vars: &[&str]) -> HarnessConfig {
    let args = vars
        .iter()
        .copied()
        .chain(["python3", FIXTURE])
        .map(str::to_owned)
        .collect();
    HarnessConfig {
        name: None,
        command: "env".to_owned(),
        args,
        env: BTreeMap::new(),
        model: None,
        effort: None,
        permissions: PermissionPolicy::Ask,
    }
}

/// Waits until `path` exists.
async fn wait_for(path: &Path) {
    let created = tokio::time::timeout(PATIENCE, async {
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(created.is_ok(), "{} was not created", path.display());
}

/// An open session, its events, and its working directory.
struct Harnessed {
    session: Session,
    events: Events,
    cwd: TempDir,
}

impl Harnessed {
    async fn open(harness: &HarnessConfig, setup: impl FnOnce(&mut SessionSetup)) -> Self {
        let cwd = TempDir::new().expect("create working directory");
        let mut session_setup = SessionSetup {
            cwd: cwd.path().to_path_buf(),
            resume: None,
            seed: None,
            model: None,
            options: BTreeMap::new(),
            env: BTreeMap::new(),
            tools: None,
        };
        setup(&mut session_setup);
        let (session, events) = Session::open(harness, session_setup)
            .await
            .expect("open session");
        Self {
            session,
            events,
            cwd,
        }
    }

    async fn next(&mut self) -> HarnessEvent {
        tokio::time::timeout(PATIENCE, self.events.recv())
            .await
            .expect("event before timeout")
            .expect("event stream open")
    }

    fn prompt(&mut self, text: &str) {
        self.session
            .prompt(PromptInput {
                text: text.to_owned(),
                attachments: Vec::new(),
            })
            .expect("start turn");
    }

    /// Events until the stream ends.
    async fn rest(&mut self) -> Vec<HarnessEvent> {
        let mut events = Vec::new();
        while let Some(event) = tokio::time::timeout(PATIENCE, self.events.recv())
            .await
            .expect("event before timeout")
        {
            events.push(event);
        }
        events
    }

    /// Events up to and including the turn's end.
    async fn finish(&mut self) -> Vec<HarnessEvent> {
        let mut events = Vec::new();
        loop {
            let event = self.next().await;
            let done = matches!(event, HarnessEvent::TurnDone { .. });
            events.push(event);
            if done {
                return events;
            }
        }
    }

    async fn turn(&mut self, text: &str) -> Vec<HarnessEvent> {
        self.prompt(text);
        self.finish().await
    }

    async fn question_and_events(&mut self) -> (PendingQuestion, Vec<HarnessEvent>) {
        let mut events = Vec::new();
        loop {
            let event = self.next().await;
            if let HarnessEvent::Question(question) = event {
                return (question, events);
            }
            events.push(event);
        }
    }

    async fn question(&mut self) -> PendingQuestion {
        self.question_and_events().await.0
    }
}

fn text(events: &[HarnessEvent]) -> String {
    blocks(events)
        .into_iter()
        .filter(|(_, kind, _)| *kind == DeltaKind::Text)
        .map(|(_, _, text)| text)
        .collect()
}

/// Deltas joined into the blocks they extend, in order.
fn blocks(events: &[HarnessEvent]) -> Vec<(EntryId, DeltaKind, String)> {
    let mut blocks: Vec<(EntryId, DeltaKind, String)> = Vec::new();
    for event in events {
        if let HarnessEvent::Delta { entry, kind, chunk } = event {
            match blocks.iter_mut().find(|(block, _, _)| block == entry) {
                Some((_, block_kind, text)) => {
                    assert_eq!(block_kind, kind, "a block keeps its kind");
                    text.push_str(chunk);
                }
                None => blocks.push((entry.clone(), *kind, chunk.clone())),
            }
        }
    }
    blocks
}

/// Each tool entry's latest state, in order of first report.
fn reported_tools(events: &[HarnessEvent]) -> Vec<(EntryId, viz_protocol::ToolCall)> {
    let mut tools: Vec<(EntryId, viz_protocol::ToolCall)> = Vec::new();
    for event in events {
        if let HarnessEvent::Tool { entry, call } = event {
            match tools.iter_mut().find(|(tool, _)| tool == entry) {
                Some((_, latest)) => *latest = call.clone(),
                None => tools.push((entry.clone(), call.clone())),
            }
        }
    }
    tools
}

/// The tool snapshots for `entry`, in event order.
fn tool_snapshots<'a>(
    events: &'a [HarnessEvent],
    entry: &EntryId,
) -> Vec<&'a viz_protocol::ToolCall> {
    events
        .iter()
        .filter_map(|event| {
            let HarnessEvent::Tool { entry: id, call } = event else {
                return None;
            };
            (id == entry).then_some(call)
        })
        .collect()
}

fn notices(events: &[HarnessEvent]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|event| {
            if let HarnessEvent::Notice { message, .. } = event {
                Some(message.as_str())
            } else {
                None
            }
        })
        .collect()
}

fn end(events: &[HarnessEvent]) -> &TurnEnd {
    events
        .iter()
        .find_map(|event| {
            if let HarnessEvent::TurnDone { end, .. } = event {
                Some(end)
            } else {
                None
            }
        })
        .expect("turn ended")
}

fn last_options(events: &[HarnessEvent]) -> &[HarnessOption] {
    events
        .iter()
        .rev()
        .find_map(|event| {
            if let HarnessEvent::Options(options) = event {
                Some(options.as_slice())
            } else {
                None
            }
        })
        .expect("options reported")
}

fn selected<'a>(options: &'a [HarnessOption], id: &str) -> Option<&'a str> {
    options
        .iter()
        .find(|option| option.id == id)
        .and_then(|option| {
            if let OptionKind::Select { value, .. } = &option.kind {
                Some(value.as_str())
            } else {
                None
            }
        })
}

type TurnUsage = (Option<u64>, Option<u64>, Option<u64>);

fn turn_usage(events: &[HarnessEvent]) -> TurnUsage {
    events
        .iter()
        .find_map(|event| {
            if let HarnessEvent::TurnDone { usage, .. } = event {
                Some((
                    usage.input_tokens,
                    usage.output_tokens,
                    usage.cached_read_tokens,
                ))
            } else {
                None
            }
        })
        .expect("turn ended")
}

fn accept(field: &str, value: Value) -> QuestionAnswer {
    QuestionAnswer::Accept {
        fields: BTreeMap::from([(field.to_owned(), value)]),
    }
}

fn choose(option_id: &str) -> QuestionAnswer {
    QuestionAnswer::Permission {
        option_id: option_id.to_owned(),
    }
}

fn accept_fields(fields: &[(&str, Value)]) -> QuestionAnswer {
    QuestionAnswer::Accept {
        fields: fields
            .iter()
            .map(|(field, value)| ((*field).to_owned(), value.clone()))
            .collect(),
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "checks raw event order and final transcript state in one stream"
)]
#[tokio::test]
async fn deltas_join_contiguous_blocks_and_unfinished_work_fails_at_turn_end() {
    let mut harnessed = Harnessed::open(&fixture(&[]), |_setup| {}).await;
    let events = harnessed.turn("mixed").await;

    let blocks = blocks(&events);
    let shape: Vec<(DeltaKind, &str)> = (blocks.iter())
        .map(|(_, kind, text)| (*kind, text.as_str()))
        .collect();
    assert_eq!(
        shape,
        [
            (DeltaKind::Text, "one two "),
            (DeltaKind::Thought, "hmm"),
            (DeltaKind::Text, "three"),
        ]
    );
    let raw_deltas: Vec<(DeltaKind, &str)> = events
        .iter()
        .filter_map(|event| {
            if let HarnessEvent::Delta { kind, chunk, .. } = event {
                Some((*kind, chunk.as_str()))
            } else {
                None
            }
        })
        .collect();
    assert_eq!(
        raw_deltas,
        [
            (DeltaKind::Text, "one "),
            (DeltaKind::Text, "two "),
            (DeltaKind::Thought, "hmm"),
            (DeltaKind::Text, "three"),
        ]
    );
    let raw_tools: Vec<(&EntryId, ToolKind, ToolStatus)> = events
        .iter()
        .filter_map(|event| {
            if let HarnessEvent::Tool { entry, call } = event {
                Some((entry, call.kind, call.status))
            } else {
                None
            }
        })
        .collect();
    assert_eq!(raw_tools.len(), 4, "{raw_tools:#?}");
    assert_eq!(raw_tools[0].0, raw_tools[2].0, "tool keeps its entry");
    assert_eq!(raw_tools[1].0, raw_tools[3].0, "plan keeps its entry");
    assert_ne!(raw_tools[0].0, raw_tools[1].0);
    assert_eq!(
        raw_tools
            .iter()
            .map(|(_, kind, status)| (*kind, *status))
            .collect::<Vec<_>>(),
        [
            (ToolKind::Bash, ToolStatus::Running),
            (ToolKind::Plan, ToolStatus::Running),
            (ToolKind::Bash, ToolStatus::Failed),
            (ToolKind::Plan, ToolStatus::Failed),
        ]
    );

    let tools = reported_tools(&events);
    assert_eq!(tools.len(), 2, "{tools:#?}");
    let (_, dangling) = &tools[0];
    assert_eq!(dangling.title, "never finishes");
    assert_eq!(dangling.status, ToolStatus::Failed);
    assert_eq!(
        dangling.output.as_deref(),
        Some("The turn ended before this finished.")
    );
    let (_, plan) = &tools[1];
    assert_eq!(plan.kind, ToolKind::Plan);
    assert_eq!(plan.status, ToolStatus::Failed);
    let checklist = plan.output.as_deref().unwrap_or_default();
    assert!(
        checklist.starts_with("- [x] start\n- [~] finish"),
        "{checklist}"
    );
    assert!(
        checklist.ends_with("The turn ended before this finished."),
        "{checklist}"
    );
    assert_eq!(end(&events), &TurnEnd::Completed);

    let next = harnessed.turn("again").await;
    let next_blocks = self::blocks(&next);
    assert_eq!(next_blocks.len(), 1);
    assert!(
        blocks
            .iter()
            .all(|(entry, _, _)| *entry != next_blocks[0].0),
        "each turn starts a new block"
    );
}

#[tokio::test]
async fn tool_calls_update_their_entry_in_place() {
    let mut harnessed = Harnessed::open(&fixture(&[]), |_setup| {}).await;
    let events = harnessed.turn("tool").await;

    let raw: Vec<(&EntryId, ToolStatus)> = events
        .iter()
        .filter_map(|event| {
            if let HarnessEvent::Tool { entry, call } = event {
                Some((entry, call.status))
            } else {
                None
            }
        })
        .collect();
    assert_eq!(raw.len(), 4, "{events:#?}");
    assert_eq!(raw[0].0, raw[1].0, "the same entry receives both reports");
    assert_eq!(raw[2].0, raw[3].0, "the same entry receives both reports");
    assert_ne!(raw[0].0, raw[2].0);
    assert_eq!(
        raw.iter().map(|(_, status)| *status).collect::<Vec<_>>(),
        [
            ToolStatus::Running,
            ToolStatus::Completed,
            ToolStatus::Running,
            ToolStatus::Failed,
        ]
    );

    let tools = reported_tools(&events);
    assert_eq!(tools.len(), 2, "{tools:#?}");
    let (ok_entry, ok) = &tools[0];
    assert_eq!(ok.status, ToolStatus::Completed);
    assert_eq!(ok.kind, ToolKind::Bash);
    assert_eq!(ok.command.as_deref(), Some("echo hi"));
    assert_eq!(ok.output.as_deref(), Some("hi"));

    let (fail_entry, fail) = &tools[1];
    assert_ne!(ok_entry, fail_entry);
    assert_eq!(fail.status, ToolStatus::Failed);
    assert_eq!(fail.command.as_deref(), Some("false"));
    assert_eq!(fail.output.as_deref(), Some("exit status 1"));
    assert_eq!(text(&events), "echo: tool");
}

/// Removes the first tool titled `title` that satisfies `matches`.
fn take_tool(
    tools: &mut Vec<(EntryId, viz_protocol::ToolCall)>,
    title: &str,
    matches: impl Fn(&viz_protocol::ToolCall) -> bool,
) -> viz_protocol::ToolCall {
    let index = tools
        .iter()
        .position(|(_, call)| call.title == title && matches(call))
        .expect("matching tool present");
    tools.remove(index).1
}

#[expect(
    clippy::too_many_lines,
    reason = "checks every dsh tool shape and synthetic extraction in one fixture turn"
)]
#[tokio::test]
async fn dsh_tool_calls_are_classified_by_name_and_raw_input() {
    let mut harnessed = Harnessed::open(&fixture(&[]), |_setup| {}).await;
    let events = harnessed.turn("tool-kinds").await;
    let mut tools = reported_tools(&events);

    let bash = take_tool(&mut tools, "bash", |call| {
        call.command.as_deref() == Some("echo dsh")
    });
    assert_eq!(bash.kind, ToolKind::Bash);
    assert_eq!(bash.status, ToolStatus::Completed);
    assert_eq!(bash.command.as_deref(), Some("echo dsh"));
    assert_eq!(bash.path, None);
    assert!(bash.diff.is_none());
    assert_eq!(bash.output.as_deref(), Some("dsh"));

    let edit = take_tool(&mut tools, "edit", |_| true);
    assert_eq!(edit.kind, ToolKind::Edit);
    assert_eq!(edit.command, None);
    assert_eq!(edit.path.as_deref(), Some("src/lib.rs"));
    let diff = edit.diff.expect("edit synthesizes its diff from rawInput");
    assert_eq!(
        (
            diff.path.as_str(),
            diff.old_text.as_str(),
            diff.new_text.as_str()
        ),
        ("src/lib.rs", "let old = 1;", "let new = 2;")
    );

    let write = take_tool(&mut tools, "write", |_| true);
    assert_eq!(write.kind, ToolKind::Write);
    assert_eq!(write.path.as_deref(), Some("notes.txt"));
    let diff = write.diff.expect("write synthesizes its diff from content");
    assert_eq!(
        (
            diff.path.as_str(),
            diff.old_text.as_str(),
            diff.new_text.as_str()
        ),
        ("notes.txt", "", "hello\n")
    );

    let read = take_tool(&mut tools, "read", |_| true);
    assert_eq!(read.kind, ToolKind::Read);
    assert_eq!(read.path.as_deref(), Some("src/lib.rs"));
    assert!(read.diff.is_none());

    let grep = take_tool(&mut tools, "grep", |_| true);
    assert_eq!(grep.kind, ToolKind::Search);
    assert_eq!(grep.path.as_deref(), Some("src"));

    let search = take_tool(&mut tools, "web_search", |_| true);
    assert_eq!(search.kind, ToolKind::Search);
    assert_eq!(search.command, None);

    let fetch = take_tool(&mut tools, "web_fetch", |_| true);
    assert_eq!(fetch.kind, ToolKind::Fetch);

    let todo = take_tool(&mut tools, "todo_write", |_| true);
    assert_eq!(todo.kind, ToolKind::Plan);

    let view = take_tool(&mut tools, "str_replace_editor", |call| {
        call.kind == ToolKind::Read
    });
    assert_eq!(
        view.command, None,
        "the editor operation is not a shell command"
    );
    assert_eq!(view.path.as_deref(), Some("README.md"));

    let replace = take_tool(&mut tools, "str_replace_editor", |call| {
        call.kind == ToolKind::Edit
    });
    assert_eq!(replace.path.as_deref(), Some("README.md"));
    let diff = replace.diff.expect("str_replace synthesizes its diff");
    assert_eq!(
        (diff.old_text.as_str(), diff.new_text.as_str()),
        ("before", "after")
    );

    let create = take_tool(&mut tools, "str_replace_editor", |call| {
        call.kind == ToolKind::Write
    });
    assert_eq!(create.path.as_deref(), Some("NEW.md"));
    let diff = create.diff.expect("create synthesizes its diff");
    assert_eq!(
        (diff.old_text.as_str(), diff.new_text.as_str()),
        ("", "fresh")
    );

    let command_shape = take_tool(&mut tools, "run", |_| true);
    assert_eq!(command_shape.kind, ToolKind::Bash);
    assert_eq!(command_shape.command.as_deref(), Some("echo via cmd"));

    let edit_shape = take_tool(&mut tools, "mutate", |_| true);
    assert_eq!(edit_shape.kind, ToolKind::Edit);
    assert_eq!(edit_shape.path.as_deref(), Some("x.rs"));
    let diff = edit_shape
        .diff
        .expect("shape fallback synthesizes its diff");
    assert_eq!((diff.old_text.as_str(), diff.new_text.as_str()), ("a", "b"));
}

#[tokio::test]
async fn other_harness_tool_shapes_follow_the_fallback_rules() {
    let mut harnessed = Harnessed::open(&fixture(&[]), |_setup| {}).await;
    let events = harnessed.turn("tool-kinds").await;
    let mut tools = reported_tools(&events);

    let pi_bash = take_tool(&mut tools, "echo from pi", |_| true);
    assert_eq!(pi_bash.kind, ToolKind::Bash);
    assert_eq!(pi_bash.title, "echo from pi");
    assert_eq!(pi_bash.command, None, "titles never become commands");
    assert_eq!(pi_bash.output.as_deref(), Some("from pi"));

    let claude_bash = take_tool(&mut tools, "bash", |call| {
        call.output.as_deref() == Some("error")
    });
    assert_eq!(claude_bash.kind, ToolKind::Bash);
    assert_eq!(claude_bash.command.as_deref(), Some("ls"));

    let claude_search = take_tool(&mut tools, "Search \"rust\"", |_| true);
    assert_eq!(claude_search.kind, ToolKind::Search);

    let claude_write = take_tool(&mut tools, "Write out.txt", |_| true);
    assert_eq!(claude_write.kind, ToolKind::Write);
    assert_eq!(claude_write.path.as_deref(), Some("out.txt"));
    let diff = claude_write.diff.expect("write synthesizes its diff");
    assert_eq!(
        (diff.old_text.as_str(), diff.new_text.as_str()),
        ("", "written")
    );

    let agy_command = take_tool(&mut tools, "echo from agy", |_| true);
    assert_eq!(agy_command.kind, ToolKind::Bash);
    assert_eq!(agy_command.command.as_deref(), Some("echo from agy"));

    let agy_read = take_tool(&mut tools, "File README.md", |_| true);
    assert_eq!(agy_read.kind, ToolKind::Read);
    assert_eq!(agy_read.path.as_deref(), Some("README.md"));

    let agy_steps = take_tool(&mut tools, "Run update_steps", |_| true);
    assert_eq!(agy_steps.kind, ToolKind::Plan);

    let omp_todo = take_tool(&mut tools, "todo: list", |_| true);
    assert_eq!(omp_todo.kind, ToolKind::Plan);

    let omp_search = take_tool(&mut tools, "web_search: rust", |_| true);
    assert_eq!(omp_search.kind, ToolKind::Search);
}

#[tokio::test]
async fn concrete_kinds_and_descriptive_titles_are_not_overridden() {
    let mut harnessed = Harnessed::open(&fixture(&[]), |_setup| {}).await;
    let events = harnessed.turn("tool-kinds").await;
    let mut tools = reported_tools(&events);

    let fetch = take_tool(&mut tools, "lookup", |_| true);
    assert_eq!(fetch.kind, ToolKind::Fetch);
    assert_eq!(fetch.path, None);

    let delete = take_tool(&mut tools, "Delete file", |_| true);
    assert_eq!(delete.kind, ToolKind::Edit);
    assert_eq!(delete.path.as_deref(), Some("x.txt"));
    assert!(delete.diff.is_none());

    let moved = take_tool(&mut tools, "Move file", |_| true);
    assert_eq!(moved.kind, ToolKind::Edit, "move ignores a write name");
    assert_eq!(moved.path.as_deref(), Some("old.txt"));
    assert!(moved.diff.is_none());

    let claude_search = take_tool(&mut tools, "Search \"rust\"", |_| true);
    assert_eq!(claude_search.kind, ToolKind::Search);

    let descriptive = take_tool(&mut tools, "Run project tests", |_| true);
    assert_eq!(descriptive.kind, ToolKind::Bash);
    assert_eq!(descriptive.title, "Run project tests");
    assert_eq!(
        descriptive.command, None,
        "a descriptive execution title is not a command"
    );

    let terminal_title = take_tool(&mut tools, "Run project checks", |_| true);
    assert_eq!(terminal_title.kind, ToolKind::Bash);
    assert_eq!(terminal_title.title, "Run project checks");
    assert_eq!(
        terminal_title.command, None,
        "terminal content does not make a title a command"
    );
}

#[tokio::test]
async fn native_acp_diff_wins_over_raw_input() {
    let mut harnessed = Harnessed::open(&fixture(&[]), |_setup| {}).await;
    let events = harnessed.turn("native-diff").await;
    let tools = reported_tools(&events);
    assert_eq!(tools.len(), 1, "{tools:#?}");
    let (_, call) = &tools[0];
    assert_eq!(call.kind, ToolKind::Edit);
    let diff = call.diff.as_ref().expect("native diff");
    assert_eq!(diff.path, "n.rs");
    assert_eq!(diff.old_text, "native old");
    assert_eq!(diff.new_text, "native new");
}

#[expect(
    clippy::too_many_lines,
    reason = "covers accept, decline, cancel, drop and persistent-only decline paths"
)]
#[tokio::test]
async fn permission_answers_are_validated_and_a_decline_rejects_once() {
    let mut harnessed = Harnessed::open(&fixture(&[]), |_setup| {}).await;
    harnessed.prompt("approve-choices");
    let (pending, events) = harnessed.question_and_events().await;

    let Question::Permission {
        tool,
        title,
        options,
        ..
    } = pending.question()
    else {
        panic!("fixture asks a permission question");
    };
    assert_eq!(title, "Allow Fixture action?");
    assert_eq!(
        options,
        &[
            PermissionChoice {
                id: "allow".to_owned(),
                label: "Allow once".to_owned(),
                kind: PermissionKind::AllowOnce,
            },
            PermissionChoice {
                id: "reject-always".to_owned(),
                label: "Reject always".to_owned(),
                kind: PermissionKind::RejectAlways,
            },
            PermissionChoice {
                id: "reject-once".to_owned(),
                label: "Reject once".to_owned(),
                kind: PermissionKind::RejectOnce,
            },
        ]
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            HarnessEvent::Tool { entry, call }
                if entry == tool && call.title == "Fixture action"
        )),
        "the permission links to the tool entry it created: {events:#?}"
    );

    let by_label = pending
        .answer(choose("Allow once"))
        .expect_err("labels are not IDs");
    assert!(by_label.reason.contains("choose one of"), "{by_label}");
    let wrong_shape = by_label
        .pending
        .answer(accept("choice", json!("allow")))
        .expect_err("permissions take an option id");
    assert!(
        wrong_shape.reason.contains("choose one of"),
        "{wrong_shape}"
    );
    let invalid = wrong_shape
        .pending
        .answer(choose("Maybe"))
        .expect_err("not an option");
    assert!(invalid.reason.contains("choose one of"), "{invalid}");
    invalid
        .pending
        .answer(choose("allow"))
        .expect("valid answer");
    assert_eq!(text(&harnessed.finish().await), "echo: outcome=allow");

    harnessed.prompt("approve-choices");
    let pending = harnessed.question().await;
    pending.answer(QuestionAnswer::Decline).expect("decline");
    assert_eq!(
        text(&harnessed.finish().await),
        "echo: outcome=reject-once",
        "a decline never picks the lasting rejection"
    );

    harnessed.prompt("approve-choices");
    let pending = harnessed.question().await;
    pending.answer(QuestionAnswer::Cancel).expect("cancel");
    assert_eq!(
        text(&harnessed.finish().await),
        "echo: outcome=cancelled",
        "a cancelled permission tells the harness cancelled"
    );

    harnessed.prompt("approve-choices");
    drop(harnessed.question().await);
    assert_eq!(
        text(&harnessed.finish().await),
        "echo: outcome=cancelled",
        "a dropped question is cancelled"
    );

    harnessed.prompt("approve-persistent");
    let pending = harnessed.question().await;
    pending.answer(QuestionAnswer::Decline).expect("decline");
    assert_eq!(
        text(&harnessed.finish().await),
        "echo: outcome=cancelled",
        "a decline never selects a lasting rejection"
    );
}

#[tokio::test]
async fn all_permission_choice_kinds_roundtrip() {
    let mut harnessed = Harnessed::open(&fixture(&[]), |_setup| {}).await;
    let expected = [
        ("allow", "Allow once", PermissionKind::AllowOnce),
        ("allow-always", "Allow always", PermissionKind::AllowAlways),
        ("reject-once", "Reject once", PermissionKind::RejectOnce),
        (
            "reject-always",
            "Reject always",
            PermissionKind::RejectAlways,
        ),
    ];
    for (id, label, kind) in expected {
        harnessed.prompt("approve-all-kinds");
        let pending = harnessed.question().await;
        let Question::Permission { options, .. } = pending.question() else {
            panic!("fixture asks a permission question");
        };
        assert_eq!(options.len(), expected.len());
        let choice = options
            .iter()
            .find(|choice| choice.id == id)
            .expect("offered choice");
        assert_eq!((choice.label.as_str(), choice.kind), (label, kind));
        pending.answer(choose(id)).expect("choose by id");
        assert_eq!(
            text(&harnessed.finish().await),
            format!("echo: outcome={id}")
        );
    }
}

#[tokio::test]
async fn permission_links_to_its_existing_and_unseen_tool_entries() {
    let mut harnessed = Harnessed::open(&fixture(&[]), |_setup| {}).await;

    harnessed.prompt("approve-linked");
    let (pending, events) = harnessed.question_and_events().await;
    let Question::Permission { tool, title, .. } = pending.question() else {
        panic!("fixture asks a permission question");
    };
    assert_eq!(title, "Allow Linked action?");
    let snapshots = tool_snapshots(&events, tool);
    assert_eq!(snapshots.len(), 2, "{snapshots:#?}");
    assert_eq!(snapshots[0].title, "Linked action");
    assert_eq!(snapshots[0].command, None);
    assert_eq!(snapshots[1].title, "Linked action");
    assert_eq!(
        snapshots[1].command.as_deref(),
        Some("echo from permission")
    );
    pending.answer(choose("allow")).expect("allow once");

    let (pending, events) = harnessed.question_and_events().await;
    let Question::Permission { tool, title, .. } = pending.question() else {
        panic!("fixture asks a permission question");
    };
    assert_eq!(title, "Allow Linked action?");
    let snapshots = tool_snapshots(&events, tool);
    assert_eq!(snapshots.len(), 2, "{snapshots:#?}");
    assert_eq!(snapshots[0].command.as_deref(), Some("echo old"));
    assert_eq!(snapshots[1].command.as_deref(), Some("echo new"));
    pending.answer(choose("allow")).expect("allow once");
    assert_eq!(text(&harnessed.finish().await), "echo: outcome=allow,allow");

    harnessed.prompt("approve-unseen");
    let (pending, events) = harnessed.question_and_events().await;
    let Question::Permission { tool, title, .. } = pending.question() else {
        panic!("fixture asks a permission question");
    };
    assert_eq!(title, "Allow Run unseen?");
    let snapshots = tool_snapshots(&events, tool);
    assert_eq!(snapshots.len(), 1, "{snapshots:#?}");
    assert_eq!(snapshots[0].title, "Run unseen");
    assert_eq!(snapshots[0].command.as_deref(), Some("echo unseen"));
    pending.answer(choose("allow")).expect("allow once");
    assert_eq!(text(&harnessed.finish().await), "echo: outcome=allow");
}

#[tokio::test]
async fn form_answers_are_validated_before_the_harness_sees_them() {
    let mut harnessed = Harnessed::open(&fixture(&[]), |_setup| {}).await;
    harnessed.prompt("ask");
    let pending = harnessed.question().await;

    let Question::Form {
        message, fields, ..
    } = pending.question()
    else {
        panic!("fixture asks a form question");
    };
    assert_eq!(message, "Which color?");
    let field = &fields[0];
    assert_eq!(
        (field.id.as_str(), field.label.as_str(), field.required),
        ("color", "Color", true)
    );
    let invalid = pending
        .answer(accept("color", json!("  ")))
        .expect_err("required field left blank");
    assert_eq!(invalid.reason, "Color is required");
    invalid
        .pending
        .answer(accept("color", json!("teal")))
        .expect("valid answer");
    assert_eq!(text(&harnessed.finish().await), "echo: color teal");

    harnessed.prompt("ask");
    let pending = harnessed.question().await;
    pending.answer(QuestionAnswer::Decline).expect("decline");
    assert_eq!(text(&harnessed.finish().await), "echo: declined decline");

    harnessed.prompt("ask");
    let pending = harnessed.question().await;
    pending.answer(QuestionAnswer::Cancel).expect("cancel");
    assert_eq!(text(&harnessed.finish().await), "echo: declined cancel");

    harnessed.prompt("ask");
    drop(harnessed.question().await);
    assert_eq!(
        text(&harnessed.finish().await),
        "echo: declined cancel",
        "a dropped question is cancelled"
    );
}

#[tokio::test]
async fn typed_form_answers_reject_malformed_values() {
    let mut harnessed = Harnessed::open(&fixture(&[]), |_setup| {}).await;
    harnessed.prompt("ask-typed");
    let pending = harnessed.question().await;
    let invalid_ratio = pending
        .answer(accept_fields(&[
            ("ratio", json!("NaN")),
            ("tags", json!(["alpha"])),
            ("note", json!("ok")),
        ]))
        .expect_err("non-finite number");
    assert_eq!(invalid_ratio.reason, "Ratio must be a finite number");
    let invalid_tags = invalid_ratio
        .pending
        .answer(accept_fields(&[
            ("ratio", json!("1.5")),
            ("tags", json!([1, "alpha"])),
            ("note", json!("ok")),
        ]))
        .expect_err("array members must be text");
    assert_eq!(invalid_tags.reason, "Tags must be a list of text");
    let invalid_note = invalid_tags
        .pending
        .answer(accept_fields(&[
            ("ratio", json!("1.5")),
            ("tags", json!(["alpha"])),
            ("note", json!({"x": 1})),
        ]))
        .expect_err("objects are not text");
    assert_eq!(invalid_note.reason, "Note must be text");
    invalid_note
        .pending
        .answer(accept_fields(&[
            ("ratio", json!("1.5")),
            ("tags", json!(["alpha", "beta"])),
            ("note", json!("ok")),
        ]))
        .expect("valid answer");
    assert_eq!(
        text(&harnessed.finish().await),
        "echo: typed ratio=1.5 tags=alpha,beta note=ok"
    );
}

#[tokio::test]
async fn cancelling_a_turn_withdraws_its_questions() {
    let mut harnessed = Harnessed::open(&fixture(&[]), |_setup| {}).await;
    harnessed.prompt("approve-choices");
    let pending = harnessed.question().await;
    let id = pending.question().id().clone();

    harnessed.session.cancel().expect("send cancel");
    let events = harnessed.finish().await;
    assert!(
        matches!(events.as_slice(), [
            HarnessEvent::Withdrawn(withdrawn),
            HarnessEvent::Tool { call, .. },
            HarnessEvent::TurnDone { end: TurnEnd::Cancelled, .. },
        ] if *withdrawn == id && call.status == ToolStatus::Failed),
        "{events:#?}"
    );
    pending
        .answer(choose("allow"))
        .expect("a late answer is discarded");
    assert_eq!(text(&harnessed.turn("after").await), "echo: after");
}

#[tokio::test]
async fn a_question_arriving_after_cancel_is_rejected() {
    let mut harnessed = Harnessed::open(&fixture(&[]), |_setup| {}).await;
    harnessed.prompt("ask-while-cancelling");
    let mut events = Vec::new();
    loop {
        let event = harnessed.next().await;
        let waiting = matches!(&event, HarnessEvent::Delta { chunk, .. } if chunk == "waiting");
        events.push(event);
        if waiting {
            break;
        }
    }
    harnessed.session.cancel().expect("send cancel");
    events.extend(harnessed.finish().await);
    assert!(
        matches!(&events[events.len() - 4..], [
            HarnessEvent::Delta { chunk: first, .. },
            HarnessEvent::Notice { .. },
            HarnessEvent::Delta { chunk: late, .. },
            HarnessEvent::TurnDone { end: TurnEnd::Cancelled, .. },
        ] if first == "waiting" && late == "late=cancelled"),
        "{events:#?}"
    );
    assert_eq!(text(&events), "waitinglate=cancelled");
    assert!(
        notices(&events)
            .iter()
            .any(|notice| notice.contains("after the turn was cancelled")),
        "{events:#?}"
    );
    assert!(
        events.iter().all(|event| !matches!(
            event,
            HarnessEvent::Question(_) | HarnessEvent::Withdrawn(_)
        )),
        "the late question is rejected without a question event: {events:#?}"
    );
}

#[tokio::test]
async fn a_prompt_response_withdraws_an_answerable_question_before_turn_done() {
    let mut harnessed = Harnessed::open(&fixture(&[]), |_setup| {}).await;
    harnessed.prompt("ask-then-end");
    let pending = harnessed.question().await;
    let id = pending.question().id().clone();

    let events = harnessed.finish().await;
    assert!(
        matches!(events.as_slice(), [
            HarnessEvent::Delta { chunk, .. },
            HarnessEvent::Withdrawn(withdrawn),
            HarnessEvent::Tool { call, .. },
            HarnessEvent::TurnDone { end: TurnEnd::Completed, .. },
        ] if chunk == "ended with a question"
            && *withdrawn == id
            && call.status == ToolStatus::Failed),
        "{events:#?}"
    );
    pending
        .answer(choose("allow"))
        .expect("late answer is discarded");
}

#[tokio::test]
async fn a_question_the_harness_withdraws_is_reported() {
    let mut harnessed = Harnessed::open(&fixture(&[]), |_setup| {}).await;
    harnessed.prompt("approve-withdraw");
    let pending = harnessed.question().await;

    let events = harnessed.finish().await;
    assert!(
        matches!(events.as_slice(), [
            HarnessEvent::Withdrawn(withdrawn),
            HarnessEvent::Delta { chunk, .. },
            HarnessEvent::Tool { call, .. },
            HarnessEvent::TurnDone { .. },
        ] if withdrawn == pending.question().id()
            && chunk == "echo: withdrawn outcome=cancelled"
            && call.status == ToolStatus::Failed),
        "{events:#?}"
    );
}

#[tokio::test]
async fn questions_asked_while_opening_are_cancelled() {
    let mut harnessed = Harnessed::open(&fixture(&["ECHO_ACP_ASK_ON_OPEN=1"]), |_setup| {}).await;

    let events = harnessed.turn("open-question").await;
    assert_eq!(text(&events), "echo: open-question=cancelled");
    let notices = notices(&events);
    assert!(
        notices
            .iter()
            .any(|notice| notice.contains("before the session was open")),
        "{notices:?}"
    );
}

#[tokio::test]
async fn questions_asked_while_replaying_are_cancelled() {
    let mut harnessed = Harnessed::open(
        &fixture(&["ECHO_ACP_RESUME=load", "ECHO_ACP_ASK_ON_LOAD=1"]),
        |setup| {
            setup.resume = Some("echo-earlier".to_owned());
        },
    )
    .await;

    let events = harnessed.turn("restored-by").await;
    assert_eq!(text(&events), "echo: restored=load");
    assert!(
        notices(&events)
            .iter()
            .any(|notice| notice.contains("before the session was open")),
        "{events:#?}"
    );
}

#[tokio::test]
async fn cancelling_while_idle_does_not_cancel_the_next_turn() {
    let mut harnessed = Harnessed::open(&fixture(&[]), |_setup| {}).await;
    assert_eq!(text(&harnessed.turn("hello").await), "echo: hello");
    harnessed.session.cancel().expect("cancel while idle");
    harnessed.prompt("approve-choices");
    let pending = harnessed.question().await;
    pending
        .answer(choose("allow"))
        .expect("question is answerable");
    assert_eq!(text(&harnessed.finish().await), "echo: outcome=allow");
}

#[tokio::test]
async fn cancel_ends_the_running_turn() {
    let mut harnessed = Harnessed::open(&fixture(&[]), |_setup| {}).await;
    harnessed.prompt("wait-cancel");
    while !matches!(harnessed.next().await, HarnessEvent::Delta { .. }) {}

    let busy = harnessed.session.prompt(PromptInput {
        text: "too soon".to_owned(),
        attachments: Vec::new(),
    });
    assert!(matches!(busy, Err(Error::Busy)), "{busy:?}");

    harnessed.session.cancel().expect("send cancel");
    assert_eq!(end(&harnessed.finish().await), &TurnEnd::Cancelled);
    assert_eq!(text(&harnessed.turn("after").await), "echo: after");
}

#[tokio::test]
async fn an_unrestorable_session_starts_fresh_with_the_seed_once() {
    let mut harnessed = Harnessed::open(&fixture(&[]), |setup| {
        setup.resume = Some("echo-earlier".to_owned());
        setup.seed = Some("user: earlier transcript".to_owned());
    })
    .await;

    assert_ne!(harnessed.session.id(), "echo-earlier");
    let first = harnessed.turn("hi").await;
    assert!(first.iter().any(|event| matches!(
        event,
        HarnessEvent::Notice {
            level: NoticeLevel::Warning,
            message,
        } if message.contains("could not restore harness session echo-earlier")
    )));
    let reply = text(&first);
    assert!(reply.starts_with("echo: <context>\n"), "{reply}");
    assert!(reply.contains("user: earlier transcript"), "{reply}");
    assert!(reply.ends_with("</context>\n\nhi"), "{reply}");

    assert_eq!(text(&harnessed.turn("again").await), "echo: again");
}

/// Opens `echo-earlier` with `ECHO_ACP_RESUME=<mode>` and a seed.
async fn restored(mode: &str) -> (Harnessed, Vec<HarnessEvent>) {
    let mut harnessed = Harnessed::open(&fixture(&[&format!("ECHO_ACP_RESUME={mode}")]), |setup| {
        setup.resume = Some("echo-earlier".to_owned());
        setup.seed = Some("user: earlier transcript".to_owned());
    })
    .await;
    assert_eq!(harnessed.session.id(), "echo-earlier");
    let events = harnessed.turn("restored-by").await;
    assert!(notices(&events).is_empty(), "{events:#?}");
    (harnessed, events)
}

#[tokio::test]
async fn a_session_is_resumed_when_the_harness_can() {
    let (_harnessed, events) = restored("resume").await;
    assert_eq!(
        text(&events),
        "echo: restored=resume",
        "the seed is skipped"
    );
}

#[tokio::test]
async fn a_failed_resume_falls_back_to_a_muted_load() {
    let (_harnessed, events) = restored("broken-resume").await;
    assert_eq!(text(&events), "echo: restored=load", "the replay is muted");
}

#[tokio::test]
async fn reports_right_after_a_load_are_live() {
    let (_harnessed, events) = restored("load").await;
    assert_eq!(text(&events), "echo: restored=load", "the replay is muted");
    assert!(
        events
            .iter()
            .any(|event| matches!(event, HarnessEvent::Title(title) if title == "live after load")),
        "{events:#?}"
    );
}

#[tokio::test]
async fn options_reported_during_replay_survive_a_load_without_options() {
    let mut harnessed = Harnessed::open(
        &fixture(&[
            "ECHO_ACP_RESUME=load",
            "ECHO_ACP_LOAD_LIVE_OPTIONS=1",
            "ECHO_ACP_LOAD_NO_OPTIONS=1",
        ]),
        |setup| {
            setup.resume = Some("echo-earlier".to_owned());
            setup.model = Some("deep".to_owned());
        },
    )
    .await;
    let events = harnessed.turn("restored-by").await;
    let options: Vec<&[HarnessOption]> = events
        .iter()
        .filter_map(|event| {
            if let HarnessEvent::Options(options) = event {
                Some(options.as_slice())
            } else {
                None
            }
        })
        .collect();
    assert!(!options.is_empty(), "{events:#?}");
    assert!(
        options.iter().all(|options| !options.is_empty()),
        "a missing response must not erase live options: {options:#?}"
    );
    assert!(
        options
            .iter()
            .any(|options| selected(options, "model") == Some("echo")),
        "{options:#?}"
    );
    assert_eq!(
        selected(last_options(&events), "model"),
        Some("deep"),
        "live options drive setup selection"
    );
    assert_eq!(text(&events), "echo: restored=load");
    assert_eq!(text(&harnessed.turn("configured").await), "echo: deep/high");
}

#[tokio::test]
async fn turn_usage_counts_the_tokens_each_turn_spent() {
    let mut fresh = Harnessed::open(&fixture(&[]), |_setup| {}).await;
    assert_eq!(
        turn_usage(&fresh.turn("tokens 100 10 7").await),
        (Some(100), Some(10), Some(7)),
        "a fresh session has a zero baseline, including cached tokens"
    );
    assert_eq!(
        turn_usage(&fresh.turn("tokens 150 30 9").await),
        (Some(50), Some(20), Some(2))
    );
    assert_eq!(
        turn_usage(&fresh.turn("hello").await),
        (None, None, None),
        "not reported"
    );
    assert_eq!(
        turn_usage(&fresh.turn("tokens 160 40 10").await),
        (None, None, None),
        "a report after a missing one has no trustworthy baseline"
    );
    assert_eq!(
        turn_usage(&fresh.turn("tokens 170 45 12").await),
        (Some(10), Some(5), Some(2))
    );
    assert_eq!(
        turn_usage(&fresh.turn("tokens 20 2 1").await),
        (None, None, None),
        "a decreasing counter resets the measurement to unknown"
    );
    assert_eq!(
        turn_usage(&fresh.turn("tokens 30 5 3").await),
        (Some(10), Some(3), Some(2))
    );

    let (mut resumed, _) = restored("resume").await;
    assert_eq!(
        turn_usage(&resumed.turn("tokens 900 90 9").await),
        (None, None, None),
        "a restored session's counters include turns viz did not see"
    );
    assert_eq!(
        turn_usage(&resumed.turn("tokens 950 99 12").await),
        (Some(50), Some(9), Some(3))
    );
}

#[tokio::test]
async fn desired_options_are_selected_in_order() {
    let mut harness = fixture(&[]);
    harness.effort = Some("low".to_owned());
    let mut harnessed = Harnessed::open(&harness, |setup| {
        setup.model = Some("deep".to_owned());
        setup
            .options
            .insert("speed".to_owned(), OptionValue::Select("fast".to_owned()));
    })
    .await;

    let events = harnessed.turn("configured").await;
    assert_eq!(text(&events), "echo: deep/low");
    let options = last_options(&events);
    assert_eq!(selected(options, "model"), Some("deep"));
    assert_eq!(selected(options, "effort"), Some("low"));
    assert_eq!(selected(options, "speed"), Some("fast"));

    harnessed
        .session
        .set_option("model", &OptionValue::Select("echo".to_owned()))
        .await
        .expect("select model");
    let options = loop {
        if let HarnessEvent::Options(options) = harnessed.next().await {
            break options;
        }
    };
    assert_eq!(selected(&options, "model"), Some("echo"));
    assert_eq!(selected(&options, "effort"), None);
}

#[tokio::test]
async fn attachments_become_content_blocks() {
    let mut harnessed = Harnessed::open(&fixture(&[]), |_setup| {}).await;
    harnessed
        .session
        .prompt(PromptInput {
            text: "inspect-prompt".to_owned(),
            attachments: vec![
                Attachment {
                    name: "shot.png".to_owned(),
                    mime: "image/png".to_owned(),
                    data: vec![0x89, b'P', b'N', b'G', 0xff],
                },
                Attachment {
                    name: "notes.txt".to_owned(),
                    mime: "text/plain".to_owned(),
                    data: b"hello notes".to_vec(),
                },
            ],
        })
        .expect("start turn");
    let reply = text(&harnessed.finish().await);
    let inspected: Value =
        serde_json::from_str(reply.trim_start_matches("echo: ")).expect("fixture reports JSON");

    assert_eq!(
        inspected["blocks"],
        json!([
            {"type": "text"},
            {"type": "image", "mimeType": "image/png", "hasData": true},
            {
                "type": "resource",
                "uri": "attachment:notes.txt",
                "mimeType": "text/plain",
                "text": "hello notes",
                "hasBlob": false,
            },
        ])
    );
}

#[tokio::test]
async fn session_reports_become_events() {
    let mut harnessed = Harnessed::open(&fixture(&[]), |_setup| {}).await;

    let compacted = harnessed.turn("compact").await;
    assert!(compacted.iter().any(|event| matches!(
        event,
        HarnessEvent::Compaction { summary, .. } if summary == "kept the gist"
    )));

    let noticed = harnessed.turn("notice").await;
    assert!(noticed.iter().any(|event| matches!(
        event,
        HarnessEvent::Notice { level: NoticeLevel::Warning, message }
            if message == "Rate headroom low: Switching to slower tier soon"
    )));

    let measured = harnessed.turn("usage 10 100").await;
    assert!(measured.iter().any(|event| matches!(
        event,
        HarnessEvent::Usage(usage)
            if usage.context_used == Some(10) && usage.context_size == Some(100)
    )));
    assert!(measured.iter().any(|event| matches!(
        event,
        HarnessEvent::TurnDone { usage, .. } if usage.context_used == Some(10)
    )));

    let refused = harnessed.turn("refuse").await;
    assert_eq!(
        end(&refused),
        &TurnEnd::Failed {
            message: "the model refused to continue".to_owned()
        }
    );
}

/// viz's tools as the test's MCP server.
#[derive(Debug, Clone)]
struct Tools {
    cancelled: Arc<AtomicBool>,
}

#[expect(
    clippy::unused_async_trait_impl,
    reason = "rmcp's handler methods are futures; these answer at once"
)]
impl ServerHandler for Tools {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let schema = Arc::new(JsonObject::from_iter([(
            "type".to_owned(),
            json!("object"),
        )]));
        let tool = |name, description| Tool::new(name, description, Arc::clone(&schema));
        Ok(ListToolsResult::with_all_items(vec![
            tool("agent_list", "Lists subagents"),
            tool("agent_wait", "Waits for a subagent"),
            tool("whoami", "Names the server"),
        ]))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        if request.name.as_ref() == "agent_wait" {
            context.ct.cancelled().await;
            self.cancelled.store(true, Ordering::Release);
        }
        let text = format!("acp {}", request.name);
        Ok(CallToolResult::success(vec![ContentBlock::text(text)]).into())
    }
}

/// A minimal stdio MCP server that names the tool it was called with and
/// the thread in its environment.
const STDIO_SERVER: &str = r#"
import json, os, sys
for line in sys.stdin:
    message = json.loads(line)
    if "id" not in message:
        continue
    if message["method"] == "initialize":
        result = {
            "protocolVersion": message["params"]["protocolVersion"],
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "stdio", "version": "1"},
        }
    else:
        name = message["params"]["name"]
        text = f"stdio {name} {os.environ['VIZ_THREAD']}"
        result = {"content": [{"type": "text", "text": text}]}
    print(json.dumps({"jsonrpc": "2.0", "id": message["id"], "result": result}), flush=True)
"#;

fn mcp_tools() -> McpTools {
    mcp_tools_with(Arc::new(AtomicBool::new(false)))
}

fn mcp_tools_with(cancelled: Arc<AtomicBool>) -> McpTools {
    McpTools::new(
        Tools { cancelled },
        McpStdio {
            command: "python3".into(),
            args: vec!["-c".to_owned(), STDIO_SERVER.to_owned()],
            env: vec![("VIZ_THREAD".to_owned(), "thr_test".to_owned())],
        },
    )
}

#[tokio::test]
async fn mcp_tools_are_served_over_acp() {
    let mut harnessed = Harnessed::open(&fixture(&["ECHO_ACP_MCP=acp"]), |setup| {
        setup.tools = Some(mcp_tools());
    })
    .await;

    assert_eq!(
        text(&harnessed.turn("mcp tools").await),
        "echo: agent_list agent_wait whoami"
    );
    assert_eq!(
        text(&harnessed.turn("mcp whoami {}").await),
        "echo: acp whoami"
    );
}

#[tokio::test]
async fn mcp_tools_fall_back_to_a_stdio_subprocess() {
    let mut harnessed = Harnessed::open(&fixture(&[]), |setup| {
        setup.tools = Some(mcp_tools());
    })
    .await;

    assert_eq!(
        text(&harnessed.turn("mcp whoami {}").await),
        "echo: stdio whoami thr_test"
    );
}

#[tokio::test]
async fn mcp_request_cancellation_stops_the_handler_and_allows_the_next_request() {
    let cancelled = Arc::new(AtomicBool::new(false));
    let mut harnessed = Harnessed::open(&fixture(&["ECHO_ACP_MCP=acp"]), |setup| {
        setup.tools = Some(mcp_tools_with(Arc::clone(&cancelled)));
    })
    .await;

    assert_eq!(
        text(&harnessed.turn("mcp-cancel-wait thr_child").await),
        "echo: wait=error -32800 list=acp agent_list"
    );
    let observed = tokio::time::timeout(PATIENCE, async {
        while !cancelled.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        observed.is_ok(),
        "the cancelled handler observed its cancellation"
    );
}

#[test]
fn mcp_debug_output_redacts_environment_values() {
    let debug = format!("{:?}", mcp_tools());
    assert!(!debug.contains("thr_test"), "{debug}");
    assert!(debug.contains("VIZ_THREAD"), "{debug}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_crashed_harness_fails_the_turn_then_exits_and_stays_terminal() {
    let mut harnessed = Harnessed::open(&fixture(&[]), |_setup| {}).await;
    harnessed.prompt("crash");

    let events = harnessed.rest().await;
    let done: Vec<(usize, &TurnEnd)> = events
        .iter()
        .enumerate()
        .filter_map(|(index, event)| {
            if let HarnessEvent::TurnDone { end, .. } = event {
                Some((index, end))
            } else {
                None
            }
        })
        .collect();
    assert_eq!(done.len(), 1, "exactly one TurnDone: {events:#?}");
    let (done_index, end) = done[0];
    assert!(
        matches!(end, TurnEnd::Failed { message } if message.contains("fixture crashed on purpose")),
        "{end:?}"
    );
    let exited_index = events
        .iter()
        .position(|event| matches!(event, HarnessEvent::Exited { .. }))
        .expect("exited event");
    assert!(done_index < exited_index, "{events:#?}");
    assert_eq!(
        exited_index + 1,
        events.len(),
        "Exited is terminal: {events:#?}"
    );
    assert_eq!(text(&events[..done_index]), "before crash");
    assert!(
        matches!(
            &events[exited_index],
            HarnessEvent::Exited { message } if message.contains("fixture crashed on purpose")
        ),
        "{:#?}",
        events[exited_index]
    );

    let after = harnessed.session.prompt(PromptInput {
        text: "after crash".to_owned(),
        attachments: Vec::new(),
    });
    assert!(matches!(after, Err(Error::Exited)), "{after:?}");
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_crashed_harness_with_a_surviving_descendant_still_ends_and_kills_it() {
    let mut harnessed = Harnessed::open(&fixture(&[]), |_setup| {}).await;
    let reply = text(&harnessed.turn("spawn-child").await);
    let pids = reported_pids(&reply);
    assert_eq!(pids.len(), 2, "{reply}");
    assert!(pids.iter().all(|pid| process_alive(*pid)), "{pids:?}");

    harnessed.prompt("crash");
    let events = harnessed.rest().await;
    let done: Vec<(usize, &TurnEnd)> = events
        .iter()
        .enumerate()
        .filter_map(|(index, event)| {
            if let HarnessEvent::TurnDone { end, .. } = event {
                Some((index, end))
            } else {
                None
            }
        })
        .collect();
    assert_eq!(done.len(), 1, "exactly one TurnDone: {events:#?}");
    let (done_index, end) = done[0];
    assert!(
        matches!(end, TurnEnd::Failed { message } if message.contains("fixture crashed on purpose")),
        "{end:?}"
    );
    let exited_index = events
        .iter()
        .position(|event| matches!(event, HarnessEvent::Exited { .. }))
        .expect("exited event");
    assert!(done_index < exited_index, "{events:#?}");
    assert_eq!(
        exited_index + 1,
        events.len(),
        "Exited is terminal: {events:#?}"
    );
    assert_eq!(text(&events[..done_index]), "before crash");
    wait_for_exit(&pids).await;

    let after = harnessed.session.prompt(PromptInput {
        text: "after crash".to_owned(),
        attachments: Vec::new(),
    });
    assert!(matches!(after, Err(Error::Exited)), "{after:?}");
}

#[tokio::test]
async fn a_harness_that_fails_to_start_reports_its_stderr() {
    let harness = HarnessConfig {
        name: None,
        command: "python3".to_owned(),
        args: vec![
            "-c".to_owned(),
            "import sys; sys.stderr.buffer.write(b'x' * 10000 + b'\\nno credentials\\n\\xff\\n'); sys.exit(2)".to_owned(),
        ],
        env: BTreeMap::new(),
        model: None,
        effort: None,
        permissions: PermissionPolicy::Ask,
    };
    let cwd = TempDir::new().expect("create working directory");
    let setup = SessionSetup {
        cwd: cwd.path().to_path_buf(),
        resume: None,
        seed: None,
        model: None,
        options: BTreeMap::new(),
        env: BTreeMap::new(),
        tools: None,
    };

    let error = Session::open(&harness, setup)
        .await
        .expect_err("harness exits during startup");
    assert!(
        matches!(&error, Error::Startup { exit, .. }
            if exit.contains("no credentials")
                && exit.contains('\u{fffd}')
                && exit.len() < 5000),
        "{error}"
    );
}

#[cfg(target_os = "linux")]
fn reported_pids(reply: &str) -> Vec<u32> {
    reply
        .trim_start_matches("echo: pids ")
        .split(' ')
        .map(|pid| pid.parse().expect("fixture reports pids"))
        .collect()
}

#[cfg(target_os = "linux")]
fn process_alive(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| !stat.contains(") Z "))
}

#[cfg(target_os = "linux")]
async fn wait_for_exit(pids: &[u32]) {
    let deadline = tokio::time::Instant::now() + PATIENCE;
    while pids.iter().any(|pid| process_alive(*pid)) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "{pids:?} still alive"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn dropping_a_session_kills_its_process_group() {
    let mut harnessed = Harnessed::open(&fixture(&[]), |_setup| {}).await;
    let reply = text(&harnessed.turn("spawn-child").await);
    let pids = reported_pids(&reply);
    assert_eq!(pids.len(), 2, "{reply}");
    assert!(pids.iter().all(|pid| process_alive(*pid)), "{pids:?}");

    drop(harnessed);
    wait_for_exit(&pids).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn dropping_a_session_blocked_on_a_full_stdin_pipe_kills_the_group() {
    let mut harnessed = Harnessed::open(&fixture(&[]), |_setup| {}).await;
    let gate = harnessed.cwd.path().join("stall");
    let reply = text(&harnessed.turn(&format!("stall {}", gate.display())).await);
    let pids = reported_pids(&reply);
    assert_eq!(pids.len(), 2, "{reply}");
    assert!(pids.iter().all(|pid| process_alive(*pid)), "{pids:?}");
    let stalled = PathBuf::from(format!("{}.stalled", gate.display()));
    wait_for(&stalled).await;

    // A prompt larger than the pipe buffer blocks the connection's writer.
    harnessed.prompt(&"x".repeat(1024 * 1024));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(pids.iter().all(|pid| process_alive(*pid)), "{pids:?}");

    drop(harnessed);
    wait_for_exit(&pids).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn dropping_an_open_future_kills_the_harness() {
    let cwd = TempDir::new().expect("create working directory");
    let pidfile = cwd.path().join("pid");
    let harness = HarnessConfig {
        name: None,
        command: "sh".to_owned(),
        args: vec![
            "-c".to_owned(),
            format!("echo $$ > '{}'; sleep 600", pidfile.display()),
        ],
        env: BTreeMap::new(),
        model: None,
        effort: None,
        permissions: PermissionPolicy::Ask,
    };
    let setup = SessionSetup {
        cwd: cwd.path().to_path_buf(),
        resume: None,
        seed: None,
        model: None,
        options: BTreeMap::new(),
        env: BTreeMap::new(),
        tools: None,
    };
    let opened = tokio::time::timeout(Duration::from_secs(1), Session::open(&harness, setup));
    assert!(
        opened.await.is_err(),
        "the harness never answers initialize"
    );
    wait_for(&pidfile).await;
    let pid: u32 = std::fs::read_to_string(&pidfile)
        .expect("read pid")
        .trim()
        .parse()
        .expect("parse pid");
    wait_for_exit(&[pid]).await;
}

#[tokio::test]
async fn large_tool_payloads_are_capped_when_the_reader_is_stalled() {
    let mut harnessed = Harnessed::open(&fixture(&[]), |_setup| {}).await;
    let release = harnessed.cwd.path().join("big.release");
    harnessed.prompt(&format!("big-tool {}", release.display()));
    wait_for(&PathBuf::from(format!("{}.started", release.display()))).await;
    std::fs::write(&release, "").expect("release big tool");
    let events = harnessed.finish().await;
    let reports = reported_tools(&events);
    assert_eq!(reports.len(), 1, "{reports:#?}");
    let (_, call) = &reports[0];
    assert_eq!(call.title.len(), 1024);
    assert_eq!(call.status, ToolStatus::Completed);
    assert_eq!(call.path.as_deref(), Some("src/main.rs"));
    assert_eq!(call.command, None);
    let output = call.output.as_deref().unwrap_or_default();
    assert_eq!(output.len(), 64 * 1024);
    assert!(
        output.bytes().all(|byte| byte == b'C'),
        "the output is capped"
    );
    assert!(call.truncated);
}

#[tokio::test]
async fn tool_updates_keep_truncation_state_and_order() {
    let mut harnessed = Harnessed::open(&fixture(&[]), |_setup| {}).await;
    let release = harnessed.cwd.path().join("diff.release");
    let raw_release = PathBuf::from(format!("{}.raw", release.display()));
    harnessed.prompt(&format!("big-diff {}", release.display()));
    wait_for(&PathBuf::from(format!("{}.started", release.display()))).await;
    std::fs::write(&release, "").expect("release big diff");

    let mut events = Vec::new();
    loop {
        let event = harnessed.next().await;
        let completed = matches!(
            &event,
            HarnessEvent::Tool { call, .. } if call.status == ToolStatus::Completed
        );
        events.push(event);
        if completed {
            break;
        }
    }
    let reports = reported_tools(&events);
    assert_eq!(reports.len(), 1, "{reports:#?}");
    let (entry, status_only) = &reports[0];
    assert_eq!(status_only.status, ToolStatus::Completed);
    assert_eq!(status_only.output, None);
    let diff = status_only.diff.as_ref().expect("diff");
    assert_eq!(diff.path, "big.txt");
    assert_eq!(diff.old_text.len(), 64 * 1024);
    assert_eq!(diff.new_text.len(), 64 * 1024);
    assert!(
        status_only.truncated,
        "a truncated diff stays flagged after a status-only update"
    );

    wait_for(&PathBuf::from(format!("{}.started", raw_release.display()))).await;
    std::fs::write(&raw_release, "").expect("release raw output update");
    let rest = harnessed.finish().await;
    assert!(
        matches!(
            rest.as_slice(),
            [HarnessEvent::Tool { .. }, HarnessEvent::TurnDone { .. }]
        ),
        "raw-output update precedes TurnDone: {rest:#?}"
    );
    let reports = reported_tools(&rest);
    assert_eq!(reports.len(), 1, "{reports:#?}");
    assert_eq!(&reports[0].0, entry, "the same tool entry is updated");
    let call = &reports[0].1;
    assert_eq!(call.status, ToolStatus::Completed);
    assert_eq!(call.output.as_deref(), Some("small output"));
    let diff = call.diff.as_ref().expect("diff remains displayed");
    assert_eq!(diff.old_text.len(), 64 * 1024);
    assert_eq!(diff.new_text.len(), 64 * 1024);
    assert!(
        call.truncated,
        "a truncated diff stays flagged after a raw-output-only update"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn overloaded_event_stream_fails_the_turn_and_terminates_the_session() {
    let mut harnessed = Harnessed::open(&fixture(&[]), |_setup| {}).await;
    let reply = text(&harnessed.turn("spawn-child").await);
    let pids = reported_pids(&reply);
    let done = harnessed.cwd.path().join("flood.done");
    harnessed.prompt(&format!("flood 100 {}", done.display()));

    // Leave the event reader stalled: the producer must fail the session
    // instead of buffering without bound, and kill the process group.
    wait_for_exit(&pids).await;
    let events = harnessed.rest().await;
    assert!(
        events.len() <= 66,
        "the event queue is bounded to its budget plus the terminal pair: {}",
        events.len()
    );
    assert!(
        matches!(events.as_slice(), [
            ..,
            HarnessEvent::TurnDone { end: TurnEnd::Failed { message }, .. },
            HarnessEvent::Exited { .. },
        ] if message.contains("fell behind")),
        "terminal events are not starved: {events:#?}"
    );
}
