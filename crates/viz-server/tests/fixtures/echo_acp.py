"""Deterministic ACP fixture for viz's end-to-end smoke test."""

import json
import sys


def send(message):
    print(json.dumps({"jsonrpc": "2.0", **message}), flush=True)


def dispatch(method, params):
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
        return response
    if method == "session/prompt":
        prompt = "".join(
            block["text"] for block in params["prompt"] if block["type"] == "text"
        )
        if prompt == "approve":
            prompt = request_approval(params["sessionId"])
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
    except ValueError as error:
        send({"id": request["id"], "error": {"code": -32601, "message": str(error)}})
    else:
        send({"id": request["id"], "result": result})
