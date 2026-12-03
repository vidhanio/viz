"""Deterministic ACP fixture for viz's end-to-end smoke test."""

import json
import os
import subprocess
import sys
import time


def send(message):
    print(json.dumps({"jsonrpc": "2.0", **message}), flush=True)


class AuthRequired(Exception):
    pass


mcp = None


def dispatch(method, params):
    global mcp
    if method == "initialize":
        return {
            "protocolVersion": params["protocolVersion"],
            "agentInfo": {"name": "viz-echo", "version": "1"},
        }
    if method in ("session/new", "session/set_config_option"):
        response = {
            "configOptions": [
                {
                    "id": "mode",
                    "name": "Access",
                    "category": "mode",
                    "type": "select",
                    "currentValue": "ask",
                    "options": [{"value": "ask", "name": "Ask"}],
                }
            ]
        }
        if method == "session/new":
            response["sessionId"] = "echo-session"
            mcp = next((server for server in params.get("mcpServers", []) if server["name"] == "viz"), None)
        return response
    if method == "session/prompt":
        prompt = "".join(
            block["text"] for block in params["prompt"] if block["type"] == "text"
        )
        if prompt == "delegate":
            delegate(mcp)
        if prompt == "auth-required":
            raise AuthRequired("credentials must be renewed")
        if prompt == "approve":
            prompt = request_approval(params["sessionId"])
        if prompt == "tool":
            run_tools(params["sessionId"])
        if prompt.startswith("hold "):
            hold(prompt.removeprefix("hold "))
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


def delegate(server):
    """Retries one delegation through the configured viz MCP bridge."""
    env = {**os.environ, **{item["name"]: item["value"] for item in server["env"]}}
    with subprocess.Popen(
        [server["command"], *server["args"]],
        env=env,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        text=True,
    ) as bridge:
        def call(method, params, request_id=None):
            message = {"jsonrpc": "2.0", "method": method, "params": params}
            if request_id is not None:
                message["id"] = request_id
            bridge.stdin.write(json.dumps(message) + "\n")
            bridge.stdin.flush()
            if request_id is None:
                return None
            reply = json.loads(bridge.stdout.readline())
            if reply.get("error") or reply["result"].get("isError"):
                raise ValueError(f"MCP {method} failed")
            return reply["result"]

        call("initialize", {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": {"name": "viz-echo", "version": "1"},
        }, 1)
        call("notifications/initialized", {})
        args = {
            "name": "delegate_task",
            "arguments": {
                "text": "fixture child",
                "title": "Fixture child",
                "requestId": "668ebb2f-66a4-4b1a-9aeb-98687394bde8",
            },
        }
        call("tools/call", args, 2)
        call("tools/call", args, 3)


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


def hold(path):
    """Blocks like a long command that ignores cancellation: writes
    `<path>.started`, then waits until the test creates `path`."""
    open(f"{path}.started", "w").close()
    while not os.path.exists(path):
        time.sleep(0.01)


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
    except ValueError as error:
        send({"id": request["id"], "error": {"code": -32601, "message": str(error)}})
    else:
        send({"id": request["id"], "result": result})
