"""Deterministic ACP fixture for viz's end-to-end smoke test."""

import json
import os
import re
import select
import subprocess
import sys
import time
import uuid


def send(message):
    print(json.dumps({"jsonrpc": "2.0", **message}), flush=True)


class AuthRequired(Exception):
    pass


class TurnFailure(Exception):
    """A JSON-RPC error response with optional structured provider data."""

    def __init__(self, code, message, data=None):
        super().__init__(message)
        self.code = code
        self.message = message
        self.data = data


system_prompt = ""
# The selected model; `deep` alone offers thinking levels.
model = "echo"
effort = "high"
speed = "standard"
additional_dirs = []
subagents_advertised = False
last_session_id = None
# The MCP servers each session was opened with, by session id.
mcp_servers = {}
# Each session's working directory, by session ID.
cwds = {}
# Run after the current response is sent, as output with no prompt running.
after_response = []
# Failed prompt invocations seen anywhere under this checkout, so a resend is
# visible to the smoke test even if it reopens the session first.
ATTEMPTS = os.path.join(os.getcwd(), ".echo-acp-attempts")
# `acp` when the harness reaches MCP servers over ACP (`mcp/message`), so it
# takes viz's tools that way and refuses them as a subprocess.
MCP_OVER_ACP = os.environ.get("ECHO_ACP_MCP") == "acp"
NO_SYSTEM_PROMPT = "--no-system-prompt" in sys.argv
# When set, v1 advertises native `session/set_title`; the smoke tests use a
# prefixed title path to hold there (`before-prompt:<path>`) or report an open
# tool after the title response (`followed-tool:<path>`).
TITLE = os.environ.get("ECHO_ACP_TITLE") == "1"
# When set, every prompt the harness receives is appended here as one JSON
# line with the session it arrived in, so a test can count executions rather
# than run rows.
PROMPT_LOG = os.environ.get("ECHO_ACP_PROMPT_LOG")
# How earlier `echo-` sessions can be restored: `1` or `load` by `session/load`
# (`load` also reports a title right after answering), `resume` by
# `session/resume` too, and `broken-resume` advertises resume but fails it.
RESUME = os.environ.get("ECHO_ACP_RESUME")
# When set, the first v1 `session/new` blocks like a slow harness start until
# the marker path exists, writing `<path>.started` first.
HOLD_OPEN = os.environ.get("ECHO_ACP_HOLD_OPEN")
# When set, `session/load` omits `configOptions` from its answer.
LOAD_NO_OPTIONS = os.environ.get("ECHO_ACP_LOAD_NO_OPTIONS") == "1"
# When set, `session/load` reports live options while replaying history.
LOAD_LIVE_OPTIONS = os.environ.get("ECHO_ACP_LOAD_LIVE_OPTIONS") == "1"
# How the last restored session was restored.
restored_by = None
# When set, `session/new` asks for permission before answering.
ASK_ON_OPEN = os.environ.get("ECHO_ACP_ASK_ON_OPEN") == "1"
open_question = None
# When set, `session/load` asks for permission while replaying history.
ASK_ON_LOAD = os.environ.get("ECHO_ACP_ASK_ON_LOAD") == "1"


def config_options():
    options = [
        {
            "id": "mode",
            "name": "Access",
            "category": "mode",
            "type": "select",
            "currentValue": "ask",
            "options": [{"value": "ask", "name": "Ask"}],
        },
        {
            "id": "model",
            "name": "Model",
            "category": "model",
            "type": "select",
            "currentValue": model,
            "options": [{"value": "echo", "name": "Echo"}, {"value": "deep", "name": "Deep"}],
        },
        {
            "id": "speed",
            "name": "Speed",
            "category": "speed",
            "type": "select",
            "currentValue": speed,
            "options": [
                {"value": "standard", "name": "Standard"},
                {"value": "fast", "name": "Fast"},
            ],
        },
    ]
    if model == "deep":
        options.append(
            {
                "id": "effort",
                "name": "Effort",
                "category": "thought_level",
                "type": "select",
                "currentValue": effort,
                "options": [{"value": "low", "name": "Low"}, {"value": "high", "name": "High"}],
            }
        )
    return options


