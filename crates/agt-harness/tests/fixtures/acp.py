#!/usr/bin/env python3
"""Deterministic ACP v1 agent fixture shaped after DeepSeek Harness / OpenCode / Antigravity; never contacts a model.

Prompt words choose the scenario: TOOL calls the first agt tool over the mounted
MCP server, PERMISSION asks to run a command, HANG waits for session/cancel,
FAIL stops with a refusal. Arguments change what it offers: --load-only offers
session/load instead of session/resume (and replays history), --no-restore offers
neither, --no-effort has no reasoning_effort option, --acp-version N answers with
another protocol version, --models-api exposes models/modes instead of configOptions,
--stdio-only advertises no HTTP MCP support and mounts stdio MCP instead.
"""
import json, os, subprocess, sys, pathlib, urllib.request

root = pathlib.Path.cwd()
(root / "args.json").write_text(json.dumps(sys.argv[1:]))
MODELS = [["deepseek-official", "deepseek-v4-flash"], ["deepseek-official", "deepseek-v4-pro"]]
ALT_MODELS = [
    {"modelId": "gemini-4-hydrogen", "name": "Gemini 4 Hydrogen"},
    {"modelId": "gemini-4-neon", "name": "Gemini 4 Neon", "description": "Flagship"},
]
state = {
    "model": json.dumps(MODELS[0]),
    "alt_model": "gemini-4-hydrogen",
    "mode": "code",
    "effort": "high",
    "authenticated": "--require-auth" not in sys.argv,
}
server = None
stdio_proc = None
# The AGT MCP bridge listens on loopback; never route it through a system or env proxy.
local = urllib.request.build_opener(urllib.request.ProxyHandler({}))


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


def options():
    effort = [] if "--no-effort" in sys.argv else [
        {"id": "reasoning_effort", "name": "Reasoning effort", "category": "thought_level", "type": "select",
         "currentValue": state["effort"],
         "options": [{"value": v, "name": v.title()} for v in ["off", "low", "high", "max"]]}]
    return [
        {"id": "model", "name": "Model", "category": "model", "type": "select", "currentValue": state["model"],
         "options": [{"group": "deepseek-official", "name": "DeepSeek", "options": [
             {"value": json.dumps(m), "name": m[1]} for m in MODELS]}]},
    ] + effort


def capabilities():
    sessions = {"close": {}, "list": {}}
    if "--load-only" not in sys.argv and "--no-restore" not in sys.argv:
        sessions["resume"] = {}
    return {"mcpCapabilities": {"http": "--stdio-only" not in sys.argv}, "loadSession": "--load-only" in sys.argv,
            "sessionCapabilities": sessions}


def session_payload(include_id=False):
    result = {}
    if include_id:
        result["sessionId"] = "acp-session-1"
    if "--models-api" in sys.argv:
        result["models"] = {"availableModels": ALT_MODELS, "currentModelId": state["alt_model"]}
        result["modes"] = {
            "availableModes": [{"id": "code", "name": "Code"}, {"id": "plan", "name": "Plan"}],
            "currentModeId": state["mode"],
        }
    else:
        result["configOptions"] = options()
    return result


def version():
    if "--acp-version" in sys.argv:
        return int(sys.argv[sys.argv.index("--acp-version") + 1])
    return 1


def mcp(message):
    if stdio_proc is not None:
        stdio_proc.stdin.write(json.dumps(message) + "\n")
        stdio_proc.stdin.flush()
        if "id" not in message:
            return None
        line = stdio_proc.stdout.readline()
        return json.loads(line) if line else None
    request = urllib.request.Request(server["url"], data=json.dumps(message).encode(), method="POST",
                                     headers={"content-type": "application/json",
                                              "authorization": dict((h["name"], h["value"]) for h in server["headers"])["authorization"]})
    with local.open(request, timeout=10) as response:
        body = response.read()
        return json.loads(body) if body else None


def mount(servers):
    global server, stdio_proc
    if not servers:
        return []
    http_server = next((s for s in servers if s.get("type") == "http"), None)
    if http_server is not None:
        server = http_server
    else:
        stdio_server = servers[0]
        env = dict(os.environ)
        for item in stdio_server.get("env", []):
            env[item["name"]] = item["value"]
        stdio_proc = subprocess.Popen(
            [stdio_server["command"], *stdio_server.get("args", [])],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            text=True,
            env=env,
        )
    mcp({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {"protocolVersion": "2025-11-25", "capabilities": {}}})
    mcp({"jsonrpc": "2.0", "method": "notifications/initialized"})
    tools = mcp({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})["result"]["tools"]
    (root / "tools.json").write_text(json.dumps(tools))
    return tools


