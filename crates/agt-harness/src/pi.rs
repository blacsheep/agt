//! Pi coding agent (`pi --mode rpc`): one process per turn over JSONL stdin/stdout.
//!
//! agt's framework tools and native tool approval hooks are bridged into Pi via an
//! ephemeral extension (`--extension`) that talks to agt's authenticated loopback
//! `mcp_http::Bridge`, keeping all tool calls and approvals on the engine thread.
use crate::mcp_http::Bridge;
use crate::process::Lines;
use crate::{
    ApprovalHandler, ApprovalRequest, DeliveryProgress, Event, Execution, Failure, FailureCode,
    HarnessConfig, ProcessDiagnostics, Sandbox,
};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::process::Command;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

const EXTENSION_JS: &str = r#"import { readFileSync } from "node:fs";

const BRIDGE_URL = process.env.AGT_BRIDGE_URL;
const APPROVAL_URL = process.env.AGT_APPROVAL_URL;
const TOKEN = process.env.AGT_BRIDGE_TOKEN;
const TOOLS_FILE = process.env.AGT_TOOLS_FILE;
const SANDBOX = process.env.AGT_SANDBOX || "read_only";
const APPROVALS = process.env.AGT_APPROVALS === "1";
const READ_ONLY_TOOLS = new Set(["read", "grep", "find", "ls"]);

let rpcSeq = 0;

async function postJson(url, body) {
  const res = await fetch(url, {
    method: "POST",
    headers: {
      "content-type": "application/json",
      authorization: `Bearer ${TOKEN}`,
    },
    body: JSON.stringify(body),
  });
  if (!res.ok) {
    throw new Error(`agt bridge returned HTTP ${res.status}`);
  }
  return res.json();
}

export default function agtBridge(pi) {
  const tools = JSON.parse(readFileSync(TOOLS_FILE, "utf8"));
  for (const tool of tools) {
    pi.registerTool({
      name: tool.name,
      label: tool.name,
      description: tool.description || "",
      parameters: tool.inputSchema || { type: "object", properties: {} },
      async execute(_toolCallId, params) {
        const reply = await postJson(BRIDGE_URL, {
          jsonrpc: "2.0",
          id: ++rpcSeq,
          method: "tools/call",
          params: { name: tool.name, arguments: params ?? {} },
        });
        if (reply.error) {
          throw new Error(reply.error.message || "agt tool call failed");
        }
        const result = reply.result || {};
        const content = Array.isArray(result.content)
          ? result.content
          : [{ type: "text", text: JSON.stringify(result) }];
        if (result.isError) {
          const msg = content.map((c) => c.text || "").join("\n") || "tool failed";
          throw new Error(msg);
        }
        return { content, details: {} };
      },
    });
  }

  pi.on("tool_call", async (event) => {
    const name = event?.toolName || "";
    if (name.startsWith("framework_") || READ_ONLY_TOOLS.has(name)) {
      return undefined;
    }
    if (SANDBOX === "read_only") {
      return {
        block: true,
        reason: "read-only sandbox forbids mutating or executing tools",
      };
    }
    if (!APPROVALS) {
      return undefined;
    }
    const decision = await postJson(APPROVAL_URL, {
      toolName: name,
      input: event?.input ?? {},
    });
    if (decision?.decision === "accept") {
      return undefined;
    }
    return {
      block: true,
      reason: decision?.reason || "tool call denied by approval policy",
    };
  });
}
"#;

pub(crate) struct Pi {
    process: Option<Lines>,
    next_id: u64,
}

struct Pending {
    request: ApprovalRequest,
    host_id: String,
    reply: Sender<Value>,
}

#[derive(Default)]
struct Turn {
    session: String,
    text: String,
    pending: Vec<Pending>,
    submitted: bool,
    terminal: bool,
}

impl Pi {
    pub(crate) fn new() -> Self {
        Self {
            process: None,
            next_id: 0,
        }
    }

    pub(crate) fn diagnostics(&mut self) -> ProcessDiagnostics {
        self.process
            .as_mut()
            .map(Lines::diagnostics)
            .unwrap_or_default()
    }