def dispatch(method, params):
    global system_prompt, model, effort, speed, additional_dirs, subagents_advertised, last_session_id
    global restored_by, open_question
    if V2 and method == "initialize" and params.get("protocolVersion", 0) >= 2:
        return v2_initialize()
    if V2 and method in V2_METHODS:
        return V2_METHODS[method](params)
    if method == "session/set_title":
        if not TITLE:
            raise ValueError("unsupported ACP method: session/set_title")
        title = params["title"]
        if title.startswith("before-prompt:"):
            hold(title.removeprefix("before-prompt:"))
            update(
                params["sessionId"],
                {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "idle-before-prompt",
                    "title": "Autonomous update before prompt",
                    "kind": "execute",
                    "status": "completed",
                    "content": [
                        {"type": "content", "content": {"type": "text", "text": "from idle"}}
                    ],
                },
            )
        elif title.startswith("followed-tool:"):
            after_tool(params["sessionId"], title.removeprefix("followed-tool:"))
        return {"title": title}
    if method == "initialize":
        client_caps = params.get("clientCapabilities") or {}
        subagents_advertised = client_caps.get("subagents") is not None
        session_caps = {"additionalDirectories": {}}
        if not NO_SYSTEM_PROMPT:
            session_caps["systemPrompt"] = {}
        if not os.environ.get("ECHO_ACP_NO_FORK"):
            session_caps["fork"] = {}
        if TITLE:
            session_caps["title"] = {}
        if RESUME in ("resume", "broken-resume"):
            session_caps["resume"] = {}
        return {
            # A v1 agent answers any offered version with the one it speaks.
            "protocolVersion": 1,
            "agentInfo": {"name": "viz-echo", "version": "1", "title": "Viz Echo"},
            "agentCapabilities": {
                "loadSession": True,
                "promptCapabilities": {
                    "image": True,
                    "audio": True,
                    "embeddedContext": True,
                },
                "sessionCapabilities": session_caps,
                "mcpCapabilities": {"acp": MCP_OVER_ACP},
            },
        }
    if method == "session/fork":
        if os.environ.get("ECHO_ACP_NO_FORK"):
            raise ValueError("unsupported ACP method: session/fork")
        additional_dirs = list(params.get("additionalDirectories") or [])
        forked = f"fork-{params['sessionId']}-{uuid.uuid4().hex}"
        mcp_servers[forked] = params.get("mcpServers") or []
        return {"sessionId": forked, "configOptions": config_options()}
    loadable = str(params.get("sessionId", "")).startswith("fork-") or (
        RESUME is not None and str(params.get("sessionId", "")).startswith("echo-")
    )
    if method == "session/resume":
        if RESUME != "resume" or not loadable:
            raise ValueError("resume failed")
        session = params["sessionId"]
        mcp_servers[session] = params.get("mcpServers") or []
        cwds[session] = params.get("cwd")
        last_session_id = session
        restored_by = "resume"
        return {"configOptions": config_options()}
    if method == "session/load" and loadable:
        session = params["sessionId"]
        if ASK_ON_LOAD:
            permission_outcome(session, "load-approval", [
                {"optionId": "allow", "name": "Allow once", "kind": "allow_once"},
            ])
        # A loaded session replays its history before answering.
        update(session, {
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": "replayed history"},
        })
        if LOAD_LIVE_OPTIONS:
            # Live options reported during replay, which a missing response
            # option list must not erase.
            update(session, {
                "sessionUpdate": "config_option_update",
                "configOptions": config_options(),
            })
        additional_dirs = list(params.get("additionalDirectories") or [])
        mcp_servers[session] = params.get("mcpServers") or []
        cwds[session] = params.get("cwd")
        last_session_id = session
        restored_by = "load"
        if RESUME == "load":
            # A live report right after the answer, which must not be muted.
            after_response.append(lambda: update(session, {
                "sessionUpdate": "session_info_update",
                "title": "live after load",
            }))
        if LOAD_NO_OPTIONS:
            return {}
        return {"configOptions": config_options()}
    if method in ("session/new", "session/set_config_option"):
        if method == "session/set_config_option":
            if params["configId"] == "model":
                model = params["value"]
                effort = "high"
            elif params["configId"] == "effort":
                if model != "deep":
                    raise ValueError("effort requires deep")
                effort = params["value"]
            elif params["configId"] == "speed":
                speed = params["value"]
        response = {"configOptions": config_options()}
        if method == "session/new":
            if HOLD_OPEN and not os.path.exists(f"{HOLD_OPEN}.started"):
                hold(HOLD_OPEN)
            if ASK_ON_OPEN:
                open_question = permission_outcome(
                    "pending", "open-approval", [
                        {"optionId": "allow", "name": "Allow once", "kind": "allow_once"},
                    ],
                )[0]
            response["sessionId"] = f"echo-{uuid.uuid4().hex}"
            last_session_id = response["sessionId"]
            mcp_servers[last_session_id] = params.get("mcpServers") or []
            cwds[last_session_id] = params.get("cwd")
            additional_dirs = list(params.get("additionalDirectories") or [])
            system_prompt = "".join(
                block["text"]
                for block in (params.get("systemPrompt") or {}).get("content", [])
                if block["type"] == "text"
            )
        return response
    if method == "session/prompt":
        last_session_id = params["sessionId"]
        prompt = "".join(
            block["text"] for block in params["prompt"] if block["type"] == "text"
        )
        if PROMPT_LOG:
            with open(PROMPT_LOG, "a") as file:
                file.write(json.dumps({"session": params["sessionId"], "prompt": prompt}) + "\n")
        raw_prompt = prompt
        if raw_prompt == "/compact" or (
            raw_prompt.startswith("/compact")
            and raw_prompt[len("/compact")] in " \t\n\r\f\v"
        ):
            argument = raw_prompt[len("/compact"):].strip()
            if argument == "fail":
                update(params["sessionId"], {
                    "sessionUpdate": "compaction_update",
                    "compactionId": "compaction-fail",
                    "status": "failed",
                    "error": "compaction failed",
                })
            else:
                update(params["sessionId"], {
                    "sessionUpdate": "compaction_update",
                    "compactionId": "compaction-slash",
                    "status": "completed",
                    "summary": [{"type": "text", "text": "kept the gist"}],
                })
        # A bot's home leads each message with what it is told of the bot
        # and of the message; the command is the message itself.
        prompt = re.split(r"The message below is \[m\d+\][^\n]*\n\n", prompt)[-1]
        context_seed = ""
        if "</context>\n\n" in prompt:
            before, prompt = prompt.rsplit("</context>\n\n", 1)
            context_seed = f"{before}</context>\n\n"
        if prompt == "configured":
            prompt = f"{model}/{effort}" if model == "deep" else model
        if prompt.startswith("usage "):
            used, size = (int(value) for value in prompt.split()[1:3])
            update(params["sessionId"], {
                "sessionUpdate": "usage_update",
                "used": used,
                "size": size,
            })
        if prompt.startswith("Your context is about to be compacted"):
            gate = os.environ.get("ECHO_ACP_FLUSH_FAIL")
            if gate and os.path.exists(gate):
                raise TurnFailure(-32603, "flush failed")
            cwd = cwds[params["sessionId"]]
            with open(os.path.join(cwd, "MEMORY.md"), "a") as file:
                file.write("flushed fact\n")
            os.makedirs(os.path.join(cwd, "memory"), exist_ok=True)
            with open(os.path.join(cwd, "memory", "2026-01-01.md"), "a") as file:
                file.write("daily note\n")
            reply = mcp_call(params["sessionId"], "reply", {"text": "flush should not reply"})
            react = mcp_call(params["sessionId"], "react", {"emoji": "👍"})
            send(
                {
                    "method": "session/update",
                    "params": {
                        "sessionId": params["sessionId"],
                        "update": {
                            "sessionUpdate": "agent_message_chunk",
                            "content": {
                                "type": "text",
                                "text": f"flushed notes; reply={reply}; react={react}",
                            },
                        },
                    },
                }
            )
            return {"stopReason": "end_turn"}
        if "do isolated work" in prompt:
            with open(os.path.join(cwds[params["sessionId"]], "stray.txt"), "w") as file:
                file.write("isolated stray\n")
        if "isolated-hold " in prompt:
            hold(prompt.split("isolated-hold ", 1)[1].splitlines()[0].strip())
        if prompt == "NO_REPLY" or prompt.endswith(" NO_REPLY"):
            send(
                {
                    "method": "session/update",
                    "params": {
                        "sessionId": params["sessionId"],
                        "update": {
                            "sessionUpdate": "agent_message_chunk",
                            "content": {"type": "text", "text": "NO_REPLY"},
                        },
                    },
                }
            )
            return {"stopReason": "end_turn"}
        if prompt == "delegate":
            delegate(params["sessionId"])
        if prompt.startswith("sh "):
            prompt = shell(params["sessionId"], prompt.removeprefix("sh "))
        if prompt.startswith("mcp "):
            name, _, arguments = prompt.removeprefix("mcp ").partition(" ")
            prompt = mcp_call(params["sessionId"], name, json.loads(arguments or "{}"))
        if prompt.startswith("remember "):
            # Edits a file in the session's directory, as an agent keeping
            # notes does.
            with open(os.path.join(cwds[params["sessionId"]], "MEMORY.md"), "a") as file:
                file.write(prompt.removeprefix("remember ") + "\n")
        if prompt.startswith("You are dreaming"):
            # Tidies the bot's memory in the dream's worktree. A home that
            # was told `dream-hold <path>` holds its dream on that path
            # first, so a test can edit the bot meanwhile.
            held = re.search(r"dream-hold (\S+)", prompt)
            if held:
                hold(held.group(1))
            with open(os.path.join(cwds[params["sessionId"]], "MEMORY.md"), "a") as file:
                file.write("dreamt\n")
            prompt = "dreamt"
        if prompt.startswith("mcp-cancel-wait "):
            prompt = mcp_cancel_wait(params["sessionId"], prompt.removeprefix("mcp-cancel-wait "))
        if prompt == "binding":
            prompt = viz_binding(params["sessionId"])
        if prompt == "context":
            told = "viz tools" in system_prompt
            inherited = "VIZ_SOCKET" in os.environ
            prompt = f"thread={own_thread()} told={told} inherited={inherited}"
        if prompt == "auth-required":
            raise AuthRequired("credentials must be renewed")
        if prompt == "ask":
            prompt = ask(params["sessionId"])
        if prompt.startswith("ask-hold "):
            path = prompt.removeprefix("ask-hold ")
            prompt = ask(params["sessionId"])
            hold(path)
        if prompt.startswith("ask-busy "):
            prompt = ask(params["sessionId"], prompt.removeprefix("ask-busy "))
        if prompt.startswith("ask-flood "):
            prompt = ask_flood(params["sessionId"], int(prompt.removeprefix("ask-flood ")))
        if prompt == "ask-pages":
            prompt = ask_pages(params["sessionId"])
        if prompt == "big-form":
            prompt = big_form(params["sessionId"])
        if prompt == "form-scroll":
            prompt = form_scroll(params["sessionId"])
        if prompt == "plan-remove":
            plan_remove(params["sessionId"])
        if prompt == "subagent-demo":
            prompt = subagent_demo(params["sessionId"])
        if prompt.startswith("subagent-cancel "):
            prompt = subagent_cancel(
                params["sessionId"], prompt.removeprefix("subagent-cancel ")
            )
        if prompt == "markdown":
            update(params["sessionId"], {
                "sessionUpdate": "agent_message_chunk",
                "content": {
                    "type": "text",
                    "text": (
                        "intro\n\n```rust\n    let x = 1;\n    let y = 2;\n```\n\n"
                        "# Heading\n\n- item one\n- item two\n\nplain after"
                    ),
                },
            })
            return {"stopReason": "end_turn"}
        if prompt == "commands":
            update(params["sessionId"], {
                "sessionUpdate": "available_commands_update",
                "availableCommands": [
                    {"name": "deploy", "description": "Deploy fixture"},
                    {"name": "review", "description": "Review fixture changes"},
                ],
            })
            prompt = "commands listed"
        if prompt == "image-bad":
            update(params["sessionId"], {
                "sessionUpdate": "tool_call",
                "toolCallId": "fixture-image-bad",
                "title": "Bad image output",
                "kind": "execute",
                "status": "completed",
                "content": [{
                    "type": "content",
                    "content": {
                        "type": "text",
                        "text": "data:image/png;base64,not-valid-base64!!!",
                    },
                }],
            })
            prompt = "image emitted"
        if prompt == "notice":
            emit_notice(params["sessionId"])
        if prompt.startswith("notice-hold "):
            hold(prompt.removeprefix("notice-hold "))
            emit_notice(params["sessionId"])
        if prompt == "url-elicit":
            prompt = url_elicit(params["sessionId"])
        if prompt.startswith("url-elicit-complete "):
            prompt = url_elicit_complete(
                params["sessionId"], prompt.removeprefix("url-elicit-complete ")
            )
        if prompt.startswith("inspect-prompt"):
            prompt = inspect_prompt(params)
        if prompt == "wait-cancel":
            return wait_cancel(params["sessionId"])
        if prompt == "ask-while-cancelling":
            return ask_while_cancelling(params["sessionId"])
        if prompt == "ask-then-end":
            return ask_then_end(params["sessionId"])
        if prompt == "ask-typed":
            prompt = ask_typed(params["sessionId"])
        if prompt == "ask-empty":
            prompt = ask_empty(params["sessionId"])
        if prompt == "crash":
            update(params["sessionId"], {
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "before crash"},
            })
            print("fixture crashed on purpose", file=sys.stderr, flush=True)
            os._exit(3)
        if prompt == "restored-by":
            prompt = f"restored={restored_by}"
        if prompt == "open-question":
            prompt = f"open-question={open_question}"
        if prompt.startswith("stall "):
            gate = prompt.removeprefix("stall ").strip()
            child = subprocess.Popen(["sleep", "600"])
            prompt = f"pids {os.getpid()} {child.pid}"
            # Stop reading stdin after answering, so anything written backs up.
            def stop_reading():
                open(f"{gate}.stalled", "w").close()
                time.sleep(600)
            after_response.append(stop_reading)
        if prompt == "approve-choices":
            outcome, cancelled = permission_outcome(params["sessionId"], "fixture-choices", [
                {"optionId": "allow", "name": "Allow once", "kind": "allow_once"},
                {"optionId": "reject-always", "name": "Reject always", "kind": "reject_always"},
                {"optionId": "reject-once", "name": "Reject once", "kind": "reject_once"},
            ])
            if cancelled:
                return {"stopReason": "cancelled"}
            prompt = f"outcome={outcome}"
        if prompt == "approve-all-kinds":
            outcome, cancelled = permission_outcome(params["sessionId"], "fixture-kinds", [
                {"optionId": "allow", "name": "Allow once", "kind": "allow_once"},
                {"optionId": "allow-always", "name": "Allow always", "kind": "allow_always"},
                {"optionId": "reject-once", "name": "Reject once", "kind": "reject_once"},
                {"optionId": "reject-always", "name": "Reject always", "kind": "reject_always"},
            ])
            if cancelled:
                return {"stopReason": "cancelled"}
            prompt = f"outcome={outcome}"
        if prompt == "approve-unseen":
            outcome, cancelled = permission_outcome(
                params["sessionId"], "fixture-unseen",
                [
                    {"optionId": "allow", "name": "Allow once", "kind": "allow_once"},
                    {"optionId": "reject-once", "name": "Reject once", "kind": "reject_once"},
                ],
                tool_call={
                    "toolCallId": "fixture-unseen",
                    "title": "Run unseen",
                    "kind": "execute",
                    "rawInput": {"command": "echo unseen"},
                },
            )
            if cancelled:
                return {"stopReason": "cancelled"}
            prompt = f"outcome={outcome}"
        if prompt == "approve-linked":
            update(params["sessionId"], {
                "sessionUpdate": "tool_call",
                "toolCallId": "fixture-linked",
                "title": "Linked action",
                "kind": "execute",
                "status": "pending",
            })
            first, cancelled = permission_outcome(
                params["sessionId"], "fixture-linked",
                [
                    {"optionId": "allow", "name": "Allow once", "kind": "allow_once"},
                    {"optionId": "reject-once", "name": "Reject once", "kind": "reject_once"},
                ],
                title="Linked action",
                tool_call={
                    "toolCallId": "fixture-linked",
                    "title": "Linked action",
                    "kind": "execute",
                    "rawInput": {"command": "echo from permission"},
                },
            )
            if cancelled:
                return {"stopReason": "cancelled"}
            update(params["sessionId"], {
                "sessionUpdate": "tool_call",
                "toolCallId": "fixture-replaced",
                "title": "Linked action",
                "kind": "execute",
                "status": "pending",
                "rawInput": {"command": "echo old"},
            })
            second, cancelled = permission_outcome(
                params["sessionId"], "fixture-replaced",
                [
                    {"optionId": "allow", "name": "Allow once", "kind": "allow_once"},
                    {"optionId": "reject-once", "name": "Reject once", "kind": "reject_once"},
                ],
                title="Linked action",
                tool_call={
                    "toolCallId": "fixture-replaced",
                    "title": "Linked action",
                    "kind": "execute",
                    "rawInput": {"command": "echo new"},
                },
            )
            if cancelled:
                return {"stopReason": "cancelled"}
            prompt = f"outcome={first},{second}"
        if prompt == "approve-persistent":
            outcome, cancelled = permission_outcome(params["sessionId"], "fixture-persistent", [
                {"optionId": "allow", "name": "Allow once", "kind": "allow_once"},
                {"optionId": "reject-always", "name": "Reject always", "kind": "reject_always"},
            ])
            if cancelled:
                return {"stopReason": "cancelled"}
            prompt = f"outcome={outcome}"
        if prompt == "approve-withdraw":
            outcome, _ = permission_outcome(params["sessionId"], "fixture-withdrawn", [
                {"optionId": "allow", "name": "Allow once", "kind": "allow_once"},
            ], withdraw=True)
            prompt = f"withdrawn outcome={outcome}"
        if prompt.startswith("expire-permission "):
            outcome, _ = permission_outcome(
                params["sessionId"],
                "fixture-expiring",
                [{"optionId": "allow", "name": "Allow once", "kind": "allow_once"}],
                withdraw_gate=prompt.removeprefix("expire-permission ").strip(),
            )
            prompt = f"expired outcome={outcome}"
        if prompt == "mixed":
            mixed(params["sessionId"])
            return {"stopReason": "end_turn"}
        if prompt.startswith("tokens "):
            values = [int(value) for value in prompt.split()[1:]]
            used_in, used_out = values[0], values[1]
            usage = {
                "totalTokens": used_in + used_out,
                "inputTokens": used_in,
                "outputTokens": used_out,
            }
            if len(values) > 2:
                usage["cachedReadTokens"] = values[2]
            return {"stopReason": "end_turn", "usage": usage}
        if prompt.startswith("flood "):
            count, done = prompt.removeprefix("flood ").split(" ", 1)
            flood(params["sessionId"], int(count), done)
            return {"stopReason": "end_turn"}
        if prompt == "spawn-child":
            child = subprocess.Popen(["sleep", "600"])
            prompt = f"pids {os.getpid()} {child.pid}"
        if prompt == "session-id":
            prompt = f"session={params['sessionId']}"
        if prompt == "approve":
            prompt = request_approval(params["sessionId"])
        if prompt == "tool":
            run_tools(params["sessionId"])
        if prompt == "search-update":
            update(params["sessionId"], {
                "sessionUpdate": "tool_call",
                "toolCallId": "search-update",
                "title": "oldterm command",
                "kind": "execute",
                "status": "in_progress",
                "rawInput": {"command": "oldterm command"},
            })
            update(params["sessionId"], {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "search-update",
                "title": "newterm command",
                "kind": "execute",
                "status": "completed",
                "rawInput": {"command": "newterm command"},
            })
        if prompt == "tool-kinds":
            tool_kinds(params["sessionId"])
        if prompt == "native-diff":
            native_diff(params["sessionId"])
        if prompt.startswith("big-tool "):
            big_tool(params["sessionId"], prompt.removeprefix("big-tool "))
        if prompt.startswith("big-diff "):
            big_diff(params["sessionId"], prompt.removeprefix("big-diff "))
            return {"stopReason": "end_turn"}
        if prompt == "meta-tool":
            meta_tool(params["sessionId"])
        if prompt.startswith("journal "):
            journal(params["sessionId"], prompt.removeprefix("journal "))
        if prompt.startswith("entries "):
            fields = prompt.removeprefix("entries ").split()
            count = int(fields[0])
            size = int(fields[1]) if len(fields) > 1 else 1
            for step in range(count):
                update(params["sessionId"], {
                    "sessionUpdate": "tool_call",
                    "toolCallId": f"entry-{step}",
                    "title": f"entry {step}",
                    "kind": "execute",
                    "status": "completed",
                    "content": [{
                        "type": "content",
                        "content": {"type": "text", "text": "x" * size},
                    }],
                })
                time.sleep(0.01)
        if prompt.startswith("churn "):
            fields = prompt.removeprefix("churn ").split()
            count = int(fields[0])
            size = int(fields[1]) if len(fields) > 1 else 1
            for step in range(count):
                update(params["sessionId"], {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": f"{step}:" + "x" * size},
                })
        if prompt.startswith("partial-prose "):
            gate = prompt.removeprefix("partial-prose ")
            for step, piece in enumerate(("before ", "the crash")):
                update(params["sessionId"], {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": piece},
                })
                hold(f"{gate}-{step}")
        if prompt == "compact":
            update(params["sessionId"], {
                "sessionUpdate": "compaction_update",
                "compactionId": "compaction-1",
                "status": "completed",
                "summary": [{"type": "text", "text": "kept the gist"}],
            })
        if prompt.startswith("stream-compact "):
            stream_compact(params["sessionId"], prompt.removeprefix("stream-compact "))
        if prompt.startswith("interleave-reply "):
            interleave_reply(params["sessionId"], prompt.removeprefix("interleave-reply "))
        if prompt == "compact-empty":
            update(params["sessionId"], {
                "sessionUpdate": "compaction_update",
                "compactionId": "compaction-empty",
                "status": "completed",
                "summary": [],
            })
        if prompt == "compact-large":
            update(params["sessionId"], {
                "sessionUpdate": "compaction_update",
                "compactionId": "compaction-large",
                "status": "completed",
                "summary": [{"type": "text", "text": "x" * 70000}],
            })
        if prompt.startswith("paced "):
            paced(params["sessionId"], prompt.removeprefix("paced "))
        if prompt.startswith("overlap "):
            overlap(params["sessionId"], prompt.removeprefix("overlap "))
        if prompt.startswith("seed-tool "):
            seed_tool(params["sessionId"], int(prompt.removeprefix("seed-tool ")))
        if prompt.startswith("append-tool "):
            append_tool(params["sessionId"], prompt.removeprefix("append-tool "))
        if prompt == "background":
            background(params["sessionId"])
        if prompt.startswith("stubborn "):
            stubborn_response(prompt.removeprefix("stubborn "))
        if prompt.startswith("hold "):
            hold(prompt.removeprefix("hold "))
        if prompt == "rate-limit-reject":
            claude_rate_limit(prompt)
        elif prompt == "rate-limit-tool":
            claude_rate_limit(prompt, params["sessionId"], with_tool=True)
        elif prompt == "codex-reject":
            codex_failure(prompt, "serverOverloaded")
        elif prompt == "codex-tool":
            codex_failure(
                prompt, "rateLimitExceeded", params["sessionId"], with_tool=True
            )
        if prompt.startswith("slow "):
            slow_response(prompt.removeprefix("slow "))
        if prompt == "refuse":
            update(params["sessionId"], {
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "I can't help with that."},
            })
            return {"stopReason": "refusal"}
        send(
            {
                "method": "session/update",
                "params": {
                    "sessionId": params["sessionId"],
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": f"echo: {context_seed}{prompt}"},
                    },
                },
            }
        )
        return {"stopReason": "end_turn"}
    raise ValueError(f"unsupported ACP method: {method}")


