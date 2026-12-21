//! Prompt-trigger dispatch for the mock ACP harness.

use std::{
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use agent_client_protocol_schema::v1::{
    ClientNotification, ContentBlock, EmbeddedResourceResource, Error, PermissionOption,
    PermissionOptionKind, SessionId, SessionUpdate, StopReason, ToolCall, ToolCallUpdate,
    ToolCallUpdateFields, ToolKind, Usage, UsageUpdate,
};
use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    forms,
    rpc::{Connection, MessageBody},
    session::{AfterResponse, Server},
    tools,
    triggers::Scenario,
};

/// Result of processing one `session/prompt` request.
#[derive(Debug)]
pub struct PromptOutcome {
    pub stop_reason: StopReason,
    pub usage: Option<Usage>,
    pub after: Vec<AfterResponse>,
}

impl PromptOutcome {
    const fn completed() -> Self {
        Self {
            stop_reason: StopReason::EndTurn,
            usage: None,
            after: Vec::new(),
        }
    }

    const fn cancelled() -> Self {
        Self {
            stop_reason: StopReason::Cancelled,
            usage: None,
            after: Vec::new(),
        }
    }

    const fn refused() -> Self {
        Self {
            stop_reason: StopReason::Refusal,
            usage: None,
            after: Vec::new(),
        }
    }

    fn with_after(mut self, action: AfterResponse) -> Self {
        self.after.push(action);
        self
    }
}

