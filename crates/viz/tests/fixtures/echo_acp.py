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
# A session saved before viz saw it, which `session/load` replays.
SAVED = "saved-session"
SAVED_TURNS = (("first saved", "first answer"), ("second saved", "second answer"))
# Run after the current response is sent, as output with no prompt running.
after_response = []
# Failed prompt invocations seen anywhere under this checkout, so a resend is
# visible to the smoke test even if it reopens the session first.
ATTEMPTS = os.path.join(os.getcwd(), ".echo-acp-attempts")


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
    global system_prompt, model, effort
    if method == "initialize":
        return {
            "protocolVersion": params["protocolVersion"],
            "agentInfo": {"name": "viz-echo", "version": "1"},
            "agentCapabilities": {
                "loadSession": True,
                "sessionCapabilities": {"systemPrompt": {}, "list": {}},
            },
        }
    if method in ("session/new", "session/set_config_option"):
        if method == "session/set_config_option":
            if params["configId"] == "model":
                model = params["value"]
                effort = "high"
            elif params["configId"] == "effort":
                if model != "deep":
                    raise ValueError("effort requires deep")
                effort = params["value"]
        response = {"configOptions": config_options()}
        if method == "session/new":
            response["sessionId"] = f"echo-{uuid.uuid4().hex}"
            system_prompt = "".join(
                block["text"]
                for block in (params.get("systemPrompt") or {}).get("content", [])
                if block["type"] == "text"
            )
        return response
    if method == "session/list":
        return {"sessions": [{"sessionId": SAVED, "cwd": params["cwd"], "title": "Saved"}]}
    if method == "session/load":
        if params["sessionId"] != SAVED:
            raise ValueError("unknown session")
        for prompt, answer in SAVED_TURNS:
            for kind, text in (("user_message_chunk", prompt), ("agent_message_chunk", answer)):
                update(SAVED, {"sessionUpdate": kind, "content": {"type": "text", "text": text}})
        return {}
    if method == "session/prompt":
        prompt = "".join(
            block["text"] for block in params["prompt"] if block["type"] == "text"
        )
        if prompt == "configured":
            prompt = f"{model}/{effort}" if model == "deep" else model
        if prompt == "delegate":
            delegate()
        if prompt == "context":
            told = "viz agent spawn" in system_prompt
            inherited = "VIZ_THREAD" in os.environ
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
        if prompt == "big-form":
            prompt = big_form(params["sessionId"])
        if prompt == "approve":
            prompt = request_approval(params["sessionId"])
        if prompt == "tool":
            run_tools(params["sessionId"])
        if prompt.startswith("big-tool "):
            big_tool(params["sessionId"], prompt.removeprefix("big-tool "))
        if prompt == "meta-tool":
            meta_tool(params["sessionId"])
        if prompt.startswith("journal "):
            journal(params["sessionId"], prompt.removeprefix("journal "))
        if prompt == "background":
            background(params["sessionId"])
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
        send(
            {
                "method": "session/update",
                "params": {
                    "sessionId": params["sessionId"],
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": f"echo: {prompt}"},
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


def own_thread():
    """The thread id the system prompt tells the agent to pass as --parent."""
    found = re.search(r"--parent (thr_[0-9A-Za-z_-]+)", system_prompt)
    return found.group(1) if found else None


def delegate():
    """Delegates the same task twice through the viz CLI on PATH, as the
    thread the system prompt names; the shared key makes the second call
    return the first task."""
    for _ in range(2):
        subprocess.run(
            [
                "viz", "agent", "spawn",
                "--parent", own_thread(),
                "--title", "Fixture child",
                "--key", "668ebb2f-66a4-4b1a-9aeb-98687394bde8",
                "fixture child",
            ],
            check=True,
            stdout=subprocess.DEVNULL,
        )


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


def slow_response(path):
    """Delays its response while counting session/cancel notifications.

    A real harness may be mid-command and not process the notification at
    once. Writing `<path>.started` lets the test stop after the prompt reached
    the harness, and counting cancellations proves they were re-delivered
    while the response was outstanding.
    """
    open(f"{path}.started", "w").close()
    deadline = time.monotonic() + 1.6
    cancels = 0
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
            cancels += 1
            with open(f"{path}.cancels", "a") as file:
                file.write(f"{cancels}\n")


def ask(session_id, busy_until=None):
    """Asks the client a one-field question and echoes the answer."""
    send(
        {
            "id": "fixture-question",
            "method": "elicitation/create",
            "params": {
                "mode": "form",
                "sessionId": session_id,
                "message": "Which colour?",
                "requestedSchema": {
                    "type": "object",
                    "properties": {"colour": {"type": "string", "title": "Colour"}},
                    "required": ["colour"],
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
    return f"colour {result['content']['colour']}"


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
    return reply["result"]["outcome"]["optionId"]


for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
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