def prompt_attempt(prompt):
    try:
        with open(ATTEMPTS) as file:
            attempts = json.load(file)
    except FileNotFoundError:
        attempts = {}
    attempt = attempts.get(prompt, 0) + 1
    attempts[prompt] = attempt
    with open(ATTEMPTS, "w") as file:
        json.dump(attempts, file)
    return attempt


def claude_rate_limit(prompt, session_id=None, with_tool=False):
    """Raise claude-agent-acp's rate-limit error with a near-future reset.

    The invocation count in ATTEMPTS is the smoke test's no-resend evidence.
    """
    prompt_attempt(prompt)
    if with_tool:
        failure_tool(session_id)
    raise TurnFailure(
        -32603,
        "Internal error: turn failed: 429 rate limit",
        {
            "errorKind": "rate_limit",
            "rateLimit": {"resetsAt": int(time.time()) + 3_600},
        },
    )


def codex_failure(prompt, info, session_id=None, with_tool=False):
    """Raise codex-acp's structured failure after the harness gave up."""
    prompt_attempt(prompt)
    if with_tool:
        failure_tool(session_id)
    raise TurnFailure(
        -32603,
        f"turn failed: {info}",
        {
            "message": f"provider said {info}",
            "codexErrorInfo": info,
        },
    )


def failure_tool(session_id):
    """A completed tool call before a failure: the prompt may have done work."""
    update(
        session_id,
        {
            "sessionUpdate": "tool_call",
            "toolCallId": "failure-tool",
            "title": "failure probe",
            "kind": "execute",
            "status": "completed",
        },
    )


def shell(session_id, command):
    """Runs `command` as an agent's shell tool does: in the session's
    directory with the harness's environment, never reading the ACP pipe.
    Reports the exit code and output."""
    done = subprocess.run(
        command,
        shell=True,
        cwd=cwds.get(session_id),
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
    )
    return f"exit={done.returncode}\n{done.stdout}{done.stderr}"


def own_thread():
    """The thread the system prompt says the agent runs as."""
    found = re.search(r"as thread (thr_[0-9A-Za-z_-]+)", system_prompt)
    return found.group(1) if found else None


def viz_server(session_id):
    """The session's `viz` MCP server, or why the harness cannot reach it."""
    server = next(
        (server for server in mcp_servers.get(session_id, []) if server.get("name") == "viz"),
        None,
    )
    if server is None:
        return None, "error: no viz tools"
    if MCP_OVER_ACP != (server.get("type") == "acp"):
        return None, f"error: viz tools over {server.get('type')}"
    return server, None


def viz_binding(session_id):
    """The binding the session's stdio `viz` MCP server was declared with."""
    server, refused = viz_server(session_id)
    if refused:
        return refused
    env = {variable["name"]: variable["value"] for variable in server.get("env", [])}
    return env.get("VIZ_BINDING", "error: no binding")


def tool_text(reply):
    """A `tools/call` reply as the agent reads it, led by `error: ` when it
    failed."""
    if "error" in reply:
        return f"error: {reply['error']['message']}"
    text = "".join(block["text"] for block in reply["result"]["content"])
    return f"error: {text}" if reply["result"].get("isError") else text


def mcp_call(session_id, name, arguments):
    """Calls viz tool `name` as a harness does: reaches the session's `viz` MCP
    server, initializes it, and calls the tool. Returns the tool's text, led
    by `error: ` when it failed."""
    server, refused = viz_server(session_id)
    if refused:
        return refused
    with mcp_connect(server) as tools:
        if name == "tools":
            listed = tools.request("tools/list", {})["result"]["tools"]
            return " ".join(sorted(tool["name"] for tool in listed))
        return tool_text(tools.request("tools/call", {"name": name, "arguments": arguments}))