/// Executes one prompt turn.
///
/// # Errors
///
/// Returns a JSON-RPC internal error when a protocol exchange or required
/// filesystem operation fails.
#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "one flat scenario switch keeps every active prompt trigger visible in one place"
)]
pub fn run(
    server: &Server,
    conn: &mut Connection,
    session: &SessionId,
    blocks: &[ContentBlock],
    prompt: &str,
    context_seed: &str,
) -> Result<PromptOutcome, Error> {
    if prompt.contains("do isolated work") {
        let cwd = cwd(server, session)?;
        fs::write(cwd.join("stray.txt"), "isolated stray\n")
            .map_err(|error| Error::new(-32603, format!("write stray.txt: {error}")))?;
    }
    let scenario = Scenario::classify(prompt);
    match scenario {
        Scenario::Echo => echo(server, conn, session, context_seed, prompt),
        Scenario::NoReply => {
            tools::send_prose(conn, session, "NO_REPLY")?;
            Ok(PromptOutcome::completed())
        }
        Scenario::Sh(command) => {
            let output = shell(cwd(server, session)?, command)?;
            echo(server, conn, session, context_seed, &output)
        }
        Scenario::Remember(note) => {
            let path = cwd(server, session)?.join("MEMORY.md");
            append_file(&path, &format!("{note}\n"))?;
            echo(server, conn, session, context_seed, prompt)
        }
        Scenario::Ask => {
            let reply = forms::ask(conn, session)?;
            echo(server, conn, session, context_seed, &reply)
        }
        Scenario::AskTyped => {
            let reply = forms::ask_typed(conn, session)?;
            echo(server, conn, session, context_seed, &reply)
        }
        Scenario::AskEmpty => {
            let reply = forms::ask_empty(conn, session)?;
            echo(server, conn, session, context_seed, &reply)
        }
        Scenario::AskWhileCancelling => {
            tools::send_prose(conn, session, "waiting")?;
            let _ = conn.wait_cancel()?;
            let (action, _) = forms::question_outcome(conn, session, "late-question", false, None)?;
            tools::send_prose(conn, session, &format!("late={action}"))?;
            Ok(PromptOutcome::cancelled())
        }
        Scenario::AskThenEnd => {
            forms::ask_then_end(conn, session)?;
            tools::send_prose(conn, session, "ended with a question")?;
            Ok(PromptOutcome::completed())
        }
        Scenario::AskWithdraw => {
            let (action, _) =
                forms::question_outcome(conn, session, "fixture-withdrawn", true, None)?;
            echo(
                server,
                conn,
                session,
                context_seed,
                &format!("withdrawn outcome={action}"),
            )
        }
        Scenario::FormScroll => {
            let reply = forms::form_scroll(conn, session)?;
            echo(server, conn, session, context_seed, &reply)
        }
        Scenario::Question => {
            let (action, cancelled) =
                forms::question_outcome(conn, session, "fixture-question", false, None)?;
            if cancelled {
                return Ok(PromptOutcome::cancelled());
            }
            echo(
                server,
                conn,
                session,
                context_seed,
                &format!("outcome={action}"),
            )
        }
        Scenario::ExpireQuestion(gate) => {
            let (action, _) =
                forms::question_outcome(conn, session, "fixture-expiring", false, Some(gate))?;
            echo(
                server,
                conn,
                session,
                context_seed,
                &format!("expired outcome={action}"),
            )
        }
        Scenario::WaitCancel => {
            tools::send_prose(conn, session, "waiting")?;
            let _ = conn.wait_cancel()?;
            Ok(PromptOutcome::cancelled())
        }
        Scenario::Mixed => {
            tools::report_mixed(conn, session)?;
            Ok(PromptOutcome::completed())
        }
        Scenario::Tool => {
            tools::report_simple_tools(conn, session)?;
            echo(server, conn, session, context_seed, prompt)
        }
        Scenario::ToolKinds => {
            tools::report_tool_kinds(conn, session)?;
            echo(server, conn, session, context_seed, prompt)
        }
        Scenario::NativeDiff => {
            tools::report_native_diff(conn, session)?;
            echo(server, conn, session, context_seed, prompt)
        }
        Scenario::SearchUpdate => {
            tools::report_search_update(conn, session)?;
            echo(server, conn, session, context_seed, prompt)
        }
        Scenario::ApproveReadEdit => {
            let mut outcomes = Vec::new();
            for (kind_name, kind) in [("read", ToolKind::Read), ("edit", ToolKind::Edit)] {
                let id = format!("fixture-{kind_name}");
                let tool_call = ToolCallUpdate::new(
                    id.clone(),
                    ToolCallUpdateFields::new()
                        .title(format!("Fixture {kind_name}"))
                        .kind(kind),
                );
                let (outcome, cancelled) = forms::permission_outcome(
                    conn,
                    session,
                    &id,
                    forms::allow_once_options(),
                    tool_call,
                )?;
                if cancelled {
                    return Ok(PromptOutcome::cancelled());
                }
                outcomes.push(format!("{kind_name}={outcome}"));
            }
            echo(server, conn, session, context_seed, &outcomes.join(" "))
        }
        Scenario::ApprovePersistent => {
            let (outcome, cancelled) = permission_with_options(
                conn,
                session,
                "fixture-persistent",
                vec![
                    PermissionOption::new("allow", "Allow once", PermissionOptionKind::AllowOnce),
                    PermissionOption::new(
                        "reject-always",
                        "Reject always",
                        PermissionOptionKind::RejectAlways,
                    ),
                ],
                "Fixture action",
                None,
            )?;
            if cancelled {
                return Ok(PromptOutcome::cancelled());
            }
            echo(
                server,
                conn,
                session,
                context_seed,
                &format!("outcome={outcome}"),
            )
        }
        Scenario::ApproveBoth => {
            let (outcome, cancelled) = permission_with_options(
                conn,
                session,
                "fixture-both",
                vec![
                    PermissionOption::new(
                        "always",
                        "Allow always",
                        PermissionOptionKind::AllowAlways,
                    ),
                    PermissionOption::new("once", "Allow once", PermissionOptionKind::AllowOnce),
                ],
                "Fixture action",
                None,
            )?;
            if cancelled {
                return Ok(PromptOutcome::cancelled());
            }
            echo(
                server,
                conn,
                session,
                context_seed,
                &format!("outcome={outcome}"),
            )
        }
        Scenario::ApproveAlwaysOnly => {
            let (outcome, cancelled) = permission_with_options(
                conn,
                session,
                "fixture-always-only",
                vec![PermissionOption::new(
                    "always",
                    "Allow always",
                    PermissionOptionKind::AllowAlways,
                )],
                "Fixture action",
                None,
            )?;
            if cancelled {
                return Ok(PromptOutcome::cancelled());
            }
            echo(
                server,
                conn,
                session,
                context_seed,
                &format!("outcome={outcome}"),
            )
        }
        Scenario::ApproveRejectOnly => {
            let (outcome, cancelled) = permission_with_options(
                conn,
                session,
                "fixture-reject-only",
                vec![
                    PermissionOption::new(
                        "reject-once",
                        "Reject once",
                        PermissionOptionKind::RejectOnce,
                    ),
                    PermissionOption::new(
                        "reject-always",
                        "Reject always",
                        PermissionOptionKind::RejectAlways,
                    ),
                ],
                "Fixture action",
                None,
            )?;
            if cancelled {
                return Ok(PromptOutcome::cancelled());
            }
            echo(
                server,
                conn,
                session,
                context_seed,
                &format!("outcome={outcome}"),
            )
        }
        Scenario::ApproveLinked => {
            let first_tool = ToolCall::new("fixture-linked", "Linked action")
                .kind(ToolKind::Execute)
                .status(agent_client_protocol_schema::v1::ToolCallStatus::Pending);
            conn.send_update(session, SessionUpdate::ToolCall(first_tool))?;
            let (first, cancelled) = permission_with_options(
                conn,
                session,
                "fixture-linked",
                forms::allow_once_options(),
                "Linked action",
                Some(json!({"command": "echo from permission"})),
            )?;
            if cancelled {
                return Ok(PromptOutcome::cancelled());
            }
            let second_tool = ToolCall::new("fixture-replaced", "Linked action")
                .kind(ToolKind::Execute)
                .status(agent_client_protocol_schema::v1::ToolCallStatus::Pending)
                .raw_input(json!({"command": "echo old"}));
            conn.send_update(session, SessionUpdate::ToolCall(second_tool))?;
            let (second, cancelled) = permission_with_options(
                conn,
                session,
                "fixture-replaced",
                forms::allow_once_options(),
                "Linked action",
                Some(json!({"command": "echo new"})),
            )?;
            if cancelled {
                return Ok(PromptOutcome::cancelled());
            }
            echo(
                server,
                conn,
                session,
                context_seed,
                &format!("outcome={first},{second}"),
            )
        }
        Scenario::ApproveUnseen => {
            let (outcome, cancelled) = permission_with_options(
                conn,
                session,
                "fixture-unseen",
                forms::allow_once_options(),
                "Run unseen",
                Some(json!({"command": "echo unseen"})),
            )?;
            if cancelled {
                return Ok(PromptOutcome::cancelled());
            }
            echo(
                server,
                conn,
                session,
                context_seed,
                &format!("outcome={outcome}"),
            )
        }
        Scenario::Settings => echo(
            server,
            conn,
            session,
            context_seed,
            &server.settings_reply(),
        ),
        Scenario::Configured => echo(
            server,
            conn,
            session,
            context_seed,
            &server.configured_reply(),
        ),
        Scenario::Compact => {
            tools::report_compaction(conn, session)?;
            echo(server, conn, session, context_seed, prompt)
        }
        Scenario::Tokens {
            input,
            output,
            cached_read,
        } => Ok(PromptOutcome {
            usage: Some(Usage::new(input + output, input, output).cached_read_tokens(cached_read)),
            ..PromptOutcome::completed()
        }),
        Scenario::Usage { used, size } => {
            conn.send_update(
                session,
                SessionUpdate::UsageUpdate(UsageUpdate::new(used, size)),
            )?;
            echo(server, conn, session, context_seed, prompt)
        }
        Scenario::Flood { count, done } => {
            tools::flood(conn, session, count, done)?;
            Ok(PromptOutcome::completed())
        }
        Scenario::SpawnChild => {
            let child = spawn_sleep_child()?;
            let reply = format!("pids {} {child}", std::process::id());
            echo(server, conn, session, context_seed, &reply)
        }
        Scenario::SessionId => {
            let reply = format!("session={session}");
            echo(server, conn, session, context_seed, &reply)
        }
        Scenario::Notice => {
            tools::emit_notice(conn, session)?;
            echo(server, conn, session, context_seed, prompt)
        }
        Scenario::NoticeHold(gate) => {
            tools::hold(gate);
            tools::emit_notice(conn, session)?;
            echo(server, conn, session, context_seed, prompt)
        }
        Scenario::Commands => {
            tools::send_commands(conn, session)?;
            echo(server, conn, session, context_seed, "commands listed")
        }
        Scenario::Markdown => {
            tools::send_prose(
                conn,
                session,
                "intro\n\n```rust\n    let x = 1;\n    let y = 2;\n```\n\n# Heading\n\n- item one\n- item two\n\nplain after",
            )?;
            Ok(PromptOutcome::completed())
        }
        Scenario::ImageBad => {
            tools::report_bad_image(conn, session)?;
            echo(server, conn, session, context_seed, "image emitted")
        }
        Scenario::Refuse => {
            tools::send_prose(conn, session, "I can't help with that.")?;
            Ok(PromptOutcome::refused())
        }
        Scenario::Crash => {
            tools::send_prose(conn, session, "before crash")?;
            eprintln!("fixture crashed on purpose");
            drop(std::io::stderr().flush());
            std::process::exit(3);
        }
        Scenario::SystemPrompt => {
            let reply = server.system_reply();
            echo(server, conn, session, context_seed, &reply)
        }
        Scenario::RestoredBy => {
            let reply = format!("restored={}", server.restored_by().unwrap_or("None"));
            echo(server, conn, session, context_seed, &reply)
        }
        Scenario::OpenQuestion => {
            let reply = format!("open-question={}", server.open_question().unwrap_or("None"));
            echo(server, conn, session, context_seed, &reply)
        }
        Scenario::InspectPrompt => {
            let reply = inspect_prompt(server, session, Some(blocks))?;
            echo(server, conn, session, context_seed, &reply)
        }
        Scenario::Stall(gate) => {
            let child = spawn_sleep_child()?;
            let reply = format!("pids {} {child}", std::process::id());
            let outcome = echo(server, conn, session, context_seed, &reply)?;
            Ok(outcome.with_after(AfterResponse::Stall {
                marker: gate.to_owned(),
            }))
        }
        Scenario::BigTool(release) => {
            tools::report_big_tool(conn, session, release)?;
            echo(server, conn, session, context_seed, prompt)
        }
        Scenario::BigDiff(release) => {
            tools::report_big_diff(conn, session, release)?;
            Ok(PromptOutcome::completed())
        }
        Scenario::Entries { count, size } => {
            tools::report_entries(conn, session, count, size)?;
            echo(server, conn, session, context_seed, prompt)
        }
        Scenario::Churn { count, size } => {
            for step in 0..count {
                tools::send_prose(conn, session, &format!("{step}:{}", "x".repeat(size)))?;
            }
            echo(server, conn, session, context_seed, prompt)
        }
        Scenario::PartialProse(gate) => {
            for (step, piece) in [(0, "before "), (1, "the crash")] {
                tools::send_prose(conn, session, piece)?;
                tools::hold(&format!("{gate}-{step}"));
            }
            echo(server, conn, session, context_seed, prompt)
        }
        Scenario::Stubborn(path) => {
            stubborn_response(conn, path)?;
            Ok(PromptOutcome::cancelled())
        }
        Scenario::Hold(gate) => {
            tools::hold(gate);
            echo(server, conn, session, context_seed, prompt)
        }
    }
}