    fn process(&mut self) -> &mut Lines {
        self.process.as_mut().expect("process started")
    }

    fn next_id(&mut self, prefix: &str) -> String {
        self.next_id += 1;
        format!("{prefix}-{}", self.next_id)
    }

    fn send_command(&mut self, mut payload: Value, prefix: &str) -> Result<String> {
        let id = self.next_id(prefix);
        payload["id"] = json!(id);
        self.process().send(&payload)?;
        Ok(id)
    }

    fn call(
        &mut self,
        payload: Value,
        prefix: &str,
        event: &mut dyn FnMut(Event<'_>) -> Result<()>,
    ) -> Result<Value> {
        let id = self.send_command(payload, prefix)?;
        loop {
            let frame = self.process().receive(event)?;
            if frame["type"] == "response" && frame["id"].as_str() == Some(id.as_str()) {
                if frame["success"] != true {
                    bail!(
                        "Pi rejected {}: {}",
                        frame["command"].as_str().unwrap_or(prefix),
                        frame["error"].as_str().unwrap_or("protocol error")
                    );
                }
                return Ok(frame["data"].clone());
            }
        }
    }

    fn command(
        harness: &HarnessConfig,
        execution: &Execution<'_>,
        extension_path: &std::path::Path,
        tools_path: &std::path::Path,
        bridge: &Bridge,
        approvals: bool,
    ) -> Command {
        let mut command = Command::new(&harness.executable);
        command
            .current_dir(&harness.working_directory)
            .args(["--mode", "rpc"])
            .arg("--extension")
            .arg(extension_path);
        if !execution.instructions.is_empty() {
            command
                .arg("--append-system-prompt")
                .arg(execution.instructions);
        }
        if harness.sandbox == Sandbox::ReadOnly {
            command.args(["--tools", "read,grep,find,ls"]);
        }
        if let Some(model) = &harness.model {
            command.args(["--model", model]);
        }
        if let Some(effort) = &harness.reasoning_effort {
            command.args(["--thinking", effort]);
        }
        if let Some(session) = execution.thread {
            command.args(["--session", session]);
        }
        let approval_url = bridge.url.replace("/mcp", "/approval");
        command
            .env("AGT_BRIDGE_URL", &bridge.url)
            .env("AGT_APPROVAL_URL", approval_url)
            .env("AGT_BRIDGE_TOKEN", &bridge.token)
            .env("AGT_TOOLS_FILE", tools_path)
            .env(
                "AGT_SANDBOX",
                match harness.sandbox {
                    Sandbox::ReadOnly => "read_only",
                    Sandbox::WorkspaceWrite => "workspace_write",
                },
            )
            .env("AGT_APPROVALS", if approvals { "1" } else { "0" });
        command
    }

    pub(crate) fn execute(
        &mut self,
        harness: &HarnessConfig,
        execution: Execution<'_>,
        event: &mut dyn FnMut(Event<'_>) -> Result<()>,
        tool: &mut dyn FnMut(&str, Value) -> Result<Value>,
        mut approvals: Option<&mut dyn ApprovalHandler>,
    ) -> Result<String> {
        harness.validate()?;
        let validators = crate::tools::validators(execution.tools)?;
        let descriptors = crate::tools::descriptors(execution.tools);
        let bridge = Bridge::start(
            descriptors.clone(),
            Duration::from_secs(harness.timeout_seconds),
        )?;
        let temp = tempfile::tempdir().context("cannot prepare Pi bridge extension")?;
        let extension_path = temp.path().join("agt-bridge.mjs");
        let tools_path = temp.path().join("tools.json");
        std::fs::write(&extension_path, EXTENSION_JS)?;
        std::fs::write(&tools_path, serde_json::to_vec(&descriptors)?)?;

        let mut turn = Turn::default();
        let result = (|| -> Result<String> {
            let cmd = Self::command(
                harness,
                &execution,
                &extension_path,
                &tools_path,
                &bridge,
                approvals.is_some(),
            );
            self.process = Some(Lines::spawn(cmd, "Pi")?);

            let state = self.call(json!({"type":"get_state"}), "state", event)?;
            let session = state["sessionFile"]
                .as_str()
                .filter(|s| !s.is_empty())
                .or_else(|| state["sessionId"].as_str().filter(|s| !s.is_empty()))
                .or(execution.thread)
                .context("Pi get_state omitted sessionFile and sessionId")?
                .to_owned();
            turn.session = session.clone();
            event(Event::Thread(&session))?;
            if let Some(model) = state["model"]
                .as_str()
                .or_else(|| state["model"]["id"].as_str())
                .or_else(|| state["model"]["name"].as_str())
            {
                event(Event::Model(model))?;
            }
            if let Some(effort) = state["thinkingLevel"].as_str() {
                event(Event::ReasoningEffort(effort))?;
            }

            self.process().deadline = Instant::now() + Duration::from_secs(harness.timeout_seconds);
            let prompt_id =
                self.send_command(json!({"type":"prompt","message":execution.input}), "prompt")?;
            turn.submitted = true;
            event(Event::Submitted)?;
            event(Event::Turn(&session))?;
            event(Event::Accepted)?;

            loop {
                let Some(frame) = self.process().poll(event)? else {
                    self.tools(&bridge, &validators, event, tool)?;
                    self.drain_approvals(&bridge, &mut turn, approvals.as_deref_mut())?;
                    if let Some(handler) = approvals.as_deref_mut() {
                        self.flush(&mut turn, handler, event)?;
                    }
                    continue;
                };
                if let Some(output) = self.frame(&frame, &prompt_id, &mut turn, event)? {
                    return Ok(output);
                }
                self.tools(&bridge, &validators, event, tool)?;
                self.drain_approvals(&bridge, &mut turn, approvals.as_deref_mut())?;
                if let Some(handler) = approvals.as_deref_mut() {
                    self.flush(&mut turn, handler, event)?;
                }
            }
        })();

        if let Err(error) = &result {
            let _ = event(Event::Stopping(error));
            if turn.submitted && !turn.terminal {
                self.abort(&mut turn, event);
            }
        }
        if let Some(process) = self.process.as_mut() {
            process.close_input();
        }
        result
    }

    fn tools(
        &mut self,
        bridge: &Bridge,
        validators: &crate::tools::Validators,
        event: &mut dyn FnMut(Event<'_>) -> Result<()>,
        tool: &mut dyn FnMut(&str, Value) -> Result<Value>,
    ) -> Result<()> {
        while let Ok(call) = bridge.calls.try_recv() {
            let id = self.next_id("agt");
            let result =
                crate::tools::call(&id, &call.name, call.arguments, validators, event, tool)?;
            let _ = call.reply.send(result);
        }
        Ok(())
    }

    fn drain_approvals<'h>(
        &mut self,
        bridge: &Bridge,
        turn: &mut Turn,
        mut approvals: Option<&mut (dyn ApprovalHandler + 'h)>,
    ) -> Result<()> {
        while let Ok(call) = bridge.approvals.try_recv() {
            let Some(handler) = approvals.as_deref_mut() else {
                let _ = call
                    .reply
                    .send(json!({"decision":"decline","reason":"approvals unavailable"}));
                continue;
            };
            let rpc_id = json!(self.next_id("pi-approval"));
            let request = ApprovalRequest {
                rpc_id,
                method: "pi/tool_call".into(),
                params: json!({"tool_name": call.tool_name, "input": call.input}),
                options: vec![
                    json!({"value":"accept","label":"批准本次"}),
                    json!({"value":"decline","label":"拒绝本次"}),
                    json!({"value":"cancel","label":"取消执行"}),
                ],
                item_context: None,
            };
            let host_id = handler.request(&request)?;
            turn.pending.push(Pending {
                request,
                host_id,
                reply: call.reply,
            });
        }
        Ok(())
    }

    fn flush(
        &mut self,
        turn: &mut Turn,
        handler: &mut dyn ApprovalHandler,
        event: &mut dyn FnMut(Event<'_>) -> Result<()>,
    ) -> Result<()> {
        let mut index = 0;
        while index < turn.pending.len() {
            let Some(decision) = handler.poll(&turn.pending[index].host_id)? else {
                index += 1;
                continue;
            };
            event(Event::Tick)?;
            let entry = turn.pending.remove(index);
            if !entry.request.options.iter().any(|o| o["value"] == decision) {
                bail!("approval decision not offered");
            }
            handler.delivery(&entry.host_id, DeliveryProgress::Sending)?;
            let payload = match decision.as_str() {
                Some("accept") => json!({"decision":"accept"}),
                Some("decline") => {
                    json!({"decision":"decline","reason":"tool call declined"})
                }
                _ => json!({"decision":"cancel","reason":"permission request canceled"}),
            };
            let _ = entry.reply.send(payload);
            handler.delivery(&entry.host_id, DeliveryProgress::Sent)?;
            if decision == "cancel" {
                return Err(
                    Failure::new(FailureCode::Interrupted, "permission request canceled").into(),
                );
            }
        }
        Ok(())
    }

    fn frame(
        &mut self,
        frame: &Value,
        prompt_id: &str,
        turn: &mut Turn,
        event: &mut dyn FnMut(Event<'_>) -> Result<()>,
    ) -> Result<Option<String>> {
        match frame["type"].as_str() {
            Some("response") if frame["id"].as_str() == Some(prompt_id) => {
                if frame["success"] == false {
                    turn.terminal = true;
                    event(Event::Settled("failed"))?;
                    return Err(Failure::new(
                        FailureCode::EngineFailed,
                        format!(
                            "Pi turn failed: {}",
                            frame["error"].as_str().unwrap_or("protocol error")
                        ),
                    )
                    .into());
                }
            }
            Some("message_update") => {
                let inner = &frame["assistantMessageEvent"];
                match inner["type"].as_str() {
                    Some("text_delta") => {
                        if let Some(delta) = inner["delta"].as_str() {
                            turn.text.push_str(delta);
                            event(Event::Text(delta))?;
                        }
                    }
                    Some("thinking_delta") => {
                        event(Event::Protocol)?;
                    }
                    _ => {}
                }
            }
            Some("tool_execution_start") => {
                let name = frame["toolName"].as_str().unwrap_or("tool");
                if !name.starts_with("framework_") {
                    let id = frame["toolCallId"].as_str().unwrap_or("unknown");
                    event(Event::ToolDetail { id, item: frame })?;
                    event(Event::Activity {
                        tool_name: Some(name),
                        id,
                        kind: kind(name),
                        status: "running",
                    })?;
                }
            }
            Some("tool_execution_end") => {
                let name = frame["toolName"].as_str().unwrap_or("tool");
                if !name.starts_with("framework_") {
                    let id = frame["toolCallId"].as_str().unwrap_or("unknown");
                    let failed = frame["isError"] == true;
                    event(Event::ToolDetail { id, item: frame })?;
                    event(Event::Activity {
                        tool_name: Some(name),
                        id,
                        kind: kind(name),
                        status: if failed { "failed" } else { "completed" },
                    })?;
                }
            }
            Some("agent_end") => {
                turn.terminal = true;
                let last_assistant = frame["messages"]
                    .as_array()
                    .and_then(|msgs| msgs.iter().rev().find(|m| m["role"] == "assistant"));
                if let Some(msg) = last_assistant {
                    match msg["stopReason"].as_str() {
                        Some("aborted") => {
                            event(Event::Settled("interrupted"))?;
                            return Err(
                                Failure::new(FailureCode::Interrupted, "Pi turn canceled").into()
                            );
                        }
                        Some("error") => {
                            event(Event::Settled("failed"))?;
                            return Err(Failure::new(
                                FailureCode::EngineFailed,
                                format!(
                                    "Pi turn failed: {}",
                                    msg["errorMessage"].as_str().unwrap_or("assistant error")
                                ),
                            )
                            .into());
                        }
                        _ => {}
                    }
                }
                if turn.text.trim().is_empty()
                    && let Some(msg) = last_assistant
                {
                    turn.text = extract_text(&msg["content"]);
                }
                event(Event::Settled("completed"))?;
                event(Event::Completed)?;
                if turn.text.trim().is_empty() {
                    return Err(Failure::new(
                        FailureCode::ResultMissing,
                        "Pi completed without a final response; task was not replayed",
                    )
                    .into());
                }
                return Ok(Some(std::mem::take(&mut turn.text)));
            }
            _ => {}
        }
        Ok(None)
    }

    fn abort(&mut self, turn: &mut Turn, event: &mut dyn FnMut(Event<'_>) -> Result<()>) {
        if event(Event::InterruptRequested).is_err() {
            return;
        }
        if self.send_command(json!({"type":"abort"}), "abort").is_err() {
            return;
        }
        self.process().deadline = Instant::now() + Duration::from_secs(2);
        while let Ok(frame) = self.process().receive(&mut |_| Ok(())) {
            if frame["type"] == "agent_end" {
                turn.terminal = true;
                let aborted = frame["messages"]
                    .as_array()
                    .and_then(|msgs| msgs.iter().rev().find(|m| m["role"] == "assistant"))
                    .and_then(|m| m["stopReason"].as_str())
                    == Some("aborted");
                let _ = event(Event::Settled(if aborted {
                    "interrupted"
                } else {
                    "completed"
                }));
                return;
            }
        }
    }
}

fn extract_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|b| (b["type"] == "text").then(|| b["text"].as_str()).flatten())
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

fn kind(name: &str) -> &'static str {
    match name {
        "bash" => "command",
        "edit" | "write" => "files",
        _ => "tool",
    }
}

pub(crate) fn test(harness: &HarnessConfig) -> Result<Value> {
    harness.validate()?;
    let output = Command::new(&harness.executable)
        .arg("--version")
        .current_dir(&harness.working_directory)
        .output()
        .context("cannot start Pi")?;
    let version = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if !output.status.success() || version.is_empty() {
        bail!("executable did not report a Pi version");
    }
    Ok(json!({"status":"connected","engine":crate::PI,"version":version,"inference":false}))
}

pub(crate) fn models(harness: &HarnessConfig) -> Result<Value> {
    harness.validate()?;
    let mut command = Command::new(&harness.executable);
    command
        .current_dir(&harness.working_directory)
        .args(["--mode", "rpc", "--no-session"]);
    let mut engine = Pi {
        process: Some(Lines::spawn(command, "Pi")?),
        next_id: 0,
    };
    let data = engine.call(
        json!({"type":"get_available_models"}),
        "models",
        &mut |_| Ok(()),
    )?;
    if let Some(process) = engine.process.as_mut() {
        process.close_input();
    }
    let efforts: Vec<Value> = ["off", "minimal", "low", "medium", "high", "xhigh"]
        .iter()
        .map(|e| json!({"reasoningEffort": e}))
        .collect();
    let models = data["models"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|m| {
            let id = m["id"].as_str()?;
            let provider = m["provider"].as_str();
            let model = match provider {
                Some(p) if !p.is_empty() && !id.contains('/') => format!("{p}/{id}"),
                _ => id.to_owned(),
            };
            let display = m["name"].as_str().unwrap_or(id);
            let reasoning = m["reasoning"] == true;
            let mut entry = json!({
                "model": model,
                "displayName": display,
                "supportedReasoningEfforts": if reasoning { efforts.clone() } else { Vec::new() },
            });
            if reasoning {
                entry["defaultReasoningEffort"] = json!("medium");
            }
            Some(entry)
        })
        .collect::<Vec<_>>();
    Ok(json!({"data": models}))
}

pub(crate) fn capabilities() -> Value {
    json!({
        "engine": crate::PI,
        "operations": ["models", "configure", "status", "interactive_approval"],
        "approval_requests": ["pi/tool_call"],
        "unsupported": ["rename", "compact", "skills", "mcp", "review", "diff", "fork", "import"]
    })
}