def mcp_cancel_wait(session_id, child):
    """Waits through the session's viz tools on subagent `child`, which keeps
    running, and cancels the wait; then lists subagents on the same
    connection. Reports how the wait ended and the listing's text."""
    server, refused = viz_server(session_id)
    if refused:
        return refused
    with mcp_connect(server) as tools:
        waiting = tools.send("tools/call", {
            "name": "agent_wait",
            "arguments": {"thread": child, "timeout_ms": 120000},
        })
        # Let the handler start before cancelling, so cancellation reaches a
        # running tool rather than an unstarted one.
        time.sleep(0.1)
        tools.cancel(waiting)
        # Over ACP the cancelled request is answered; over stdio it is not,
        # so the next reply on the connection must be the listing's.
        if MCP_OVER_ACP:
            ended = tools.reply(waiting)
            wait = f"error {ended['error']['code']}" if "error" in ended else "answered"
        else:
            wait = "unanswered"
        listed = tools.request("tools/call", {"name": "agent_list", "arguments": {}})
    return f"wait={wait} list={tool_text(listed)}"


class mcp_connect:
    """An initialized MCP session with `server`, over ACP or as a stdio
    subprocess as the harness reaches it."""

    def __init__(self, server):
        self.transport = mcp_over_acp(server) if MCP_OVER_ACP else mcp_subprocess(server)

    def __enter__(self):
        self.transport.request("initialize", {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "viz-echo", "version": "1"},
        })
        self.transport.notify("notifications/initialized", None)
        return self.transport

    def __exit__(self, *_):
        self.transport.close()


class mcp_subprocess:
    """An MCP session with `server` run as a stdio subprocess."""

    def __init__(self, server):
        env = dict(os.environ)
        env.update({variable["name"]: variable["value"] for variable in server.get("env", [])})
        self.process = subprocess.Popen(
            [server["command"], *server.get("args", [])],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            env=env,
            text=True,
        )
        self.next_id = 0

    def close(self):
        self.process.stdin.close()
        self.process.wait()

    def write(self, message):
        self.process.stdin.write(json.dumps({"jsonrpc": "2.0", **message}) + "\n")
        self.process.stdin.flush()

    def notify(self, method, params):
        message = {"method": method}
        if params is not None:
            message["params"] = params
        self.write(message)

    def send(self, method, params):
        """Sends request `method` and returns its id."""
        self.next_id += 1
        self.write({"id": self.next_id, "method": method, "params": params})
        return self.next_id

    def reply(self, id):
        """The next message from the server, which must answer `id`."""
        reply = json.loads(self.process.stdout.readline())
        if reply.get("id") != id:
            raise ValueError(f"expected the reply to {id}, got {reply}")
        return reply

    def request(self, method, params):
        return self.reply(self.send(method, params))

    def cancel(self, id):
        self.notify("notifications/cancelled", {"requestId": id})


class mcp_over_acp:
    """An MCP session with `server` over this ACP connection: each MCP
    message is an `mcp/message` request to the client."""

    next_id = 0

    def __init__(self, server):
        self.server = server["serverId"]

    def close(self):
        pass

    def send(self, method, params):
        """Sends `method` and returns the id of its `mcp/message`."""
        mcp_over_acp.next_id += 1
        id = f"mcp-{mcp_over_acp.next_id}"
        body = {"serverId": self.server, "requestId": id, "method": method}
        if params is not None:
            body["params"] = params
        send({"id": id, "method": "mcp/message", "params": body})
        return id

    def notify(self, method, params):
        self.reply(self.send(method, params))

    def reply(self, id):
        while True:
            reply = json.loads(next(sys.stdin))
            if reply.get("id") == id:
                break
        if "error" in reply:
            return {"error": reply["error"]}
        return reply["result"]

    def request(self, method, params):
        return self.reply(self.send(method, params))

    def cancel(self, id):
        send({"method": "$/cancel_request", "params": {"requestId": id}})


def delegate(session_id):
    """Delegates the same task twice through the session's viz tools; the
    shared key makes the second call return the first task."""
    for _ in range(2):
        mcp_call(session_id, "agent_spawn", {
            "text": "fixture child",
            "title": "Fixture child",
            "request_id": "668ebb2f-66a4-4b1a-9aeb-98687394bde8",
        })


def update(session_id, body):
    send({"method": "session/update", "params": {"sessionId": session_id, "update": body}})


def run_tools(session_id):
    """Reports one tool call that succeeds and one that fails."""
    for call, command, status, output in (
        ("fixture-ok", "echo hi", "completed", "hi"),
        ("fixture-fail", "false", "failed", "exit status 1"),
    ):
        update(
            session_id,
            {
                "sessionUpdate": "tool_call",
                "toolCallId": call,
                "title": command,
                "kind": "execute",
                "status": "pending",
                "rawInput": {"command": command},
            },
        )
        update(
            session_id,
            {
                "sessionUpdate": "tool_call_update",
                "toolCallId": call,
                "status": status,
                "content": [
                    {"type": "content", "content": {"type": "text", "text": output}}
                ],
            },
        )


def tool_kinds(session_id):
    """Reports tool calls in the shapes the configured harnesses send: dsh
    puts the tool name in `title` with kind `other` and parsed arguments in
    rawInput; pi omits rawInput on bash; Antigravity uses CommandLine/Path;
    Claude and omp report a few kinds misleadingly."""
    calls = [
        ("dsh-bash", {
            "title": "bash", "kind": "other",
            "rawInput": {"description": "Echo", "command": "echo dsh"},
        }, "dsh"),
        ("dsh-edit", {
            "title": "edit", "kind": "other",
            "rawInput": {
                "file_path": "src/lib.rs",
                "old_string": "let old = 1;",
                "new_string": "let new = 2;",
            },
        }, "updated"),
        ("dsh-write", {
            "title": "write", "kind": "other",
            "rawInput": {"file_path": "notes.txt", "content": "hello\n"},
        }, "wrote"),
        ("dsh-read", {
            "title": "read", "kind": "other",
            "rawInput": {"file_path": "src/lib.rs", "offset": 1, "limit": 20},
        }, "1: ..."),
        ("dsh-grep", {
            "title": "grep", "kind": "other",
            "rawInput": {"pattern": "TODO", "path": "src"},
        }, "src/main.rs:1: TODO"),
        ("dsh-search", {
            "title": "web_search", "kind": "other",
            "rawInput": {"queries": ["acp tool calls"]},
        }, "results"),
        ("dsh-fetch", {
            "title": "web_fetch", "kind": "other",
            "rawInput": {"url": "https://example.com"},
        }, "page"),
        ("dsh-todo", {
            "title": "todo_write", "kind": "other",
            "rawInput": {"todos": [{"content": "plan", "status": "in_progress"}]},
        }, "ok"),
        ("dsh-view", {
            "title": "str_replace_editor", "kind": "other",
            "rawInput": {"command": "view", "path": "README.md"},
        }, "readme"),
        ("dsh-replace", {
            "title": "str_replace_editor", "kind": "other",
            "rawInput": {
                "command": "str_replace",
                "path": "README.md",
                "old_str": "before",
                "new_str": "after",
            },
        }, "replaced"),
        ("dsh-create", {
            "title": "str_replace_editor", "kind": "other",
            "rawInput": {
                "command": "create",
                "path": "NEW.md",
                "file_text": "fresh",
            },
        }, "created"),
        ("pi-bash", {
            "title": "echo from pi", "kind": "execute",
            "content": [{"type": "terminal", "terminalId": "pi-bash"}],
        }, "from pi"),
        ("claude-bash", {
            "title": "bash", "name": "bash", "kind": "other",
            "rawInput": {"command": "ls"},
        }, "error"),
        ("claude-search", {
            "title": 'Search "rust"', "name": "WebSearch", "kind": "fetch",
            "rawInput": {"query": "rust", "mode": "standard"},
        }, "results"),
        ("claude-write", {
            "title": "Write out.txt", "name": "Write", "kind": "edit",
            "rawInput": {"file_path": "out.txt", "content": "written"},
        }, "wrote"),
        ("agy-command", {
            "title": "echo from agy", "name": "run_command", "kind": "execute",
            "rawInput": {
                "CommandLine": "echo from agy",
                "WaitMsBeforeAsync": 5000,
                "toolSummary": "Echo",
            },
        }, "from agy"),
        ("agy-read", {
            "title": "File README.md", "name": "read_file", "kind": "read",
            "rawInput": {"Path": "README.md", "StartLine": 1, "EndLine": 10},
        }, "readme"),
        ("agy-steps", {
            "title": "Run update_steps", "name": "update_steps", "kind": "other",
            "rawInput": {"steps": [{"status": "in_progress", "title": "step"}]},
        }, "ok"),
        ("omp-todo", {
            "title": "todo: list", "name": "todo", "kind": "think",
            "rawInput": {"op": "list"},
        }, "ok"),
        ("omp-search", {
            "title": "web_search: rust", "name": "web_search", "kind": "fetch",
            "rawInput": {"query": "rust"},
        }, "results"),
        ("concrete-fetch", {
            "title": "lookup", "kind": "fetch",
            "rawInput": {"query": "rust"},
        }, "page"),
        ("concrete-delete", {
            "title": "Delete file", "kind": "delete",
            "rawInput": {"path": "x.txt", "content": "old"},
        }, "ok"),
        ("concrete-move", {
            "title": "Move file", "name": "write", "kind": "move",
            "rawInput": {"file_path": "old.txt", "content": "contents"},
        }, "ok"),
        ("descriptive-execute", {
            "title": "Run project tests", "kind": "execute",
        }, "done"),
        ("terminal-description", {
            "title": "Run project checks", "kind": "execute",
            "content": [{"type": "terminal", "terminalId": "terminal-description"}],
        }, "done"),
        ("unknown-command", {
            "title": "run", "kind": "other",
            "rawInput": {"cmd": "echo via cmd"},
        }, "cmd"),
        ("unknown-edit", {
            "title": "mutate", "kind": "other",
            "rawInput": {
                "file_path": "x.rs",
                "old_string": "a",
                "new_string": "b",
            },
        }, "ok"),
    ]
    for call_id, fields, output in calls:
        update(session_id, {
            "sessionUpdate": "tool_call",
            "toolCallId": call_id,
            "status": "in_progress",
            **fields,
        })
        update(session_id, {
            "sessionUpdate": "tool_call_update",
            "toolCallId": call_id,
            "status": "completed",
            "content": [
                {"type": "content", "content": {"type": "text", "text": output}}
            ],
        })