fn echo(
    _server: &Server,
    conn: &mut Connection,
    session: &SessionId,
    context_seed: &str,
    prompt: &str,
) -> Result<PromptOutcome, Error> {
    tools::send_prose(conn, session, &format!("echo: {context_seed}{prompt}"))?;
    Ok(PromptOutcome::completed())
}

fn cwd<'a>(server: &'a Server, session: &SessionId) -> Result<&'a Path, Error> {
    server
        .cwd(session)
        .ok_or_else(|| Error::new(-32603, format!("unknown session {session}")))
}

fn append_file(path: &Path, text: &str) -> Result<(), Error> {
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|error| Error::new(-32603, format!("open {}: {error}", path.display())))?;
    file.write_all(text.as_bytes())
        .map_err(|error| Error::new(-32603, format!("write {}: {error}", path.display())))
}

fn shell(cwd: &Path, command: &str) -> Result<String, Error> {
    let output = Command::new("sh")
        .arg("-c")
        .arg(command)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| Error::new(-32603, format!("run shell command: {error}")))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let code = output.status.code().unwrap_or(-1);
    Ok(format!("exit={code}\n{stdout}{stderr}"))
}

fn spawn_sleep_child() -> Result<u32, Error> {
    let child = Command::new("sleep")
        .arg("600")
        .spawn()
        .map_err(|error| Error::new(-32603, format!("spawn sleep child: {error}")))?;
    Ok(child.id())
}