def update(session, value):
    emit({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": session, "update": value}})


tools = []
while True:
    v = read()
    method, params, rid = v.get("method"), v.get("params", {}), v.get("id")
    if method == "initialize":
        emit({"jsonrpc": "2.0", "id": rid, "result": {"protocolVersion": version(),
              "agentInfo": {"name": "deepseek-harness-acp", "version": "0.0.1"},
              "agentCapabilities": capabilities(),
              "authMethods": [{"id": "api-key", "name": "API Key"}] if "--require-auth" in sys.argv else []}})
    elif method == "authenticate":
        state["authenticated"] = params["methodId"] == "api-key"
        emit({"jsonrpc": "2.0", "id": rid, "result": {}})
    elif method == "session/new" and not state["authenticated"]:
        emit({"jsonrpc": "2.0", "id": rid, "error": {"code": -32000, "message": "Authentication required"}})
    elif method == "session/new":
        tools = mount(params["mcpServers"])
        emit({"jsonrpc": "2.0", "id": rid, "result": session_payload(include_id=True)})
    elif method == "session/resume" and "resume" in capabilities()["sessionCapabilities"]:
        tools = mount(params["mcpServers"])
        emit({"jsonrpc": "2.0", "id": rid, "result": session_payload()})
    elif method == "session/load" and capabilities()["loadSession"]:
        tools = mount(params["mcpServers"])
        # Loading replays the earlier conversation before answering.
        update(params["sessionId"], {"sessionUpdate": "user_message_chunk", "content": {"type": "text", "text": "old question"}})
        update(params["sessionId"], {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "REPLAYED old answer"}})
        emit({"jsonrpc": "2.0", "id": rid, "result": session_payload()})
    elif method == "session/set_config_option":
        state["model" if params["configId"] == "model" else "effort"] = params["value"]
        emit({"jsonrpc": "2.0", "id": rid, "result": {"configOptions": options()}})
    elif method == "session/set_model":
        state["alt_model"] = params["modelId"]
        emit({"jsonrpc": "2.0", "id": rid, "result": {}})
    elif method == "session/set_mode":
        state["mode"] = params["modeId"]
        emit({"jsonrpc": "2.0", "id": rid, "result": {}})
    elif method == "session/close":
        emit({"jsonrpc": "2.0", "id": rid, "result": {}})
    elif method == "session/prompt":
        session = params["sessionId"]
        text = params["prompt"][0]["text"]
        update(session, {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "working "}})
        notes = []
        if "TOOL" in text:
            result = mcp({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
                          "params": {"name": tools[0]["name"], "arguments": {"kind": "agent"}}})
            notes.append("tool:" + result["result"]["content"][0]["text"])
        if "PERMISSION" in text:
            update(session, {"sessionUpdate": "tool_call", "toolCallId": "call-1", "title": "bash", "kind": "execute", "status": "pending"})
            emit({"jsonrpc": "2.0", "id": "perm-1", "method": "session/request_permission", "params": {
                "sessionId": session, "toolCall": {"toolCallId": "call-1", "title": "bash"},
                "options": [{"optionId": "allow", "name": "Allow once", "kind": "allow_once"},
                            {"optionId": "reject", "name": "Reject", "kind": "reject_once"}]}})
            answer = read()
            outcome = answer["result"]["outcome"]
            notes.append("permission:" + outcome.get("optionId", outcome["outcome"]))
            update(session, {"sessionUpdate": "tool_call_update", "toolCallId": "call-1", "status": "completed"})
        if "HANG" in text:
            (root / "hanging").write_text("1")
            while True:
                cancel = read()
                if cancel.get("method") == "session/cancel":
                    emit({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "cancelled"}})
                    break
            continue
        if "FAIL" in text:
            emit({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "refusal"}})
            continue
        model = state["alt_model"] if "--models-api" in sys.argv else json.loads(state["model"])[1]
        update(session, {"sessionUpdate": "agent_message_chunk", "content": {"type": "text",
               "text": "done " + " ".join(notes) + f" model:{model} mode:{state['mode']} session:{session}" if "--models-api" in sys.argv else "done " + " ".join(notes) + f" model:{model} session:{session}"}})
        emit({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn"}})
    elif rid is not None:
        emit({"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": "unknown"}})