def native_diff(session_id):
    """Reports an edit whose ACP diff differs from its rawInput text."""
    update(session_id, {
        "sessionUpdate": "tool_call",
        "toolCallId": "native-diff",
        "title": "edit",
        "kind": "other",
        "status": "in_progress",
        "rawInput": {
            "file_path": "n.rs",
            "old_string": "stale old",
            "new_string": "stale new",
        },
        "content": [{
            "type": "diff",
            "path": "n.rs",
            "oldText": "native old",
            "newText": "native new",
        }],
    })
    update(session_id, {
        "sessionUpdate": "tool_call_update",
        "toolCallId": "native-diff",
        "status": "completed",
    })


def big_tool(session_id, release):
    """Reports a tool whose title, input and output all exceed the control-plane
    entry budget, then waits for the test to release the turn."""
    update(session_id, {
        "sessionUpdate": "tool_call",
        "toolCallId": "big-tool",
        "title": "T" * (2 * 1024 * 1024),
        "kind": "execute",
        "status": "in_progress",
        "locations": [{"path": "src/main.rs"}],
        "rawInput": {"query": "Q" * (1024 * 1024)},
        "content": [
            {"type": "content", "content": {"type": "text", "text": "C" * (1024 * 1024)}}
        ],
    })
    hold(release)
    update(session_id, {
        "sessionUpdate": "tool_call_update",
        "toolCallId": "big-tool",
        "status": "completed",
    })


def big_diff(session_id, release):
    """Reports a huge diff, then a status-only update, then a small raw output."""
    update(session_id, {
        "sessionUpdate": "tool_call",
        "toolCallId": "big-diff",
        "title": "Edit big",
        "kind": "edit",
        "status": "in_progress",
        "content": [{
            "type": "diff",
            "path": "big.txt",
            "oldText": "A" * (1024 * 1024),
            "newText": "B" * (1024 * 1024),
        }],
    })
    hold(release)
    update(session_id, {
        "sessionUpdate": "tool_call_update",
        "toolCallId": "big-diff",
        "status": "completed",
    })
    hold(f"{release}.raw")
    update(session_id, {
        "sessionUpdate": "tool_call_update",
        "toolCallId": "big-diff",
        "rawOutput": "small output",
    })


def meta_tool(session_id):
    """Reports a legal tool whose opaque `_meta` exceeds the entry budget.

    The projection must keep it a tool and lets the viewer hydrate the full
    payload, rather than flattening it to an unhydratable text segment."""
    update(session_id, {
        "sessionUpdate": "tool_call",
        "toolCallId": "meta-tool",
        "title": "Metadata tool",
        "kind": "execute",
        "status": "completed",
        "_meta": {"blob": "M" * 300_000},
    })


def journal(session_id, release):
    """Commits a tool, waits for the subscriber to disconnect, then revises
    that tool and produces enough committed output to span several pages."""
    update(session_id, {
        "sessionUpdate": "tool_call", "toolCallId": "journal-original",
        "title": "before disconnect", "kind": "execute", "status": "completed",
    })
    hold(release)
    update(session_id, {
        "sessionUpdate": "tool_call_update", "toolCallId": "journal-original",
        "title": "after disconnect", "status": "completed",
    })
    for i in range(240):
        update(session_id, {
            "sessionUpdate": "tool_call", "toolCallId": f"journal-{i}",
            "title": f"entry {i}", "kind": "execute", "status": "completed",
            "content": [{"type": "content", "content": {"type": "text", "text": "x" * 12_000}}],
        })


def paced(session_id, gate, steps=6):
    """Reports one tool call per step, revising the one before it, and waits
    for `<gate>.<step>` before each step after the first, so a test that opens
    each gate as it receives a batch sees one batch per step."""
    for step in range(steps):
        if step:
            hold(f"{gate}.{step}")
            update(session_id, {
                "sessionUpdate": "tool_call_update", "toolCallId": f"paced-{step - 1}",
                "title": f"step {step - 1} revised", "status": "completed",
            })
        update(session_id, {
            "sessionUpdate": "tool_call", "toolCallId": f"paced-{step}",
            "title": f"step {step}", "kind": "execute", "status": "in_progress",
        })


def overlap(session_id, gate):
    """Starts two overlapping long tools with intervening prose, gated so a
    watcher commits each step before the next begins."""
    update(session_id, {
        "sessionUpdate": "tool_call",
        "toolCallId": "overlap-a",
        "title": "first long tool",
        "kind": "execute",
        "status": "in_progress",
    })
    hold(f"{gate}.0")
    update(session_id, {
        "sessionUpdate": "agent_message_chunk",
        "content": {"type": "text", "text": "between tools"},
    })
    hold(f"{gate}.1")
    update(session_id, {
        "sessionUpdate": "tool_call",
        "toolCallId": "overlap-b",
        "title": "second long tool",
        "kind": "execute",
        "status": "in_progress",
    })
    hold(f"{gate}.2")
    update(session_id, {
        "sessionUpdate": "tool_call_update",
        "toolCallId": "overlap-a",
        "title": "first long tool done",
        "status": "completed",
    })
    hold(f"{gate}.3")
    update(session_id, {
        "sessionUpdate": "tool_call_update",
        "toolCallId": "overlap-b",
        "title": "second long tool done",
        "status": "completed",
    })


def seed_tool(session_id, size):
    """Commits a completed tool carrying `size` bytes of output."""
    update(session_id, {
        "sessionUpdate": "tool_call_update",
        "toolCallId": "append-tool",
        "title": "append tool",
        "kind": "execute",
        "status": "completed",
        "content": [
            {"type": "content", "content": {"type": "text", "text": "A" * size}}
        ],
    })


def append_tool(session_id, gate):
    """Appends one streamed content chunk to a tool from an earlier turn."""
    update(session_id, {
        "sessionUpdate": "tool_call_content_chunk",
        "toolCallId": "append-tool",
        "content": {"type": "content", "content": {"type": "text", "text": "B"}},
    })
    hold(gate)


def call(method, params, request_id):
    """Sends a request to viz and returns its result. The fixture reads
    stdin in order, so nothing else may be in flight."""
    send({"id": request_id, "method": method, "params": params})
    reply = json.loads(next(sys.stdin))
    if reply.get("id") != request_id:
        raise ValueError(f"expected the response to {method}")
    return reply["result"]


def background(session_id):
    """Runs a command in a viz terminal during the turn, then reports it as a
    tool call after the turn ended, the way a background task finishes."""
    terminal = call(
        "terminal/create",
        {"sessionId": session_id, "command": "echo", "args": ["from-terminal"]},
        "fixture-terminal",
    )["terminalId"]
    call(
        "terminal/wait_for_exit",
        {"sessionId": session_id, "terminalId": terminal},
        "fixture-terminal-exit",
    )
    after_response.append(
        lambda: update(
            session_id,
            {
                "sessionUpdate": "tool_call",
                "toolCallId": "fixture-background",
                "title": "echo from-terminal",
                "kind": "execute",
                "status": "completed",
                "content": [{"type": "terminal", "terminalId": terminal}],
            },
        )
    )


def hold(path):
    """Blocks like a long command that ignores cancellation: writes
    `<path>.started`, then waits until the test creates `path`."""
    open(f"{path}.started", "w").close()
    while not os.path.exists(path):
        time.sleep(0.01)


def interleave_reply(session_id, gate):
    """Streams a thought, waits until the test sees it live, commits an
    independent bot reply through the MCP tool, then waits again before
    finishing the turn."""
    update(session_id, {
        "sessionUpdate": "agent_thought_chunk",
        "content": {"type": "text", "text": "pending interleaved thought"},
    })
    hold(f"{gate}-thought")
    reply = mcp_call(session_id, "reply", {"text": "independent reply"})
    if reply.startswith("error: "):
        raise ValueError(reply)
    hold(f"{gate}-reply")


def stream_compact(session_id, gate):
    """Streams a thought before an in-progress compaction, holds until the
    test releases it, then completes the same compaction."""
    update(session_id, {
        "sessionUpdate": "agent_thought_chunk",
        "content": {"type": "text", "text": "thinking before compaction"},
    })
    update(session_id, {
        "sessionUpdate": "compaction_update",
        "compactionId": "stream-compaction",
        "status": "in_progress",
    })
    hold(gate)
    update(session_id, {
        "sessionUpdate": "compaction_update",
        "compactionId": "stream-compaction",
        "status": "completed",
        "summary": [{"type": "text", "text": "streamed gist"}],
    })


def hold_before_accept(path):
    """Blocks before accepting a prompt, exiting if the client disconnects."""
    open(f"{path}.started", "w").close()
    while not os.path.exists(path):
        ready, _, _ = select.select([sys.stdin], [], [], 0.01)
        if ready and not sys.stdin.readline():
            raise SystemExit(0)


def after_tool(session_id, release):
    """Reports an open tool after the response, holds until released, then
    completes it."""
    def emit():
        update(session_id, {
            "sessionUpdate": "tool_call",
            "toolCallId": "background-tool",
            "title": "background work",
            "kind": "execute",
            "status": "in_progress",
        })
        hold(release)
        update(session_id, {
            "sessionUpdate": "tool_call_update",
            "toolCallId": "background-tool",
            "status": "completed",
            "content": [
                {"type": "content", "content": {"type": "text", "text": "finished"}}
            ],
        })
    after_response.append(emit)


def stubborn_response(path):
    """Ignores cancellation forever, counting session/cancel notifications
    until the client closes its input."""
    open(f"{path}.started", "w").close()
    cancels = 0
    while True:
        ready, _, _ = select.select([sys.stdin], [], [], 0.02)
        if not ready:
            continue
        line = sys.stdin.readline()
        if not line:
            raise SystemExit(0)
        try:
            message = json.loads(line)
        except json.JSONDecodeError:
            continue
        if message.get("method") == "session/cancel":
            cancels += 1
            with open(f"{path}.cancels", "a") as file:
                file.write(f"{cancels}\n")


def slow_response(path):
    """Delays its response for 1.6 seconds after the first session/cancel
    while counting notifications.

    A real harness may be mid-command and not process the notification at
    once. Writing `<path>.started` lets the test stop after the prompt reached
    the harness, and counting cancellations proves they were re-delivered
    while the response was outstanding.
    """
    open(f"{path}.started", "w").close()
    deadline = None
    cancels = 0
    while deadline is None or time.monotonic() < deadline:
        ready, _, _ = select.select([sys.stdin], [], [], 0.02)
        if not ready:
            continue
        line = sys.stdin.readline()
        if not line:
            break
        try:
            message = json.loads(line)
        except json.JSONDecodeError:
            continue
        if message.get("method") == "session/cancel":
            cancels += 1
            with open(f"{path}.cancels", "a") as file:
                file.write(f"{cancels}\n")
            if deadline is None:
                deadline = time.monotonic() + 1.6


