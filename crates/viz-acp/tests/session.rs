//! Sessions against the real `echo_acp.py` fixture harness.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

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
    EntryId, HarnessOption, NoticeLevel, OptionKind, OptionValue, QuestionAnswer,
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

/// An open session, its events, and its working directory.
struct Harnessed {
    session: Session,
    events: Events,
    _cwd: TempDir,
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
            _cwd: cwd,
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
    events
        .iter()
        .filter_map(|event| {
            if let HarnessEvent::TextDelta { chunk, .. } = event {
                Some(chunk.as_str())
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

#[tokio::test]
async fn text_streams_into_one_block_and_the_turn_completes() {
    let mut harnessed = Harnessed::open(&fixture(&[]), |_setup| {}).await;
    let events = harnessed.turn("hello").await;

    assert_eq!(text(&events), "echo: hello");
    assert_eq!(end(&events), &TurnEnd::Completed);
    assert_eq!(selected(last_options(&events), "model"), Some("echo"));
    let blocks: Vec<&EntryId> = events
        .iter()
        .filter_map(|event| {
            if let HarnessEvent::TextDelta { entry, .. } = event {
                Some(entry)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(blocks.len(), 1);

    let next = harnessed.turn("again").await;
    assert_eq!(text(&next), "echo: again");
    let next_block = next.iter().find_map(|event| {
        if let HarnessEvent::TextDelta { entry, .. } = event {
            Some(entry)
        } else {
            None
        }
    });
    assert_ne!(
        next_block,
        blocks.first().copied(),
        "each turn starts a new block"
    );
}

#[tokio::test]
async fn tool_calls_update_their_entry_in_place() {
    let mut harnessed = Harnessed::open(&fixture(&[]), |_setup| {}).await;
    let events = harnessed.turn("tool").await;

    let tools: Vec<(&EntryId, &viz_protocol::ToolCall)> = events
        .iter()
        .filter_map(|event| {
            if let HarnessEvent::Tool { entry, call } = event {
                Some((entry, call))
            } else {
                None
            }
        })
        .collect();
    assert_eq!(tools.len(), 4, "{tools:#?}");
    let (ok_entry, ok_start) = tools[0];
    let (ok_done_entry, ok_done) = tools[1];
    assert_eq!(ok_entry, ok_done_entry);
    assert_eq!(ok_start.status, ToolStatus::Running);
    assert_eq!(ok_start.kind, ToolKind::Bash);
    assert_eq!(ok_start.command.as_deref(), Some("echo hi"));
    assert_eq!(ok_done.status, ToolStatus::Completed);
    assert_eq!(ok_done.output.as_deref(), Some("hi"));

    let (fail_entry, fail_done) = tools[3];
    assert_eq!(tools[2].0, fail_entry);
    assert_ne!(ok_entry, fail_entry);
    assert_eq!(fail_done.status, ToolStatus::Failed);
    assert_eq!(fail_done.output.as_deref(), Some("exit status 1"));
    assert_eq!(text(&events), "echo: tool");
}

#[tokio::test]
async fn permission_requests_are_answered_through_questions() {
    let mut harnessed = Harnessed::open(&fixture(&[]), |_setup| {}).await;
    harnessed.prompt("approve");
    let pending = harnessed.question().await;

    assert_eq!(pending.question.message, "Allow Fixture action?");
    assert_eq!(pending.question.fields.len(), 1, "one choice field");
    let field = &pending.question.fields[0];
    assert_eq!(
        field.kind,
        QuestionFieldKind::Select {
            options: vec!["Allow once".to_owned()],
            default: Some("Allow once".to_owned()),
        }
    );
    let answer = QuestionAnswer::Accept {
        fields: BTreeMap::from([(field.id.clone(), json!("Allow once"))]),
    };
    pending.reply.send(answer).expect("harness waits");

    assert_eq!(text(&harnessed.finish().await), "echo: allow");
}

#[tokio::test]
async fn form_elicitations_are_answered_through_questions() {
    let mut harnessed = Harnessed::open(&fixture(&[]), |_setup| {}).await;
    harnessed.prompt("ask");
    let pending = harnessed.question().await;

    assert_eq!(pending.question.message, "Which color?");
    assert_eq!(pending.question.fields.len(), 1, "one field");
    let field = &pending.question.fields[0];
    assert_eq!(
        (field.id.as_str(), field.label.as_str()),
        ("color", "Color")
    );
    assert!(field.required);
    let answer = QuestionAnswer::Accept {
        fields: BTreeMap::from([("color".to_owned(), json!("teal"))]),
    };
    pending.reply.send(answer).expect("harness waits");
    assert_eq!(text(&harnessed.finish().await), "echo: color teal");

    harnessed.prompt("ask");
    drop(harnessed.question().await);
    assert_eq!(
        text(&harnessed.finish().await),
        "echo: declined cancel",
        "an unanswered question cancels"
    );
}

#[tokio::test]
async fn cancel_ends_the_running_turn() {
    let mut harnessed = Harnessed::open(&fixture(&[]), |_setup| {}).await;
    harnessed.prompt("wait-cancel");
    while !matches!(harnessed.next().await, HarnessEvent::TextDelta { .. }) {}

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

#[tokio::test]
async fn a_restored_session_mutes_its_replay_and_skips_the_seed() {
    let mut harnessed = Harnessed::open(&fixture(&["ECHO_ACP_RESUME=1"]), |setup| {
        setup.resume = Some("echo-earlier".to_owned());
        setup.seed = Some("user: earlier transcript".to_owned());
    })
    .await;

    assert_eq!(harnessed.session.id(), "echo-earlier");
    let events = harnessed.turn("hi").await;
    assert_eq!(text(&events), "echo: hi");
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, HarnessEvent::Notice { .. })),
        "{events:#?}"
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
        let schema = JsonObject::from_iter([("type".to_owned(), json!("object"))]);
        Ok(ListToolsResult::with_all_items(vec![Tool::new(
            "whoami",
            "Names the server",
            Arc::new(schema),
        )]))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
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

fn tools() -> McpTools {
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
        setup.tools = Some(tools());
    })
    .await;

    assert_eq!(text(&harnessed.turn("mcp tools").await), "echo: whoami");
    assert_eq!(
        text(&harnessed.turn("mcp whoami {}").await),
        "echo: acp whoami"
    );
}

#[tokio::test]
async fn mcp_tools_fall_back_to_a_stdio_subprocess() {
    let mut harnessed = Harnessed::open(&fixture(&[]), |setup| {
        setup.tools = Some(tools());
    })
    .await;

    assert_eq!(
        text(&harnessed.turn("mcp whoami {}").await),
        "echo: stdio whoami thr_test"
    );
}

#[tokio::test]
async fn a_crashed_harness_fails_the_turn_and_reports_its_stderr() {
    let mut harnessed = Harnessed::open(&fixture(&[]), |_setup| {}).await;
    harnessed.prompt("crash");

    let (mut failed, mut exited) = (false, None);
    while !failed || exited.is_none() {
        let event = harnessed.next().await;
        if let HarnessEvent::TurnDone { end, .. } = &event {
            failed = matches!(end, TurnEnd::Failed { .. });
            assert!(failed, "{end:?}");
        } else if let HarnessEvent::Exited { message } = event {
            exited = Some(message);
        }
    }
    let exited = exited.unwrap_or_default();
    assert!(exited.contains("fixture crashed on purpose"), "{exited}");
}

#[tokio::test]
async fn a_harness_that_fails_to_start_reports_its_stderr() {
    let harness = HarnessConfig {
        name: None,
        command: "sh".to_owned(),
        args: vec![
            "-c".to_owned(),
            "echo no credentials >&2; exit 2".to_owned(),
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
        matches!(&error, Error::Startup { exit, .. } if exit.contains("no credentials")),
        "{error}"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn dropping_a_session_kills_its_process_group() {
    let mut harnessed = Harnessed::open(&fixture(&[]), |_setup| {}).await;
    let reply = text(&harnessed.turn("spawn-child").await);
    let pids: Vec<u32> = reply
        .trim_start_matches("echo: pids ")
        .split(' ')
        .map(|pid| pid.parse().expect("fixture reports pids"))
        .collect();
    let alive = |pid: &u32| {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .is_ok_and(|stat| !stat.contains(") Z "))
    };
    assert_eq!(pids.len(), 2, "{reply}");
    assert!(pids.iter().all(alive), "{pids:?}");

    drop(harnessed);
    let deadline = tokio::time::Instant::now() + PATIENCE;
    while pids.iter().any(alive) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "{pids:?} still alive"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