fn stubborn_response(conn: &mut Connection, path: &str) -> Result<(), Error> {
    drop(fs::write(format!("{path}.started"), ""));
    let mut cancels = 0_u64;
    loop {
        let Some(envelope) = conn.read_message()? else {
            std::process::exit(0);
        };
        if let MessageBody::Notification(notification) = envelope.into_body() {
            let params = notification.params.clone().unwrap_or(Value::Null);
            if matches!(
                ClientNotification::from_method_and_params(&notification.method, &params),
                Ok(ClientNotification::CancelNotification(_))
            ) {
                cancels += 1;
                append_file(
                    Path::new(&format!("{path}.cancels")),
                    &format!("{cancels}\n"),
                )?;
            }
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "builds one typed permission request from fixture fields"
)]
fn permission_with_options(
    conn: &mut Connection,
    session: &SessionId,
    id: &str,
    options: Vec<PermissionOption>,
    title: &str,
    raw_input: Option<Value>,
) -> Result<(String, bool), Error> {
    let mut fields = ToolCallUpdateFields::new().title(title);
    if raw_input.is_some() {
        fields = fields.kind(ToolKind::Execute);
    }
    if let Some(input) = raw_input {
        fields = fields.raw_input(input);
    }
    forms::permission_outcome(
        conn,
        session,
        id,
        options,
        ToolCallUpdate::new(id.to_owned(), fields),
    )
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InspectSummary<'a> {
    session_id: &'a SessionId,
    additional_directories: &'a [PathBuf],
    blocks: Vec<InspectBlock>,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum InspectBlock {
    Text,
    Image {
        #[serde(rename = "mimeType")]
        mime_type: String,
        #[serde(rename = "hasData")]
        has_data: bool,
    },
    Audio {
        #[serde(rename = "mimeType")]
        mime_type: String,
        #[serde(rename = "hasData")]
        has_data: bool,
    },
    Resource {
        uri: String,
        #[serde(rename = "mimeType")]
        mime_type: Option<String>,
        text: Option<String>,
        #[serde(rename = "hasBlob")]
        has_blob: bool,
    },
    ResourceLink {
        name: String,
        uri: String,
        #[serde(rename = "mimeType")]
        mime_type: Option<String>,
    },
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "unknown future content blocks summarize as plain text"
)]
fn inspect_block(block: &ContentBlock) -> InspectBlock {
    match block {
        ContentBlock::Image(image) => InspectBlock::Image {
            mime_type: image.mime_type.clone(),
            has_data: !image.data.is_empty(),
        },
        ContentBlock::Audio(audio) => InspectBlock::Audio {
            mime_type: audio.mime_type.clone(),
            has_data: !audio.data.is_empty(),
        },
        ContentBlock::ResourceLink(link) => InspectBlock::ResourceLink {
            name: link.name.clone(),
            uri: link.uri.clone(),
            mime_type: link.mime_type.clone(),
        },
        ContentBlock::Resource(resource) => match &resource.resource {
            EmbeddedResourceResource::TextResourceContents(text) => InspectBlock::Resource {
                uri: text.uri.clone(),
                mime_type: text.mime_type.clone(),
                text: Some(text.text.clone()),
                has_blob: false,
            },
            EmbeddedResourceResource::BlobResourceContents(blob) => InspectBlock::Resource {
                uri: blob.uri.clone(),
                mime_type: blob.mime_type.clone(),
                text: None,
                has_blob: true,
            },
            _ => InspectBlock::Resource {
                uri: String::new(),
                mime_type: None,
                text: None,
                has_blob: false,
            },
        },
        _ => InspectBlock::Text,
    }
}

fn inspect_prompt(
    server: &Server,
    session: &SessionId,
    blocks: Option<&[ContentBlock]>,
) -> Result<String, Error> {
    let blocks = blocks.map_or_else(Vec::new, |blocks| {
        blocks.iter().map(inspect_block).collect()
    });
    let summary = InspectSummary {
        session_id: session,
        additional_directories: server.additional_dirs(),
        blocks,
    };
    serde_json::to_string(&summary)
        .map_err(|error| Error::new(-32603, format!("encode inspect-prompt: {error}")))
}