def wait_cancel(session_id):
    """Streams one chunk, then waits for `session/cancel` and reports the
    turn cancelled, as a harness stopping mid-turn does."""
    update(session_id, {
        "sessionUpdate": "agent_message_chunk",
        "content": {"type": "text", "text": "waiting"},
    })
    for line in sys.stdin:
        if json.loads(line).get("method") == "session/cancel":
            break
    return {"stopReason": "cancelled"}


def ask_while_cancelling(session_id):
    """Waits for `session/cancel`, then asks a permission question anyway."""
    update(session_id, {
        "sessionUpdate": "agent_message_chunk",
        "content": {"type": "text", "text": "waiting"},
    })
    for line in sys.stdin:
        try:
            message = json.loads(line)
        except json.JSONDecodeError:
            continue
        if message.get("method") == "session/cancel":
            break
    outcome, _ = permission_outcome(session_id, "late-question", [
        {"optionId": "allow", "name": "Allow once", "kind": "allow_once"},
    ])
    update(session_id, {
        "sessionUpdate": "agent_message_chunk",
        "content": {"type": "text", "text": f"late={outcome}"},
    })
    return {"stopReason": "cancelled"}


def ask_then_end(session_id):
    """Asks permission and answers the prompt without waiting for a reply."""
    send({
        "id": "fixture-unanswered",
        "method": "session/request_permission",
        "params": {
            "sessionId": session_id,
            "toolCall": {"toolCallId": "fixture-unanswered", "title": "Fixture action"},
            "options": [
                {"optionId": "allow", "name": "Allow once", "kind": "allow_once"},
            ],
        },
    })
    update(session_id, {
        "sessionUpdate": "agent_message_chunk",
        "content": {"type": "text", "text": "ended with a question"},
    })
    return {"stopReason": "end_turn"}


def ask_typed(session_id):
    """Asks a form with number, array, and string fields and reports the answer."""
    send({
        "id": "fixture-typed",
        "method": "elicitation/create",
        "params": {
            "mode": "form",
            "sessionId": session_id,
            "message": "Typed values?",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "ratio": {"type": "number", "title": "Ratio"},
                    "tags": {
                        "type": "array",
                        "title": "Tags",
                        "items": {"type": "string", "enum": ["alpha", "beta"]},
                    },
                    "note": {"type": "string", "title": "Note"},
                },
                "required": ["ratio", "tags", "note"],
            },
        },
    })
    reply = json.loads(next(sys.stdin))
    result = reply.get("result", {})
    if result.get("action") != "accept":
        return f"typed declined {result.get('action')}"
    content = result["content"]
    return (
        f"typed ratio={content['ratio']} tags={','.join(content['tags'])} "
        f"note={content['note']}"
    )


def ask_empty(session_id):
    """Asks an empty form and reports whether the client accepted it empty."""
    send({
        "id": "fixture-empty",
        "method": "elicitation/create",
        "params": {
            "mode": "form",
            "sessionId": session_id,
            "message": "Anything else?",
            "requestedSchema": {"type": "object", "properties": {}},
        },
    })
    reply = json.loads(next(sys.stdin))
    result = reply.get("result", {})
    return f"empty {result.get('action')}"


def ask(session_id, busy_until=None):
    """Asks the client a one-field question and echoes the answer."""
    send(
        {
            "id": "fixture-question",
            "method": "elicitation/create",
            "params": {
                "mode": "form",
                "sessionId": session_id,
                "message": "Which color?",
                "requestedSchema": {
                    "type": "object",
                    "properties": {"color": {"type": "string", "title": "Color"}},
                    "required": ["color"],
                },
            },
        }
    )
    # Leave the question open while the harness works without reading stdin.
    while busy_until is not None and not os.path.exists(busy_until):
        time.sleep(0.01)
    reply = json.loads(next(sys.stdin))
    result = reply.get("result", {})
    if result.get("action") != "accept":
        return f"declined {result.get('action')}"
    return f"color {result['content']['color']}"


def ask_flood(session_id, count):
    """Asks `count` one-field questions, each after a burst of message chunks,
    leaving them all open while it streams, then echoes the answers in
    order."""
    for question in range(count):
        for step in range(20):
            update(session_id, {
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": f"{question}.{step} "},
            })
            time.sleep(0.002)
        send(
            {
                "id": f"fixture-flood-{question}",
                "method": "elicitation/create",
                "params": {
                    "mode": "form",
                    "sessionId": session_id,
                    "message": f"Question {question}?",
                    "requestedSchema": {
                        "type": "object",
                        "properties": {"color": {"type": "string", "title": "Color"}},
                        "required": ["color"],
                    },
                },
            }
        )
    answers = {}
    for _ in range(count):
        reply = json.loads(next(sys.stdin))
        answers[reply.get("id")] = reply.get("result", {}).get("action")
    return " ".join(answers[f"fixture-flood-{question}"] for question in range(count))


def ask_pages(session_id):
    """Asks enough medium forms to overflow one bounded thread-state page."""
    forms = 24
    for question in range(forms):
        send(
            {
                "id": f"fixture-pages-{question}",
                "method": "elicitation/create",
                "params": {
                    "mode": "form",
                    "sessionId": session_id,
                    "message": f"Page question {question}?",
                    "requestedSchema": {
                        "type": "object",
                        "properties": {
                            "color": {
                                "type": "string",
                                "title": "Color",
                                "description": "x" * 40_000,
                            }
                        },
                        "required": ["color"],
                    },
                },
            }
        )
    answers = {}
    for _ in range(forms):
        reply = json.loads(next(sys.stdin))
        answers[reply.get("id")] = reply.get("result", {}).get("action")
    return " ".join(
        str(answers.get(f"fixture-pages-{question}")) for question in range(forms)
    )


def form_scroll(session_id):
    """Asks a form with enough explanatory text to scroll above the first field."""
    lines = [f"intro line {index}" for index in range(24)]
    send({
        "id": "fixture-form-scroll",
        "method": "elicitation/create",
        "params": {
            "mode": "form",
            "sessionId": session_id,
            "message": "\n".join(lines),
            "requestedSchema": {
                "type": "object",
                "properties": {"answer": {"type": "string", "title": "Answer"}},
                "required": ["answer"],
            },
        },
    })
    reply = json.loads(next(sys.stdin))
    result = reply.get("result", {})
    return f"form-scroll {result.get('action')}"


def big_form(session_id):
    """Asks a form whose schema is larger than a thread-state page."""
    send(
        {
            "id": "fixture-big-form",
            "method": "elicitation/create",
            "params": {
                "mode": "form",
                "sessionId": session_id,
                "message": "A large form",
                "requestedSchema": {
                    "type": "object",
                    "properties": {
                        "answer": {
                            "type": "string",
                            "title": "Answer",
                            "description": "x" * 3_000_000,
                        }
                    },
                    "required": ["answer"],
                },
            },
        }
    )
    reply = json.loads(next(sys.stdin))
    result = reply.get("result", {})
    if result.get("action") != "accept":
        return f"big-form declined {result.get('action')}"
    return f"big-form {result['content']['answer']}"


def plan_remove(session_id):
    """Emits two plans and removes the first one."""
    update(
        session_id,
        {
            "sessionUpdate": "plan_update",
            "plan": {
                "type": "items",
                "planId": "plan-1",
                "entries": [
                    {"content": "ephemeral step", "priority": "high", "status": "in_progress"},
                ],
            },
        },
    )
    update(
        session_id,
        {
            "sessionUpdate": "plan_update",
            "plan": {
                "type": "items",
                "planId": "plan-2",
                "entries": [
                    {"content": "kept step", "priority": "medium", "status": "pending"},
                ],
            },
        },
    )
    update(
        session_id,
        {
            "sessionUpdate": "plan_removed",
            "planId": "plan-1",
        },
    )


def subagent_demo(session_id):
    """Exercises subagent_update upserts, ToolCallContent::Session, and session_message."""
    if not subagents_advertised:
        raise ValueError("client did not advertise subagents capability")
    update(
        session_id,
        {
            "sessionUpdate": "subagent_update",
            "sessionId": "sub-1",
            "title": "Initial Worker",
            "description": "Inspecting code",
            "capabilities": {"cancel": {}},
            "state": {"state": "running"},
            "cwd": "/tmp/sub-work",
        },
    )
    update(
        session_id,
        {
            "sessionUpdate": "tool_call",
            "toolCallId": "subagent-tool-1",
            "title": "Delegate build check",
            "kind": "other",
            "status": "completed",
            "content": [{"type": "session", "sessionId": "sub-1"}],
        },
    )
    update(
        session_id,
        {
            "sessionUpdate": "session_message",
            "messageId": "smsg-1",
            "senderSessionId": session_id,
            "recipientSessionId": "sub-1",
        },
    )
    update(
        session_id,
        {
            "sessionUpdate": "session_message_chunk",
            "messageId": "smsg-1",
            "content": {"type": "text", "text": "Check "},
        },
    )
    update(
        session_id,
        {
            "sessionUpdate": "session_message_chunk",
            "messageId": "smsg-1",
            "content": {"type": "text", "text": "the build"},
        },
    )
    update(
        session_id,
        {
            "sessionUpdate": "subagent_update",
            "sessionId": "sub-1",
            "title": "Build Researcher",
            "description": None,
            "state": {"state": "idle", "stopReason": "end_turn"},
        },
    )
    update(
        session_id,
        {
            "sessionUpdate": "subagent_update",
            "sessionId": "sub-2",
            "title": "Readonly Helper",
            "state": {"state": "requires_action"},
        },
    )
    return "subagent-demo ok"


def subagent_cancel(session_id, path):
    """Starts a cancellable subagent and waits for session/cancel for that child."""
    if not subagents_advertised:
        raise ValueError("client did not advertise subagents capability")
    update(
        session_id,
        {
            "sessionUpdate": "subagent_update",
            "sessionId": "sub-live",
            "title": "Live Worker",
            "capabilities": {"cancel": {}},
            "state": {"state": "running"},
        },
    )
    update(
        session_id,
        {
            "sessionUpdate": "tool_call",
            "toolCallId": "subagent-live-tool",
            "title": "Run live worker",
            "kind": "other",
            "status": "in_progress",
            "content": [{"type": "session", "sessionId": "sub-live"}],
        },
    )
    open(f"{path}.started", "w").close()
    deadline = time.monotonic() + 10.0
    cancelled_child = None
    while time.monotonic() < deadline:
        ready, _, _ = select.select([sys.stdin], [], [], 0.02)
        if not ready:
            continue
        line = sys.stdin.readline()
        if not line:
            break
        try:
            message = json.loads(line)
        except json.JSONDecodeError:
            continue
        if message.get("method") == "session/cancel":
            target = (message.get("params") or {}).get("sessionId")
            if target == "sub-live":
                cancelled_child = target
                break
    if cancelled_child:
        update(
            session_id,
            {
                "sessionUpdate": "subagent_update",
                "sessionId": "sub-live",
                "capabilities": None,
                "state": {"state": "idle", "stopReason": "cancelled"},
            },
        )
        update(
            session_id,
            {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "subagent-live-tool",
                "status": "completed",
            },
        )
        return f"subagent-cancelled {cancelled_child}"
    return "subagent-cancel timeout"


