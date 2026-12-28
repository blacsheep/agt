#!/usr/bin/env python3
"""Deterministic Pi (`pi --mode rpc`) fixture; never contacts a model.

Prompt words choose the scenario:
- TOOL: calls the first agt tool registered in AGT_TOOLS_FILE over AGT_BRIDGE_URL
- PERMISSION: requests approval for `bash` via AGT_APPROVAL_URL
- HANG: writes `hanging` marker and waits for `abort`
- FAIL: finishes with stopReason=error
- EMPTY: finishes with no text
"""
import json, os, pathlib, sys, urllib.request

if "--version" in sys.argv:
    print("pi 0.42.0-fixture", flush=True)
    sys.exit(0)

root = pathlib.Path.cwd()
(root / "args.json").write_text(json.dumps(sys.argv[1:]))
(root / "env.json").write_text(json.dumps({
    "sandbox": os.environ.get("AGT_SANDBOX"),
    "approvals": os.environ.get("AGT_APPROVALS"),
    "has_bridge": bool(os.environ.get("AGT_BRIDGE_URL")),
    "has_token": bool(os.environ.get("AGT_BRIDGE_TOKEN")),
}))

local = urllib.request.build_opener(urllib.request.ProxyHandler({}))


def arg_value(flag, default=None):
    if flag in sys.argv:
        idx = sys.argv.index(flag)
        if idx + 1 < len(sys.argv):
            return sys.argv[idx + 1]
    return default


def emit(value):
    print(json.dumps(value), flush=True)


def read():
    line = sys.stdin.readline()
    if not line:
        sys.exit(0)
    value = json.loads(line)
    with (root / "protocol.jsonl").open("a") as log:
        log.write(json.dumps(value) + "\n")
    return value


def post_bridge(url, body):
    req = urllib.request.Request(
        url,
        data=json.dumps(body).encode(),
        method="POST",
        headers={
            "content-type": "application/json",
            "authorization": "Bearer " + os.environ["AGT_BRIDGE_TOKEN"],
        },
    )
    with local.open(req, timeout=10) as resp:
        return json.loads(resp.read().decode())


session_file = arg_value("--session") or str(root / "pi-session-1.jsonl")
model = arg_value("--model") or "anthropic/claude-sonnet-4"
thinking = arg_value("--thinking") or "medium"
tools = []
tools_file = os.environ.get("AGT_TOOLS_FILE")
if tools_file and pathlib.Path(tools_file).exists():
    tools = json.loads(pathlib.Path(tools_file).read_text())
    (root / "tools.json").write_text(json.dumps(tools))

while True:
    cmd = read()
    ctype, cid = cmd.get("type"), cmd.get("id")
    if ctype == "get_state":
        emit({
            "id": cid,
            "type": "response",
            "command": "get_state",
            "success": True,
            "data": {
                "sessionId": "pi-sess-1",
                "sessionFile": session_file,
                "model": {"id": model, "name": model},
                "thinkingLevel": thinking,
            },
        })
    elif ctype == "get_available_models":
        emit({
            "id": cid,
            "type": "response",
            "command": "get_available_models",
            "success": True,
            "data": {
                "models": [
                    {"id": "claude-sonnet-4", "name": "Claude Sonnet 4", "provider": "anthropic", "reasoning": True},
                    {"id": "gpt-4.1-mini", "name": "GPT 4.1 Mini", "provider": "openai", "reasoning": False},
                ]
            },
        })
    elif ctype == "prompt":
        text = cmd.get("message", "")
        emit({"id": cid, "type": "response", "command": "prompt", "success": True})
        emit({"type": "agent_start"})
        emit({"type": "message_update", "assistantMessageEvent": {"type": "thinking_delta", "delta": "..."}})
        if "EMPTY" in text:
            emit({"type": "agent_end", "messages": [{"role": "assistant", "content": [], "stopReason": "stop"}]})
            continue
        if "FAIL" in text:
            emit({"type": "agent_end", "messages": [{"role": "assistant", "content": [], "stopReason": "error", "errorMessage": "provider rejected"}]})
            continue
        if "HANG" in text:
            (root / "hanging").write_text("1")
            while True:
                nxt = read()
                if nxt.get("type") == "abort":
                    emit({"id": nxt.get("id"), "type": "response", "command": "abort", "success": True})
                    emit({"type": "agent_end", "messages": [{"role": "assistant", "content": [], "stopReason": "aborted"}]})
                    break
            continue

        notes = []
        emit({"type": "message_update", "assistantMessageEvent": {"type": "text_delta", "delta": "working "}})
        if "TOOL" in text and tools:
            reply = post_bridge(os.environ["AGT_BRIDGE_URL"], {
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {"name": tools[0]["name"], "arguments": {"kind": "agent"}},
            })
            notes.append("tool:" + reply["result"]["content"][0]["text"])
        if "PERMISSION" in text:
            emit({"type": "tool_execution_start", "toolCallId": "bash-1", "toolName": "bash", "args": {"command": "ls"}})
            decision = post_bridge(os.environ["AGT_APPROVAL_URL"], {
                "toolName": "bash",
                "input": {"command": "ls"},
            })
            notes.append("permission:" + decision["decision"])
            emit({"type": "tool_execution_end", "toolCallId": "bash-1", "toolName": "bash", "isError": decision["decision"] != "accept"})

        suffix = f"done {' '.join(notes)} model:{model} thinking:{thinking} session:{pathlib.Path(session_file).name}".strip()
        emit({"type": "message_update", "assistantMessageEvent": {"type": "text_delta", "delta": suffix}})
        emit({
            "type": "agent_end",
            "messages": [{"role": "assistant", "content": [{"type": "text", "text": "working " + suffix}], "stopReason": "stop"}],
        })
    else:
        emit({"id": cid, "type": "response", "command": ctype, "success": False, "error": "unknown command"})
