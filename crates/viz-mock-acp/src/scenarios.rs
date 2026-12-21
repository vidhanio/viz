//! Prompt-trigger dispatch for the mock ACP harness.

use std::{
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use agent_client_protocol_schema::v1::{
    ContentBlock, EmbeddedResourceResource, Error, PermissionOption, PermissionOptionKind,
    SessionId, SessionUpdate, StopReason, ToolCall, ToolCallUpdate, ToolCallUpdateFields, ToolKind,
    Usage, UsageUpdate,
};
use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    forms,
    rpc::{Connection, MessageBody, is_cancel_for},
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
        Scenario::Echo => echo(conn, session, context_seed, prompt),
        Scenario::NoReply => {
            tools::send_prose(conn, session, "NO_REPLY")?;
            Ok(PromptOutcome::completed())
        }
        Scenario::Sh(command) => {
            let output = shell(cwd(server, session)?, command)?;
            echo(conn, session, context_seed, &output)
        }
        Scenario::Remember(note) => {
            let path = cwd(server, session)?.join("MEMORY.md");
            append_file(&path, &format!("{note}\n"))?;
            echo(conn, session, context_seed, prompt)
        }
        Scenario::Ask => {
            let outcome = forms::ask(conn, session)?;
            if outcome.cancelled {
                return Ok(PromptOutcome::cancelled());
            }
            echo(conn, session, context_seed, &outcome.value)
        }
        Scenario::AskTyped => {
            let outcome = forms::ask_typed(conn, session)?;
            if outcome.cancelled {
                return Ok(PromptOutcome::cancelled());
            }
            echo(conn, session, context_seed, &outcome.value)
        }
        Scenario::AskEmpty => {
            let outcome = forms::ask_empty(conn, session)?;
            if outcome.cancelled {
                return Ok(PromptOutcome::cancelled());
            }
            echo(conn, session, context_seed, &outcome.value)
        }
        Scenario::AskWhileCancelling => {
            tools::send_prose(conn, session, "waiting")?;
            let _ = conn.wait_cancel(session)?;
            let outcome =
                forms::question_outcome(conn, session, "late-question", forms::Withdraw::None)?;
            tools::send_prose(conn, session, &format!("late={}", outcome.value))?;
            Ok(PromptOutcome::cancelled())
        }
        Scenario::AskThenEnd => {
            forms::ask_then_end(conn, session)?;
            tools::send_prose(conn, session, "ended with a question")?;
            Ok(PromptOutcome::completed())
        }
        Scenario::AskWithdraw => {
            let outcome = forms::question_outcome(
                conn,
                session,
                "fixture-withdrawn",
                forms::Withdraw::Immediate,
            )?;
            if outcome.cancelled {
                return Ok(PromptOutcome::cancelled());
            }
            echo(
                conn,
                session,
                context_seed,
                &format!("withdrawn outcome={}", outcome.value),
            )
        }
        Scenario::FormScroll => {
            let outcome = forms::form_scroll(conn, session)?;
            if outcome.cancelled {
                return Ok(PromptOutcome::cancelled());
            }
            echo(conn, session, context_seed, &outcome.value)
        }
        Scenario::Question => {
            let outcome =
                forms::question_outcome(conn, session, "fixture-question", forms::Withdraw::None)?;
            if outcome.cancelled {
                return Ok(PromptOutcome::cancelled());
            }
            echo(
                conn,
                session,
                context_seed,
                &format!("outcome={}", outcome.value),
            )
        }
        Scenario::ExpireQuestion(gate) => {
            let outcome = forms::question_outcome(
                conn,
                session,
                "fixture-expiring",
                forms::Withdraw::AfterGate(gate),
            )?;
            if outcome.cancelled {
                return Ok(PromptOutcome::cancelled());
            }
            echo(
                conn,
                session,
                context_seed,
                &format!("expired outcome={}", outcome.value),
            )
        }
        Scenario::WaitCancel => {
            tools::send_prose(conn, session, "waiting")?;
            let _ = conn.wait_cancel(session)?;
            Ok(PromptOutcome::cancelled())
        }
        Scenario::WaitCancelCount(gate) => {
            tools::send_prose(conn, session, "waiting")?;
            let count = conn.count_cancels_until_quiet(session, Duration::from_millis(100))?;
            fs::write(format!("{gate}.cancels"), format!("{count}\n"))
                .map_err(|error| Error::new(-32603, format!("write cancel count: {error}")))?;
            Ok(PromptOutcome::cancelled())
        }
        Scenario::SteerTool(gate) => {
            crate::steer::report_steer_tool(conn, session, gate)?;
            Ok(PromptOutcome::cancelled())
        }
        Scenario::SteerTools(gate) => {
            crate::steer::report_steer_tools(conn, session, gate)?;
            Ok(PromptOutcome::cancelled())
        }
        Scenario::SteerConsecutive(gate) => {
            crate::steer::report_steer_consecutive(conn, session, gate)?;
            Ok(PromptOutcome::cancelled())
        }
        Scenario::SteerFormTool(gate) => {
            crate::steer::report_steer_form_tool(conn, session, gate)?;
            Ok(PromptOutcome::cancelled())
        }
        Scenario::SteerPermissionTool(gate) => {
            crate::steer::report_steer_permission_tool(conn, session, gate)?;
            Ok(PromptOutcome::cancelled())
        }
        Scenario::SteerCrash(gate) => {
            crate::steer::report_steer_crash(conn, session, gate)?;
            Ok(PromptOutcome::cancelled())
        }
        Scenario::Mixed => {
            tools::report_mixed(conn, session)?;
            Ok(PromptOutcome::completed())
        }
        Scenario::Tool => {
            tools::report_simple_tools(conn, session)?;
            echo(conn, session, context_seed, prompt)
        }
        Scenario::ToolKinds => {
            tools::report_tool_kinds(conn, session)?;
            echo(conn, session, context_seed, prompt)
        }
        Scenario::NativeDiff => {
            tools::report_native_diff(conn, session)?;
            echo(conn, session, context_seed, prompt)
        }
        Scenario::SearchUpdate => {
            tools::report_search_update(conn, session)?;
            echo(conn, session, context_seed, prompt)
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
                let outcome = forms::permission_outcome(
                    conn,
                    session,
                    &id,
                    forms::allow_once_options(),
                    tool_call,
                )?;
                if outcome.cancelled {
                    return Ok(PromptOutcome::cancelled());
                }
                outcomes.push(format!("{kind_name}={}", outcome.value));
            }
            echo(conn, session, context_seed, &outcomes.join(" "))
        }
        Scenario::ApprovePersistent => {
            let outcome = permission_with_options(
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
            if outcome.cancelled {
                return Ok(PromptOutcome::cancelled());
            }
            echo(
                conn,
                session,
                context_seed,
                &format!("outcome={}", outcome.value),
            )
        }
        Scenario::ApproveBoth => {
            let outcome = permission_with_options(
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
            if outcome.cancelled {
                return Ok(PromptOutcome::cancelled());
            }
            echo(
                conn,
                session,
                context_seed,
                &format!("outcome={}", outcome.value),
            )
        }
        Scenario::ApproveAlwaysOnly => {
            let outcome = permission_with_options(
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
            if outcome.cancelled {
                return Ok(PromptOutcome::cancelled());
            }
            echo(
                conn,
                session,
                context_seed,
                &format!("outcome={}", outcome.value),
            )
        }
        Scenario::ApproveRejectOnly => {
            let outcome = permission_with_options(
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
            if outcome.cancelled {
                return Ok(PromptOutcome::cancelled());
            }
            echo(
                conn,
                session,
                context_seed,
                &format!("outcome={}", outcome.value),
            )
        }
        Scenario::ApproveLinked => {
            let first_tool = ToolCall::new("fixture-linked", "Linked action")
                .kind(ToolKind::Execute)
                .status(agent_client_protocol_schema::v1::ToolCallStatus::Pending);
            conn.send_update(session, SessionUpdate::ToolCall(first_tool))?;
            let first = permission_with_options(
                conn,
                session,
                "fixture-linked",
                forms::allow_once_options(),
                "Linked action",
                Some(json!({"command": "echo from permission"})),
            )?;
            if first.cancelled {
                return Ok(PromptOutcome::cancelled());
            }
            let second_tool = ToolCall::new("fixture-replaced", "Linked action")
                .kind(ToolKind::Execute)
                .status(agent_client_protocol_schema::v1::ToolCallStatus::Pending)
                .raw_input(json!({"command": "echo old"}));
            conn.send_update(session, SessionUpdate::ToolCall(second_tool))?;
            let second = permission_with_options(
                conn,
                session,
                "fixture-replaced",
                forms::allow_once_options(),
                "Linked action",
                Some(json!({"command": "echo new"})),
            )?;
            if second.cancelled {
                return Ok(PromptOutcome::cancelled());
            }
            echo(
                conn,
                session,
                context_seed,
                &format!("outcome={},{}", first.value, second.value),
            )
        }
        Scenario::ApproveUnseen => {
            let outcome = permission_with_options(
                conn,
                session,
                "fixture-unseen",
                forms::allow_once_options(),
                "Run unseen",
                Some(json!({"command": "echo unseen"})),
            )?;
            if outcome.cancelled {
                return Ok(PromptOutcome::cancelled());
            }
            echo(
                conn,
                session,
                context_seed,
                &format!("outcome={}", outcome.value),
            )
        }
        Scenario::Settings => echo(conn, session, context_seed, &server.settings_reply()),
        Scenario::Configured => echo(conn, session, context_seed, &server.configured_reply()),
        Scenario::Compact => {
            tools::report_compaction(conn, session)?;
            echo(conn, session, context_seed, prompt)
        }
        Scenario::Tokens {
            input,
            output,
            cached_read,
        } => Ok(PromptOutcome {
            usage: Some(
                Usage::new(input.saturating_add(output), input, output)
                    .cached_read_tokens(cached_read),
            ),
            ..PromptOutcome::completed()
        }),
        Scenario::Usage { used, size } => {
            conn.send_update(
                session,
                SessionUpdate::UsageUpdate(UsageUpdate::new(used, size)),
            )?;
            echo(conn, session, context_seed, prompt)
        }
        Scenario::Flood { count, done } => {
            tools::flood(conn, session, count, done)?;
            Ok(PromptOutcome::completed())
        }
        Scenario::PacedFlood {
            gate,
            count,
            delay_ms,
            done,
        } => {
            tools::hold(conn, gate)?;
            tools::paced_flood(conn, session, count, delay_ms, done)?;
            Ok(PromptOutcome::completed())
        }
        Scenario::SpawnChild => {
            let child = spawn_sleep_child()?;
            let reply = format!("pids {} {child}", std::process::id());
            echo(conn, session, context_seed, &reply)
        }
        Scenario::SessionId => {
            let reply = format!("session={session}");
            echo(conn, session, context_seed, &reply)
        }
        Scenario::Notice => {
            tools::emit_notice(conn, session)?;
            echo(conn, session, context_seed, prompt)
        }
        Scenario::NoticeHold(gate) => {
            tools::hold(conn, gate)?;
            tools::emit_notice(conn, session)?;
            echo(conn, session, context_seed, prompt)
        }
        Scenario::Commands => {
            tools::send_commands(conn, session)?;
            echo(conn, session, context_seed, "commands listed")
        }
        Scenario::Markdown => {
            tools::send_prose(
                conn,
                session,
                "intro\n\n```rust\n    let x = 1;\n    let y = 2;\n```\n\n# Heading\n\n- item one\n- item two\n\nplain after",
            )?;
            Ok(PromptOutcome::completed())
        }
        Scenario::Plan => {
            tools::report_plan(conn, session)?;
            echo(conn, session, context_seed, prompt)
        }
        Scenario::PlanInterleave => {
            crate::steer::report_plan_interleave(conn, session)?;
            echo(conn, session, context_seed, prompt)
        }
        Scenario::EmptyPlan => {
            crate::steer::report_empty_plan(conn, session)?;
            echo(conn, session, context_seed, prompt)
        }
        Scenario::ImageBad => {
            tools::report_bad_image(conn, session)?;
            echo(conn, session, context_seed, "image emitted")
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
            echo(conn, session, context_seed, &reply)
        }
        Scenario::RestoredBy => {
            let reply = format!("restored={}", server.restored_by().unwrap_or("None"));
            echo(conn, session, context_seed, &reply)
        }
        Scenario::OpenQuestion => {
            let reply = format!("open-question={}", server.open_question().unwrap_or("None"));
            echo(conn, session, context_seed, &reply)
        }
        Scenario::InspectPrompt => {
            let reply = inspect_prompt(server, session, Some(blocks))?;
            echo(conn, session, context_seed, &reply)
        }
        Scenario::Stall(gate) => {
            let child = spawn_sleep_child()?;
            let reply = format!("pids {} {child}", std::process::id());
            let outcome = echo(conn, session, context_seed, &reply)?;
            Ok(outcome.with_after(AfterResponse::Stall {
                marker: gate.to_owned(),
            }))
        }
        Scenario::BigTool(release) => {
            tools::report_big_tool(conn, session, release)?;
            echo(conn, session, context_seed, prompt)
        }
        Scenario::BigDiff(release) => {
            tools::report_big_diff(conn, session, release)?;
            Ok(PromptOutcome::completed())
        }
        Scenario::Entries { count, size } => {
            tools::report_entries(conn, session, count, size)?;
            echo(conn, session, context_seed, prompt)
        }
        Scenario::Churn { count, size } => {
            const MAX_CHURN_COUNT: usize = 1024;
            const MAX_CHURN_BYTES: usize = 48 * 1024 * 1024;
            if count > MAX_CHURN_COUNT || size.saturating_mul(count) > MAX_CHURN_BYTES {
                return Err(Error::new(-32602, "churn payload exceeds fixture bounds"));
            }
            for step in 0..count {
                tools::send_prose(conn, session, &format!("{step}:{}", "x".repeat(size)))?;
            }
            echo(conn, session, context_seed, prompt)
        }
        Scenario::PartialProse(gate) => {
            for (step, piece) in [(0, "before "), (1, "the crash")] {
                tools::send_prose(conn, session, piece)?;
                tools::hold(conn, &format!("{gate}-{step}"))?;
            }
            echo(conn, session, context_seed, prompt)
        }
        Scenario::Stubborn(path) => {
            stubborn_response(conn, session, path)?;
            Ok(PromptOutcome::cancelled())
        }
        Scenario::Hold(gate) => {
            tools::hold(conn, gate)?;
            echo(conn, session, context_seed, prompt)
        }
    }
}

fn echo(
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

fn stubborn_response(conn: &mut Connection, session: &SessionId, path: &str) -> Result<(), Error> {
    drop(fs::write(format!("{path}.started"), ""));
    let mut cancels = 0_u64;
    loop {
        let Some(body) = conn.next_waiter_message()? else {
            std::process::exit(0);
        };
        if let MessageBody::Notification(notification) = body
            && is_cancel_for(&notification, session)
        {
            cancels += 1;
            append_file(
                Path::new(&format!("{path}.cancels")),
                &format!("{cancels}\n"),
            )?;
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
) -> Result<forms::Outcome, Error> {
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