def emit_notice(session_id):
    """Emits a live fire-and-forget session notice."""
    update(
        session_id,
        {
            "sessionUpdate": "notice",
            "severity": "warning",
            "title": "Rate headroom low",
            "description": "Switching to slower tier soon",
        },
    )


def url_elicit(session_id):
    """Requests URL elicitation confirmation from the client."""
    send(
        {
            "id": "fixture-url-elicit",
            "method": "elicitation/create",
            "params": {
                "mode": "url",
                "sessionId": session_id,
                "elicitationId": "elic-url-1",
                "message": "Complete sign-in in your browser",
                "url": "https://example.com/auth",
            },
        }
    )
    reply = json.loads(next(sys.stdin))
    result = reply.get("result", {})
    return f"url-elicit {result.get('action')}"


def url_elicit_complete(session_id, release):
    """Sends a URL elicitation, waits for release, then sends elicitation/complete."""
    send(
        {
            "id": "fixture-url-complete",
            "method": "elicitation/create",
            "params": {
                "mode": "url",
                "sessionId": session_id,
                "elicitationId": "elic-complete-1",
                "message": "Waiting for OAuth callback",
                "url": "https://example.com/oauth",
            },
        }
    )
    hold(release)
    send(
        {
            "method": "elicitation/complete",
            "params": {"elicitationId": "elic-complete-1"},
        }
    )
    reply = json.loads(next(sys.stdin))
    result = reply.get("result", {})
    return f"url-complete {result.get('action')}"


def inspect_prompt(params):
    """Summarizes the received prompt blocks and session setup as JSON."""
    blocks = []
    for block in params.get("prompt", []):
        kind = block.get("type")
        if kind == "resource":
            res = block.get("resource", {})
            blocks.append(
                {
                    "type": "resource",
                    "uri": res.get("uri"),
                    "mimeType": res.get("mimeType"),
                    "text": res.get("text"),
                    "hasBlob": "blob" in res,
                }
            )
        elif kind == "resource_link":
            blocks.append(
                {
                    "type": "resource_link",
                    "name": block.get("name"),
                    "uri": block.get("uri"),
                    "mimeType": block.get("mimeType"),
                }
            )
        elif kind in ("image", "audio"):
            blocks.append(
                {
                    "type": kind,
                    "mimeType": block.get("mimeType"),
                    "hasData": bool(block.get("data")),
                }
            )
        else:
            blocks.append({"type": kind})
    return json.dumps(
        {
            "sessionId": params["sessionId"],
            "additionalDirectories": additional_dirs,
            "blocks": blocks,
        }
    )


def request_approval(session_id):
    send(
        {
            "id": "fixture-approval",
            "method": "session/request_permission",
            "params": {
                "sessionId": session_id,
                "toolCall": {"toolCallId": "fixture-call", "title": "Fixture action"},
                "options": [
                    {"optionId": "allow", "name": "Allow once", "kind": "allow_once"}
                ],
            },
        }
    )
    reply = json.loads(next(sys.stdin))
    if reply.get("id") != "fixture-approval":
        raise ValueError("expected the ACP permission response")
    outcome = reply["result"]["outcome"]
    return outcome.get("optionId", outcome["outcome"])


def permission_outcome(
    session_id,
    id,
    options,
    withdraw=False,
    title="Fixture action",
    tool_call=None,
    withdraw_gate=None,
):
    """Asks for permission with `options` and waits for the answer, first
    withdrawing the request if `withdraw` or once `withdraw_gate` exists.
    Returns the chosen option id, or `cancelled`, and whether the turn was
    cancelled meanwhile."""
    send({
        "id": id,
        "method": "session/request_permission",
        "params": {
            "sessionId": session_id,
            "toolCall": tool_call or {"toolCallId": id, "title": title},
            "options": options,
        },
    })
    if withdraw_gate:
        while not os.path.exists(withdraw_gate):
            time.sleep(0.01)
        withdraw = True
    if withdraw:
        send({"method": "$/cancel_request", "params": {"requestId": id}})
    cancelled = False
    for line in sys.stdin:
        message = json.loads(line)
        if message.get("method") == "session/cancel":
            cancelled = True
        if message.get("id") == id:
            break
    outcome = message["result"]["outcome"]
    return outcome.get("optionId", outcome["outcome"]), cancelled


def mixed(session_id):
    """Streams two prose chunks, a thought, more prose, then leaves a tool
    and a plan unfinished."""
    for kind, text in (
        ("agent_message_chunk", "one "),
        ("agent_message_chunk", "two "),
        ("agent_thought_chunk", "hmm"),
        ("agent_message_chunk", "three"),
    ):
        update(session_id, {"sessionUpdate": kind, "content": {"type": "text", "text": text}})
    update(session_id, {
        "sessionUpdate": "tool_call",
        "toolCallId": "dangling",
        "title": "never finishes",
        "kind": "execute",
        "status": "in_progress",
    })
    update(session_id, {
        "sessionUpdate": "plan",
        "entries": [
            {"content": "start", "priority": "high", "status": "completed"},
            {"content": "finish", "priority": "high", "status": "in_progress"},
        ],
    })


def flood(session_id, count, done):
    """Streams `count` prose chunks, then reports one tool `count` times with
    oversized output, then touches `done`."""
    for step in range(count):
        update(session_id, {
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": f"t{step} "},
        })
    for step in range(count):
        update(session_id, {
            "sessionUpdate": "tool_call" if step == 0 else "tool_call_update",
            "toolCallId": "flood",
            "title": "flood",
            "kind": "execute",
            "status": "completed" if step == count - 1 else "in_progress",
            "content": [{
                "type": "content",
                "content": {"type": "text", "text": f"{step}:" + "x" * (80 * 1024)},
            }],
        })
    with open(done, "w"):
        pass


# --- ACP v2 mode -------------------------------------------------------------
#
# With `--protocol=2` the fixture answers a v2 `initialize` with version 2 and
# speaks v2: a prompt is answered with its message id as soon as it is
# accepted, and the turn ends with an idle state update. Sessions, their
# prompts' idempotency keys, and their message ids are kept in a file under
# the working directory so a restarted harness can replay history and
# deduplicate a retried prompt, as a real v2 agent must.

V2 = "--protocol=2" in sys.argv
V2_SESSIONS = os.path.join(os.getcwd(), ".echo-acp-v2-sessions.json")
# Every prompt a v2 session executed, one JSON string per line, so a test can
# tell a retried prompt that ran again from one that was deduplicated.
V2_EXECUTED = os.path.join(os.getcwd(), ".echo-acp-v2-executed")
# Every retried prompt a v2 session recognised by its idempotency key.
V2_DEDUPLICATED = os.path.join(os.getcwd(), ".echo-acp-v2-deduplicated")
# Every prompt a v2 session received, executed or deduplicated, with its
# exact content blocks, so a test can compare a replay's bytes.
V2_BLOCKS = os.path.join(os.getcwd(), ".echo-acp-v2-blocks")
# Background terminals still running, by terminal id, with their session.
v2_background = {}


def v2_initialize():
    return {
        "protocolVersion": 2,
        "info": {"name": "viz-echo", "version": "2", "title": "Viz Echo"},
        "capabilities": {
            "session": {
                "prompt": {"image": {}, "audio": {}, "embeddedContext": {}},
                "mcp": {"stdio": {}},
                "systemPrompt": {},
                "additionalDirectories": {},
            }
        },
    }


def v2_load():
    try:
        with open(V2_SESSIONS) as file:
            return json.load(file)
    except FileNotFoundError:
        return {}


def v2_save(sessions):
    with open(V2_SESSIONS, "w") as file:
        json.dump(sessions, file)


def v2_new(params):
    session = f"echo2-{uuid.uuid4().hex}"
    sessions = v2_load()
    sessions[session] = {"messages": []}
    v2_save(sessions)
    mcp_servers[session] = params.get("mcpServers") or []
    cwds[session] = params.get("cwd")
    return {"sessionId": session}


def v2_resume(params):
    session = params["sessionId"]
    sessions = v2_load()
    if session not in sessions:
        raise TurnFailure(-32002, f"session not found: {session}")
    mcp_servers[session] = params.get("mcpServers") or []
    cwds[session] = params.get("cwd")
    if params.get("replayFrom"):
        for message in sessions[session]["messages"]:
            update(session, {
                "sessionUpdate": "user_message",
                "messageId": message["id"],
                "content": [{"type": "text", "text": message["text"]}],
            })
            if "answer" in message:
                update(session, {
                    "sessionUpdate": "agent_message",
                    "messageId": message["answer_id"],
                    "content": [{"type": "text", "text": message["answer"]}],
                })
        update(session, {"sessionUpdate": "replay_complete"})
    return {}


def v2_close(params):
    return {}


def v2_cancel_terminal(params):
    """Cancels a background terminal outside any turn."""
    terminal = params["terminalId"]
    session = v2_background.pop(terminal, None)
    if session is None:
        raise TurnFailure(-32602, f"terminal {terminal} cannot be cancelled")
    v2_terminal_exit(session, terminal, "background\ncancelled\n")
    v2_state(session, "idle", stop_reason="end_turn")
    return {}


V2_METHODS = {
    "session/new": v2_new,
    "session/resume": v2_resume,
    "session/close": v2_close,
    "terminal/cancel": v2_cancel_terminal,
}


def b64(text):
    import base64
    return base64.b64encode(text.encode()).decode()


def v2_state(session, state, stop_reason=None):
    body = {"sessionUpdate": "state_update", "state": state}
    if stop_reason is not None:
        body["stopReason"] = stop_reason
    body["background"] = [
        {"type": "terminal", "terminalId": terminal}
        for terminal, owner in v2_background.items()
        if owner == session
    ]
    update(session, body)


def v2_terminal_exit(session, terminal, output):
    update(session, {
        "sessionUpdate": "terminal_update",
        "terminalId": terminal,
        "output": {"data": b64(output)},
        "exitStatus": {"signal": "SIGTERM"},
        "capabilities": None,
    })


