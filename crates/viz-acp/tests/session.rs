//! Sessions against the real `echo_acp.py` fixture harness.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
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
    DeltaKind, EntryId, HarnessOption, NoticeLevel, OptionKind, OptionValue, QuestionAnswer,
    QuestionFieldKind, ToolKind, ToolStatus,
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

    async fn question(&mut self) -> PendingQuestion {
        loop {
            if let HarnessEvent::Question(question) = self.next().await {
                return question;
            }
        }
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

fn turn_usage(events: &[HarnessEvent]) -> (Option<u64>, Option<u64>) {
    events
        .iter()
        .find_map(|event| {
            if let HarnessEvent::TurnDone { usage, .. } = event {
                Some((usage.input_tokens, usage.output_tokens))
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
    let deltas = events
        .iter()
        .filter(|event| matches!(event, HarnessEvent::Delta { .. }))
        .count();
    assert!(deltas >= 3, "{events:#?}");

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

#[tokio::test]
async fn permission_answers_are_validated_and_a_decline_rejects_once() {
    let mut harnessed = Harnessed::open(&fixture(&[]), |_setup| {}).await;
    harnessed.prompt("approve-choices");
    let pending = harnessed.question().await;

    let question = pending.question();
    assert_eq!(question.message, "Allow Fixture action?");
    assert_eq!(question.fields.len(), 1, "one choice field");
    let field = question.fields[0].id.clone();
    assert_eq!(
        question.fields[0].kind,
        QuestionFieldKind::Select {
            options: vec![
                "Allow once".to_owned(),
                "Reject always".to_owned(),
                "Reject once".to_owned(),
            ],
            default: Some("Allow once".to_owned()),
        }
    );
    let invalid = pending
        .answer(accept(&field, json!("Maybe")))
        .expect_err("not an option");
    assert!(invalid.reason.contains("choose one of"), "{invalid}");
    invalid
        .pending
        .answer(accept(&field, json!("Allow once")))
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
async fn form_answers_are_validated_before_the_harness_sees_them() {
    let mut harnessed = Harnessed::open(&fixture(&[]), |_setup| {}).await;
    harnessed.prompt("ask");
    let pending = harnessed.question().await;

    let question = pending.question();
    assert_eq!(question.message, "Which color?");
    let field = &question.fields[0];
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
    drop(harnessed.question().await);
    assert_eq!(
        text(&harnessed.finish().await),
        "echo: declined cancel",
        "a dropped question is cancelled"
    );
}

#[tokio::test]
async fn cancelling_a_turn_withdraws_its_questions() {
    let mut harnessed = Harnessed::open(&fixture(&[]), |_setup| {}).await;
    harnessed.prompt("approve-choices");
    let pending = harnessed.question().await;
    let id = pending.question().id.clone();

    harnessed.session.cancel().expect("send cancel");
    let events = harnessed.finish().await;
    assert!(
        matches!(events.as_slice(), [HarnessEvent::Withdrawn(withdrawn), .., HarnessEvent::TurnDone { end: TurnEnd::Cancelled, .. }] if *withdrawn == id),
        "{events:#?}"
    );
    pending
        .answer(accept("choice", json!("Allow once")))
        .expect("a late answer is discarded");
    assert_eq!(text(&harnessed.turn("after").await), "echo: after");
}

#[tokio::test]
async fn a_question_the_harness_withdraws_is_reported() {
    let mut harnessed = Harnessed::open(&fixture(&[]), |_setup| {}).await;
    harnessed.prompt("approve-withdraw");
    let pending = harnessed.question().await;

    let events = harnessed.finish().await;
    assert!(
        matches!(events.first(), Some(HarnessEvent::Withdrawn(id)) if id == &pending.question().id),
        "{events:#?}"
    );
    assert_eq!(text(&events), "echo: withdrawn outcome=cancelled");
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
    assert_eq!(text(&events), "echo: restored=load");
}

#[tokio::test]
async fn turn_usage_counts_the_tokens_each_turn_spent() {
    let mut fresh = Harnessed::open(&fixture(&[]), |_setup| {}).await;
    assert_eq!(
        turn_usage(&fresh.turn("tokens 100 10").await),
        (Some(100), Some(10))
    );
    assert_eq!(
        turn_usage(&fresh.turn("tokens 150 30").await),
        (Some(50), Some(20))
    );
    assert_eq!(
        turn_usage(&fresh.turn("hello").await),
        (None, None),
        "not reported"
    );

    let (mut resumed, _) = restored("resume").await;
    assert_eq!(
        turn_usage(&resumed.turn("tokens 900 90").await),
        (None, None),
        "a restored session's counters include turns viz did not see"
    );
    assert_eq!(
        turn_usage(&resumed.turn("tokens 950 99").await),
        (Some(50), Some(9))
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
struct Tools;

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
    McpTools::new(
        Tools,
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
    let mut harnessed = Harnessed::open(&fixture(&["ECHO_ACP_MCP=acp"]), |setup| {
        setup.tools = Some(mcp_tools());
    })
    .await;

    assert_eq!(
        text(&harnessed.turn("mcp-cancel-wait thr_child").await),
        "echo: wait=error -32800 list=acp agent_list"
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
    };
    let cwd = TempDir::new().expect("create working directory");
    let setup = SessionSetup {
        cwd: cwd.path().to_path_buf(),
        resume: None,
        seed: None,
        model: None,
        options: BTreeMap::new(),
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
    };
    let setup = SessionSetup {
        cwd: cwd.path().to_path_buf(),
        resume: None,
        seed: None,
        model: None,
        options: BTreeMap::new(),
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

    let release = harnessed.cwd.path().join("diff.release");
    harnessed.prompt(&format!("big-diff {}", release.display()));
    wait_for(&PathBuf::from(format!("{}.started", release.display()))).await;
    std::fs::write(&release, "").expect("release big diff");
    let events = harnessed.finish().await;
    let reports = reported_tools(&events);
    assert_eq!(reports.len(), 1, "{reports:#?}");
    let (_, call) = &reports[0];
    assert_eq!(call.status, ToolStatus::Completed);
    let diff = call.diff.as_ref().expect("diff");
    assert_eq!(diff.path, "big.txt");
    assert_eq!(diff.old_text.len(), 64 * 1024);
    assert_eq!(diff.new_text.len(), 64 * 1024);
    assert!(call.truncated);
}

#[tokio::test]
async fn flooding_updates_with_a_stalled_reader_preserves_order_and_finishes() {
    let mut harnessed = Harnessed::open(&fixture(&[]), |_setup| {}).await;
    let done = harnessed.cwd.path().join("flood.done");
    harnessed.prompt(&format!("flood 100 {}", done.display()));
    wait_for(&done).await;
    let events = harnessed.finish().await;
    let mut expected = (0..100)
        .map(|step| format!("t{step}"))
        .collect::<Vec<_>>()
        .join(" ");
    expected.push(' ');
    assert_eq!(text(&events), expected);
    let reports = reported_tools(&events);
    assert_eq!(reports.len(), 1, "{reports:#?}");
    let (_, call) = &reports[0];
    assert_eq!(call.title, "flood");
    assert_eq!(call.status, ToolStatus::Completed);
    let output = call.output.as_deref().unwrap_or_default();
    assert_eq!(output.len(), 64 * 1024);
    assert!(output.starts_with("99:"));
    assert!(call.truncated);
    assert_eq!(end(&events), &TurnEnd::Completed);
}