def v2_command(text):
    """The prompt command after any bot message intro and history context."""
    text = re.split(r"The message below is \[m\d+\][^\n]*\n\n", text)[-1]
    return text.rsplit("</context>\n\n", 1)[-1]


def v2_log_blocks(deduplicated, key, blocks):
    """Records exact prompt blocks, executed or deduplicated."""
    with open(V2_BLOCKS, "a") as file:
        file.write(json.dumps({
            "deduplicated": deduplicated,
            "key": key,
            "blocks": blocks,
        }) + "\n")


def v2_prompt(request):
    params = request["params"]
    session = params["sessionId"]
    text = "".join(block["text"] for block in params["prompt"] if block["type"] == "text")
    command = v2_command(text)
    key = params.get("idempotencyKey")
    if command == "reject-before-run":
        # Refuses the prompt before inserting or running it, as a harness
        # does when its provider rejects the request before execution.
        send({"id": request["id"], "error": {"code": -32603, "message": "rejected before execution"}})
        return
    if command.startswith("stall-once-before-insert "):
        # Stalls before inserting the prompt the first time, then exits on
        # release without saving it: a retry sees an unknown key and executes.
        path = command.removeprefix("stall-once-before-insert ").splitlines()[0]
        marker = f"{path}.stalled"
        if not os.path.exists(marker):
            open(marker, "w").close()
            open(f"{path}.started", "w").close()
            while not os.path.exists(path):
                time.sleep(0.01)
            raise SystemExit(0)
    sessions = v2_load()
    messages = sessions.setdefault(session, {"messages": []})["messages"]
    for message in messages:
        if key is not None and message.get("key") == key:
            # A retried prompt: answer as before, without running it again.
            with open(V2_DEDUPLICATED, "a") as file:
                file.write(json.dumps(text) + "\n")
            v2_log_blocks(True, key, params["prompt"])
            send({"id": request["id"], "result": {"messageId": message["id"]}})
            return
    pre_accept_hold = os.environ.get("ECHO_ACP_HOLD_FLUSH_BEFORE_ACCEPT")
    if pre_accept_hold and command.startswith("Your context is about to be compacted"):
        hold_before_accept(pre_accept_hold)
    message = {"id": f"user-{uuid.uuid4().hex}", "key": key, "text": text}
    messages.append(message)
    v2_save(sessions)
    with open(V2_EXECUTED, "a") as file:
        file.write(json.dumps(text) + "\n")
    v2_log_blocks(False, key, params["prompt"])
    if command.startswith("hold-unanswered "):
        # Holds the inserted prompt before confirming it, as a harness that
        # crashes before its answer arrives leaves it.
        hold(command.removeprefix("hold-unanswered ").splitlines()[0])
    send({"id": request["id"], "result": {"messageId": message["id"]}})
    v2_state(session, "running")
    flush_hold = os.environ.get("ECHO_ACP_HOLD_FLUSH")
    if flush_hold and command.startswith("Your context is about to be compacted"):
        hold(flush_hold)
        raise SystemExit(0)
    reply_react = ""
    if (
        os.environ.get("ECHO_ACP_REPLY_ON_RESUME") == "1"
        and command == "Continue from where you left off."
    ):
        reply = mcp_call(session, "reply", {"text": "resume flush reply"})
        react = mcp_call(session, "react", {"emoji": "👍"})
        reply_react = f"; reply={reply}; react={react}"
    stop_reason = "end_turn"
    exit_after = None
    if command == "tool-stream":
        v2_tool_stream(session)
    elif command.startswith("seed-tool "):
        seed_tool(session, int(command.removeprefix("seed-tool ")))
    elif command.startswith("append-tool "):
        append_tool(session, command.removeprefix("append-tool "))
    elif command == "diff":
        v2_diff(session)
    elif command.startswith("cancellable "):
        stop_reason = v2_cancellable(session, command.removeprefix("cancellable "))
    elif command == "background":
        v2_start_background(session)
    elif command.startswith("background-exit "):
        exit_after = command.removeprefix("background-exit ").splitlines()[0]
        v2_start_background(session)
        update(session, {
            "sessionUpdate": "subagent_update",
            "sessionId": "sub-live",
            "title": "Live Worker",
            "capabilities": {"cancel": {}},
            "state": {"state": "running"},
        })
    elif command.startswith("hold "):
        hold(command.removeprefix("hold "))
    elif command == "error":
        stop_reason = None
        message["answer_id"] = f"agent-{uuid.uuid4().hex}"
        message["answer"] = "echo: error"
        v2_save(sessions)
        update(session, {"sessionUpdate": "state_update", "state": "idle",
                         "stopReason": "error",
                         "error": {"code": -32603, "message": "model overloaded"},
                         "background": []})
        return
    answer_id = f"agent-{uuid.uuid4().hex}"
    answer = f"echo: {text}{reply_react}"
    update(session, {
        "sessionUpdate": "agent_message_chunk",
        "messageId": answer_id,
        "content": {"type": "text", "text": answer},
    })
    sessions = v2_load()
    for stored in sessions[session]["messages"]:
        if stored["id"] == message["id"]:
            stored["answer_id"] = answer_id
            stored["answer"] = answer
    v2_save(sessions)
    v2_state(session, "idle", stop_reason=stop_reason)
    if exit_after:
        hold(exit_after)
        raise SystemExit(0)


def v2_tool_stream(session):
    """A command whose output streams in chunks after the call is reported."""
    update(session, {
        "sessionUpdate": "tool_call_update",
        "toolCallId": "stream-tool",
        "title": "make test",
        "kind": "execute",
        "status": "in_progress",
    })
    for chunk in ("compiling\n", "testing\n"):
        update(session, {
            "sessionUpdate": "tool_call_content_chunk",
            "toolCallId": "stream-tool",
            "content": {"type": "content", "content": {"type": "text", "text": chunk}},
        })
    update(session, {
        "sessionUpdate": "tool_call_update",
        "toolCallId": "stream-tool",
        "status": "completed",
    })


def v2_diff(session):
    """An edit of two files reported as one structured diff."""
    root = os.getcwd()
    old, new = f"{root}/old.txt", f"{root}/renamed.txt"
    added = f"{root}/added.txt"
    patch = (
        f"diff --git {old} {new}\n"
        "similarity index 80%\n"
        f"rename from {old}\n"
        f"rename to {new}\n"
        f"--- {old}\n"
        f"+++ {new}\n"
        "@@ -1,2 +1,2 @@\n"
        " keep\n"
        "-before\n"
        "+after\n"
        f"diff --git {added} {added}\n"
        "new file mode 100644\n"
        "--- /dev/null\n"
        f"+++ {added}\n"
        "@@ -0,0 +1 @@\n"
        "+fresh\n"
    )
    update(session, {
        "sessionUpdate": "tool_call_update",
        "toolCallId": "diff-tool",
        "title": "Edit two files",
        "kind": "edit",
        "status": "completed",
        "content": [{
            "type": "diff",
            "changes": [
                {"operation": "move", "oldPath": old, "path": new},
                {"operation": "add", "path": added},
            ],
            "patch": {"format": "git_patch", "text": patch},
        }],
    })


def v2_cancellable(session, release):
    """Runs an agent-owned terminal and a tool call that the user may cancel
    one by one, until the test creates `release` or the turn is cancelled."""
    update(session, {
        "sessionUpdate": "terminal_update",
        "terminalId": "long-terminal",
        "command": "sleep 600",
        "output": {"data": b64("started\n")},
        "capabilities": {"cancel": {}},
    })
    update(session, {
        "sessionUpdate": "tool_call_update",
        "toolCallId": "long-command",
        "title": "sleep 600",
        "kind": "execute",
        "status": "in_progress",
        "content": [{"type": "terminal", "terminalId": "long-terminal"}],
        "capabilities": {"cancel": {}},
    })
    update(session, {
        "sessionUpdate": "tool_call_update",
        "toolCallId": "long-search",
        "title": "search the web",
        "kind": "search",
        "status": "in_progress",
        "capabilities": {"cancel": {}},
    })
    open(f"{release}.started", "w").close()
    while not os.path.exists(release):
        ready, _, _ = select.select([sys.stdin], [], [], 0.01)
        if not ready:
            continue
        line = sys.stdin.readline()
        if not line:
            return "cancelled"
        incoming = json.loads(line)
        method = incoming.get("method")
        if method == "session/cancel":
            return "cancelled"
        if method == "terminal/cancel":
            send({"id": incoming["id"], "result": {}})
            v2_terminal_exit(session, incoming["params"]["terminalId"], "started\ncancelled\n")
            update(session, {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "long-command",
                "status": "failed",
                "capabilities": None,
            })
        elif method == "tool_call/cancel":
            send({"id": incoming["id"], "result": {}})
            update(session, {
                "sessionUpdate": "tool_call_update",
                "toolCallId": incoming["params"]["toolCallId"],
                "status": "failed",
                "capabilities": None,
            })
        elif "id" in incoming:
            send({"id": incoming["id"], "error": {"code": -32601, "message": f"busy: {method}"}})
    return "end_turn"


def v2_start_background(session):
    """Leaves a cancellable terminal running after the turn ends."""
    v2_background["background-terminal"] = session
    update(session, {
        "sessionUpdate": "terminal_update",
        "terminalId": "background-terminal",
        "command": "watch",
        "output": {"data": b64("background\n")},
        "capabilities": {"cancel": {}},
    })


for line in sys.stdin:
    request = json.loads(line)
    if V2 and request.get("method") == "session/prompt" and "id" in request:
        v2_prompt(request)
        continue
    if "id" not in request:
        if request.get("method") == "session/cancel" and last_session_id:
            target = (request.get("params") or {}).get("sessionId")
            if target and target != last_session_id:
                update(
                    last_session_id,
                    {
                        "sessionUpdate": "subagent_update",
                        "sessionId": target,
                        "capabilities": None,
                        "state": {"state": "idle", "stopReason": "cancelled"},
                    },
                )
        continue
    if "method" not in request:
        continue
    try:
        result = dispatch(request["method"], request.get("params", {}))
    except AuthRequired as error:
        send({"id": request["id"], "error": {"code": -32000, "message": str(error)}})
    except TurnFailure as error:
        body = {"code": error.code, "message": error.message}
        if error.data is not None:
            body["data"] = error.data
        send({"id": request["id"], "error": body})
    except ValueError as error:
        send({"id": request["id"], "error": {"code": -32601, "message": str(error)}})
    else:
        send({"id": request["id"], "result": result})
    while after_response:
        after_response.pop(0)()
