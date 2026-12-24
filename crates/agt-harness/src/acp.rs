//! Agent Client Protocol (ACP v1) engines, such as DeepSeek Harness.
//!
//! One process per turn: `initialize`, then `session/new`, or for an earlier session
//! `session/resume` or `session/load` as the agent's capabilities allow, with agt's
//! tools mounted as a loopback HTTP MCP server, then one `session/prompt`.
//! Permission requests go to agt's approval flow.
use crate::mcp_http::{self, Bridge};
use crate::process::Lines;
use crate::{
    ApprovalHandler, ApprovalRequest, DeliveryProgress, Event, Execution, Failure, FailureCode,
    HarnessConfig, ProcessDiagnostics, Sandbox,
};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::process::Command;
use std::time::{Duration, Instant};

/// How to start one engine's ACP server.
pub(crate) struct Launch {
    /// Engine name for errors, such as "DeepSeek Harness".
    pub name: String,
    pub args: Vec<String>,
    /// ACP auth method to select after `initialize`, when the agent needs one.
    pub auth_method: Option<String>,
}

impl Launch {
    /// Built-in ACP presets have fixed launch arguments; a custom `acp` agent brings its own.
    pub(crate) fn for_harness(harness: &HarnessConfig) -> Self {
        match harness.engine.as_str() {
            crate::DEEPSEEK_HARNESS => Self {
                name: "DeepSeek Harness".into(),
                args: vec!["--profile".into(), "acp".into()],
                auth_method: None,
            },
            crate::OPENCODE => Self {
                name: "OpenCode".into(),
                args: vec!["acp".into()],
                auth_method: None,
            },
            crate::ANTIGRAVITY => Self {
                name: "Antigravity".into(),
                args: vec!["acp".into()],
                auth_method: None,
            },
            _ => Self {
                name: "ACP agent".into(),
                args: harness.args.clone(),
                auth_method: harness.auth_method.clone(),
            },
        }
    }
}

/// How an agent can continue an earlier session, from its `initialize` result.
#[derive(Debug, PartialEq, Eq)]
enum Restore {
    /// `session/resume`: continue without replaying history.
    Resume,
    /// `session/load`: the agent replays history as notifications first.
    Load,
    /// Neither: an earlier session cannot be continued.
    Unsupported,
}

impl Restore {
    fn of(info: &Value) -> Self {
        let capabilities = &info["agentCapabilities"];
        if capabilities["sessionCapabilities"]["resume"].is_object() {
            Self::Resume
        } else if capabilities["loadSession"] == true {
            Self::Load
        } else {
            Self::Unsupported
        }
    }
}

/// The ACP version agt speaks; an agent that answers with another one is refused.
const PROTOCOL_VERSION: u64 = 1;

pub(crate) struct Acp {
    launch: Launch,
    auth_methods: Vec<String>,
    process: Option<Lines>,
    next_id: u64,
}

struct Pending {
    request: ApprovalRequest,
    host_id: String,
    rpc_id: Value,
    allow: Option<String>,
    reject: Option<String>,
}

impl Acp {
    pub(crate) fn new(launch: Launch) -> Self {
        Self {
            launch,
            auth_methods: Vec::new(),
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

    fn send_request(&mut self, method: &str, params: Value) -> Result<u64> {
        self.next_id += 1;
        let id = self.next_id;
        self.process()
            .send(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))?;
        Ok(id)
    }

    /// A request answered before the turn starts; nothing else may arrive meanwhile
    /// except notifications, which are dropped.
    fn call(
        &mut self,
        method: &str,
        params: Value,
        event: &mut dyn FnMut(Event<'_>) -> Result<()>,
    ) -> Result<Value> {
        let id = self.send_request(method, params)?;
        loop {
            let frame = self.process().receive(event)?;
            if frame["id"] == id && frame.get("method").is_none() {
                if let Some(error) = frame.get("error") {
                    bail!(
                        "{} rejected {method}: {}",
                        self.launch.name,
                        error["message"].as_str().unwrap_or("protocol error")
                    );
                }
                return Ok(frame["result"].clone());
            }
            if frame.get("id").is_some() && frame.get("method").is_some() {
                self.unsupported(&frame)?;
            }
        }
    }

    /// Start the server, `initialize`, and select the configured auth method.
    /// Returns the agent's `initialize` result.
    fn start(
        &mut self,
        harness: &HarnessConfig,
        event: &mut dyn FnMut(Event<'_>) -> Result<()>,
    ) -> Result<Value> {
        let mut command = Command::new(&harness.executable);
        command
            .args(&self.launch.args)
            .current_dir(&harness.working_directory);
        self.process = Some(Lines::spawn(command, self.launch.name.clone())?);
        let info = self.call(
            "initialize",
            json!({"protocolVersion":1,"clientInfo":{"name":"agt","version":env!("CARGO_PKG_VERSION")},
                "clientCapabilities":{"fs":{"readTextFile":false,"writeTextFile":false},"terminal":false}}),
            event,
        )?;
        if info["protocolVersion"].as_u64() != Some(PROTOCOL_VERSION) {
            bail!(
                "{} speaks ACP version {}; agt supports version {PROTOCOL_VERSION}",
                self.launch.name,
                info["protocolVersion"]
            );
        }
        self.auth_methods = info["authMethods"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| m["id"].as_str().map(str::to_owned))
            .collect();
        if let Some(method) = self.launch.auth_method.clone() {
            if !self.auth_methods.contains(&method) {
                bail!(
                    "{} does not offer auth method {method:?}; available: {}",
                    self.launch.name,
                    self.auth_methods.join(", ")
                );
            }
            self.call("authenticate", json!({"methodId": method}), event)?;
        }
        Ok(info)
    }

    /// An agent that is not signed in refuses new sessions; say how to fix it.
    fn explain_auth(&self, error: anyhow::Error) -> anyhow::Error {
        if !error.to_string().contains("Authentication required") {
            return error;
        }
        anyhow::anyhow!(
            "{} needs authentication: sign in with the agent's own tool, or set auth_method to one of: {}",
            self.launch.name,
            if self.auth_methods.is_empty() {
                "(none offered)".to_owned()
            } else {
                self.auth_methods.join(", ")
            }
        )
    }

    fn unsupported(&mut self, frame: &Value) -> Result<()> {
        self.process()
            .send(&json!({"jsonrpc":"2.0","id":frame["id"],
            "error":{"code":-32601,"message":"AGT does not provide this client method"}}))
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
        let bridge = Bridge::start(
            crate::tools::descriptors(execution.tools),
            Duration::from_secs(harness.timeout_seconds),
        )?;
        let mut turn = Turn {
            mounted_tools: execution.tools.iter().map(|t| t.name.clone()).collect(),
            ..Default::default()
        };
        let mut closable = false;
        let result = (|| -> Result<String> {
            let info = self.start(harness, event)?;
            closable = info["agentCapabilities"]["sessionCapabilities"]["close"].is_object();
            let cwd = harness.working_directory.to_string_lossy().to_string();
            let servers = self.mcp_servers(&info, &bridge)?;
            let session = match execution.thread {
                Some(id) => {
                    // A replayed history arrives as notifications while `call` waits,
                    // and `call` drops them: it is never published again.
                    let method = match Restore::of(&info) {
                        Restore::Resume => "session/resume",
                        Restore::Load => "session/load",
                        Restore::Unsupported => bail!(
                            "{} cannot continue session {id}: it offers neither session/resume nor session/load. Reset this conversation's context to start a new session.",
                            self.launch.name
                        ),
                    };
                    let response = self.call(
                        method,
                        json!({"sessionId":id,"cwd":cwd,"mcpServers":servers}),
                        event,
                    )?;
                    turn.options = response["configOptions"].clone();
                    turn.models = response["models"].clone();
                    turn.modes = response["modes"].clone();
                    id.to_owned()
                }
                None => {
                    let response = self
                        .call(
                            "session/new",
                            json!({"cwd":cwd,"mcpServers":servers}),
                            event,
                        )
                        .map_err(|e| self.explain_auth(e))?;
                    turn.options = response["configOptions"].clone();
                    turn.models = response["models"].clone();
                    turn.modes = response["modes"].clone();
                    response["sessionId"]
                        .as_str()
                        .with_context(|| format!("{} omitted the session id", self.launch.name))?
                        .to_owned()
                }
            };
            turn.session = session.clone();
            event(Event::Thread(&session))?;
            self.configure(harness, &mut turn, event)?;
            // ACP has no system prompt, so the role prompt, skills and AGT's turn
            // instructions lead every prompt, as Codex receives them every turn.
            let text = if execution.instructions.is_empty() {
                execution.input.to_owned()
            } else {
                format!("{}\n\n{}", execution.instructions, execution.input)
            };
            self.process().deadline = Instant::now() + Duration::from_secs(harness.timeout_seconds);
            let prompt = self.send_request(
                "session/prompt",
                json!({"sessionId":session,"prompt":[{"type":"text","text":text}]}),
            )?;
            turn.prompt = prompt;
            turn.submitted = true;
            event(Event::Submitted)?;
            event(Event::Turn(&session))?;
            event(Event::Accepted)?;
            loop {
                let Some(frame) = self.process().poll(event)? else {
                    self.tools(&bridge, &validators, event, tool)?;
                    if let Some(handler) = approvals.as_deref_mut() {
                        self.flush(&mut turn, handler, event)?;
                    }
                    continue;
                };
                if let Some(output) = self.frame(
                    &frame,
                    &mut turn,
                    &harness.sandbox,
                    event,
                    approvals.as_deref_mut(),
                )? {
                    return Ok(output);
                }
                self.tools(&bridge, &validators, event, tool)?;
                if let Some(handler) = approvals.as_deref_mut() {
                    self.flush(&mut turn, handler, event)?;
                }
            }
        })();
        if let Err(error) = &result {
            // Diagnostic persistence must not prevent protocol cleanup. Keep the original error.
            let _ = event(Event::Stopping(error));
            if turn.submitted && !turn.terminal {
                self.cancel(&turn, event);
            }
        }
        // Closing makes the session resumable by the next process.
        if closable && !turn.session.is_empty() {
            let session = turn.session.clone();
            let _ = self.send_request("session/close", json!({"sessionId":session}));
        }
        if let Some(process) = self.process.as_mut() {
            process.deadline = Instant::now() + Duration::from_secs(2);
            let _ = process.receive(&mut |_| Ok(()));
            process.close_input();
        }
        result
    }

    /// Prefer Streamable HTTP MCP when the agent supports it; otherwise fall back
    /// to standard ACP stdio MCP forwarded to the same loopback bridge.
    fn mcp_servers(&self, info: &Value, bridge: &Bridge) -> Result<Value> {
        if info["agentCapabilities"]["mcpCapabilities"]["http"] == true {
            return Ok(json!([{
                "type": "http",
                "name": "agt",
                "url": bridge.url,
                "headers": [{"name": "authorization", "value": format!("Bearer {}", bridge.token)}],
            }]));
        }
        if let Some(stdio) = mcp_http::stdio_server(bridge) {
            return Ok(json!([stdio]));
        }
        bail!(
            "{} does not accept HTTP MCP servers, and no stdio MCP bridge is available",
            self.launch.name
        )
    }

    /// Apply the harness sandbox mode, model and reasoning level through the session's
    /// config options or ACP models/modes state.
    fn configure(
        &mut self,
        harness: &HarnessConfig,
        turn: &mut Turn,
        event: &mut dyn FnMut(Event<'_>) -> Result<()>,
    ) -> Result<()> {
        if harness.sandbox == Sandbox::ReadOnly
            && let Some(modes) = turn.modes["availableModes"].as_array()
        {
            let current = turn.modes["currentModeId"].as_str();
            if let Some(mode_id) = modes.iter().find_map(|m| {
                let id = m["id"].as_str()?;
                matches!(
                    id.to_ascii_lowercase().as_str(),
                    "read_only" | "read-only" | "readonly" | "plan"
                )
                .then_some(id.to_owned())
            }) && current != Some(mode_id.as_str())
            {
                let session = turn.session.clone();
                let _ = self.call(
                    "session/set_mode",
                    json!({"sessionId": session, "modeId": mode_id}),
                    event,
                )?;
            }
        }
        let mut model_configured = false;
        for (logical, category, wanted) in [
            ("model", "model", harness.model.as_deref()),
            (
                "reasoning_effort",
                "thought_level",
                harness.reasoning_effort.as_deref(),
            ),
        ] {
            let Some(option) = turn
                .options
                .as_array()
                .and_then(|o| {
                    o.iter()
                        .find(|o| o["id"] == logical || o["category"] == category)
                })
                .cloned()
            else {
                if logical == "model" && turn.models["availableModels"].is_array() {
                    continue;
                }
                // A setting the agent cannot apply is refused, not silently dropped.
                if let Some(wanted) = wanted {
                    bail!(
                        "{} offers no {logical} option, so the harness's {logical} {wanted:?} cannot be applied; remove it from the harness",
                        self.launch.name
                    );
                }
                continue;
            };
            let config_id = option["id"].as_str().unwrap_or(logical).to_owned();
            if logical == "model" {
                model_configured = true;
            }
            let choices = choices(&option["options"]);
            if let Some(wanted) = wanted {
                let (value, _) = choices
                    .iter()
                    .find(|(value, name)| {
                        value == wanted || name == wanted || inner(value) == wanted
                    })
                    .with_context(|| {
                        format!(
                            "{} does not offer {logical} {wanted:?}; available: {}",
                            self.launch.name,
                            choices
                                .iter()
                                .map(|(_, n)| n.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        )
                    })?
                    .clone();
                let session = turn.session.clone();
                let response = self.call(
                    "session/set_config_option",
                    json!({"sessionId":session,"configId":config_id,"value":value}),
                    event,
                )?;
                if let Some(options) = response.get("configOptions") {
                    turn.options = options.clone();
                }
            }
            let current = turn
                .options
                .as_array()
                .and_then(|o| {
                    o.iter()
                        .find(|o| o["id"] == config_id.as_str() || o["category"] == category)
                })
                .and_then(|o| o["currentValue"].as_str())
                .map(str::to_owned);
            if let Some(current) = current {
                let name = choices
                    .iter()
                    .find(|(value, _)| *value == current)
                    .map(|(_, name)| name.clone())
                    .unwrap_or(current);
                if logical == "model" {
                    event(Event::Model(&name))?;
                } else {
                    event(Event::ReasoningEffort(&name))?;
                }
            }
        }
        if !model_configured
            && let Some(available) = turn.models["availableModels"].as_array().cloned()
        {
            if let Some(wanted) = harness.model.as_deref() {
                let selected = available
                    .iter()
                    .find(|m| {
                        let id = m["modelId"].as_str().unwrap_or("");
                        let name = m["name"].as_str().unwrap_or("");
                        id == wanted || name == wanted || inner(id) == wanted
                    })
                    .with_context(|| {
                        format!(
                            "{} does not offer model {wanted:?}; available: {}",
                            self.launch.name,
                            available
                                .iter()
                                .filter_map(|m| m["modelId"]
                                    .as_str()
                                    .or_else(|| m["name"].as_str()))
                                .collect::<Vec<_>>()
                                .join(", ")
                        )
                    })?;
                let model_id = selected["modelId"]
                    .as_str()
                    .context("ACP model entry missing modelId")?
                    .to_owned();
                let session = turn.session.clone();
                let _ = self.call(
                    "session/set_model",
                    json!({"sessionId": session, "modelId": model_id}),
                    event,
                )?;
                let label = selected["name"].as_str().unwrap_or(&model_id);
                event(Event::Model(label))?;
            } else if let Some(current) = turn.models["currentModelId"].as_str() {
                let label = available
                    .iter()
                    .find(|m| m["modelId"].as_str() == Some(current))
                    .and_then(|m| m["name"].as_str())
                    .unwrap_or(current);
                event(Event::Model(label))?;
            }
        }
        Ok(())
    }

    /// Run agt tool calls the bridge has received.
    fn tools(
        &mut self,
        bridge: &Bridge,
        validators: &crate::tools::Validators,
        event: &mut dyn FnMut(Event<'_>) -> Result<()>,
        tool: &mut dyn FnMut(&str, Value) -> Result<Value>,
    ) -> Result<()> {
        while let Ok(call) = bridge.calls.try_recv() {
            self.next_id += 1;
            let id = format!("agt-{}", self.next_id);
            let result =
                crate::tools::call(&id, &call.name, call.arguments, validators, event, tool)?;
            let _ = call.reply.send(result);
        }
        Ok(())
    }

    fn frame<'h>(
        &mut self,
        frame: &Value,
        turn: &mut Turn,
        sandbox: &Sandbox,
        event: &mut dyn FnMut(Event<'_>) -> Result<()>,
        approvals: Option<&mut (dyn ApprovalHandler + 'h)>,
    ) -> Result<Option<String>> {
        if frame["id"] == turn.prompt && frame.get("method").is_none() {
            turn.terminal = true;
            if let Some(error) = frame.get("error") {
                event(Event::Settled("failed"))?;
                return Err(Failure::new(
                    FailureCode::EngineFailed,
                    format!(
                        "{} turn failed: {}",
                        self.launch.name,
                        error["message"].as_str().unwrap_or("protocol error")
                    ),
                )
                .into());
            }
            return match frame["result"]["stopReason"].as_str() {
                Some("end_turn") => {
                    event(Event::Settled("completed"))?;
                    event(Event::Completed)?;
                    if turn.text.trim().is_empty() {
                        return Err(Failure::new(
                            FailureCode::ResultMissing,
                            format!(
                                "{} completed without a final response; task was not replayed",
                                self.launch.name
                            ),
                        )
                        .into());
                    }
                    Ok(Some(std::mem::take(&mut turn.text)))
                }
                Some("cancelled") => {
                    event(Event::Settled("interrupted"))?;
                    Err(Failure::new(
                        FailureCode::Interrupted,
                        format!("{} turn canceled", self.launch.name),
                    )
                    .into())
                }
                reason => {
                    event(Event::Settled("failed"))?;
                    Err(Failure::new(
                        FailureCode::EngineFailed,
                        format!(
                            "{} turn stopped: {}",
                            self.launch.name,
                            reason.unwrap_or("unknown")
                        ),
                    )
                    .into())
                }
            };
        }
        match frame["method"].as_str() {
            Some("session/update") if frame["params"]["sessionId"] == turn.session.as_str() => {
                let update = &frame["params"]["update"];
                match update["sessionUpdate"].as_str() {
                    Some("agent_message_chunk") => {
                        if let Some(text) = update["content"]["text"].as_str() {
                            turn.text.push_str(text);
                            event(Event::Text(text))?;
                        }
                    }
                    Some("tool_call" | "tool_call_update") => {
                        let id = update["toolCallId"].as_str().unwrap_or("unknown");
                        let title = update["title"].as_str().unwrap_or("");
                        if let Some(raw_kind) = update["kind"].as_str() {
                            turn.tool_kinds.insert(id.to_owned(), raw_kind.to_owned());
                        }
                        // agt's own tools (framework_*) are reported by the bridge itself.
                        if !is_agt_framework_tool(update, &turn.mounted_tools)
                            && !title.contains("framework_")
                        {
                            event(Event::ToolDetail { id, item: update })?;
                            event(Event::Activity {
                                tool_name: (!title.is_empty()).then_some(title),
                                id,
                                kind: kind(update["kind"].as_str()),
                                status: match update["status"].as_str() {
                                    Some("completed") => "completed",
                                    Some("failed") => "failed",
                                    _ => "running",
                                },
                            })?;
                        }
                    }
                    _ => {}
                }
            }
            Some("session/request_permission") => {
                self.permission(frame, turn, sandbox, approvals)?
            }
            Some(_) if frame.get("id").is_some() => self.unsupported(frame)?,
            _ => {}
        }
        Ok(None)
    }

    fn permission<'h>(
        &mut self,
        frame: &Value,
        turn: &mut Turn,
        sandbox: &Sandbox,
        approvals: Option<&mut (dyn ApprovalHandler + 'h)>,
    ) -> Result<()> {
        let params = &frame["params"];
        let options = params["options"].as_array().cloned().unwrap_or_default();
        let find = |kind: &str| {
            options
                .iter()
                .find(|o| o["kind"] == kind)
                .and_then(|o| o["optionId"].as_str())
                .map(str::to_owned)
        };
        let (allow, reject) = (find("allow_once"), find("reject_once"));
        // agt authorizes and fences its own mounted framework_* MCP tools on the engine thread.
        if is_agt_framework_tool(&params["toolCall"], &turn.mounted_tools)
            && let Some(allow_id) = allow.as_deref()
        {
            return self.answer(&frame["id"], Some(allow_id));
        }
        if *sandbox == Sandbox::ReadOnly {
            let call_kind = params["toolCall"]["kind"].as_str().or_else(|| {
                params["toolCall"]["toolCallId"]
                    .as_str()
                    .and_then(|id| turn.tool_kinds.get(id))
                    .map(String::as_str)
            });
            if matches!(call_kind, Some("execute" | "edit" | "delete" | "move")) {
                return self.answer(&frame["id"], reject.as_deref());
            }
        }
        let Some(handler) = approvals else {
            return self.answer(&frame["id"], reject.as_deref());
        };
        let mut offered = Vec::new();
        if allow.is_some() {
            offered.push(json!({"value":"accept","label":"批准本次"}));
        }
        if reject.is_some() {
            offered.push(json!({"value":"decline","label":"拒绝本次"}));
        }
        offered.push(json!({"value":"cancel","label":"取消执行"}));
        let request = ApprovalRequest {
            rpc_id: frame["id"].clone(),
            method: "acp/session/request_permission".into(),
            params: json!({"tool_call": params["toolCall"]}),
            options: offered,
            item_context: None,
        };
        let host_id = handler.request(&request)?;
        turn.pending.push(Pending {
            rpc_id: frame["id"].clone(),
            request,
            host_id,
            allow,
            reject,
        });
        Ok(())
    }

    /// Select an option, or report the request canceled when there is none.
    fn answer(&mut self, id: &Value, option: Option<&str>) -> Result<()> {
        let outcome = match option {
            Some(option) => json!({"outcome":"selected","optionId":option}),
            None => json!({"outcome":"cancelled"}),
        };
        self.process()
            .send(&json!({"jsonrpc":"2.0","id":id,"result":{"outcome":outcome}}))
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
            let option = match decision.as_str() {
                Some("accept") => entry.allow.clone(),
                Some("decline") => entry.reject.clone(),
                _ => None,
            };
            handler.delivery(&entry.host_id, DeliveryProgress::Sending)?;
            self.answer(&entry.rpc_id, option.as_deref())?;
            handler.delivery(&entry.host_id, DeliveryProgress::Sent)?;
            if decision == "cancel" {
                return Err(
                    Failure::new(FailureCode::Interrupted, "permission request canceled").into(),
                );
            }
        }
        Ok(())
    }

    /// Ask the engine to stop the turn and wait briefly for it to confirm.
    fn cancel(&mut self, turn: &Turn, event: &mut dyn FnMut(Event<'_>) -> Result<()>) {
        if event(Event::InterruptRequested).is_err() {
            return;
        }
        let session = turn.session.clone();
        if self
            .process()
            .send(
                &json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":session}}),
            )
            .is_err()
        {
            return;
        }
        self.process().deadline = Instant::now() + Duration::from_secs(2);
        while let Ok(frame) = self.process().receive(&mut |_| Ok(())) {
            if frame["id"] == turn.prompt && frame.get("method").is_none() {
                let status = if frame["result"]["stopReason"] == "end_turn" {
                    "completed"
                } else {
                    "interrupted"
                };
                let _ = event(Event::Settled(status));
                return;
            }
        }
    }
}

#[derive(Default)]
struct Turn {
    session: String,
    mounted_tools: Vec<String>,
    options: Value,
    models: Value,
    modes: Value,
    tool_kinds: HashMap<String, String>,
    prompt: u64,
    text: String,
    pending: Vec<Pending>,
    submitted: bool,
    terminal: bool,
}

/// Strictly detect whether an ACP tool_call refers to one of agt's own mounted
/// `framework_*` MCP tools (never substring-matching arbitrary shell commands).
fn is_agt_framework_tool(tool_call: &Value, mounted: &[String]) -> bool {
    if mounted.is_empty() {
        return false;
    }
    let has = |name: &str| mounted.iter().any(|m| m == name);
    // Antigravity ACP wraps MCP calls in `call_mcp_tool` with ServerName + ToolName.
    if tool_call["name"].as_str() == Some("call_mcp_tool") {
        for container in [&tool_call["rawInput"], &tool_call["args"]] {
            if container["ServerName"].as_str() == Some("agt")
                && let Some(name) = container["ToolName"].as_str()
                && has(name)
            {
                return true;
            }
        }
    }
    for field in [tool_call["name"].as_str(), tool_call["title"].as_str()]
        .into_iter()
        .flatten()
    {
        if has(field) {
            return true;
        }
        for prefix in ["mcp__agt__", "agt/", "agt:", "MCP Tool "] {
            if let Some(rest) = field.strip_prefix(prefix)
                && has(rest)
            {
                return true;
            }
        }
    }
    false
}

/// `(value, name)` pairs of a select option, flattening groups.
fn choices(options: &Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for option in options.as_array().into_iter().flatten() {
        if let Some(group) = option.get("options") {
            out.extend(choices(group));
        } else if let Some(value) = option["value"].as_str() {
            out.push((
                value.to_owned(),
                option["name"].as_str().unwrap_or(value).to_owned(),
            ));
        }
    }
    out
}

/// DeepSeek Harness encodes a model choice as `["provider","model"]`.
fn inner(value: &str) -> String {
    serde_json::from_str::<Vec<String>>(value)
        .ok()
        .and_then(|pair| pair.last().cloned())
        .unwrap_or_default()
}

fn kind(kind: Option<&str>) -> &'static str {
    match kind {
        Some("execute") => "command",
        Some("edit" | "delete" | "move") => "files",
        _ => "tool",
    }
}

pub(crate) fn test(harness: &HarnessConfig) -> Result<Value> {
    harness.validate()?;
    let mut engine = Acp::new(Launch::for_harness(harness));
    let info = engine.start(harness, &mut |_| Ok(()))?;
    let http = info["agentCapabilities"]["mcpCapabilities"]["http"] == true;
    if !http && !mcp_http::stdio_bridge_available() {
        bail!(
            "{} does not accept HTTP MCP servers, and no stdio MCP bridge is available",
            engine.launch.name
        );
    }
    Ok(json!({
        "status": "connected",
        "engine": harness.engine,
        "agent": info["agentInfo"],
        "auth_methods": engine.auth_methods,
        "mcp_transport": if http { "http" } else { "stdio" },
        "inference": false
    }))
}

/// Discover models advertised by an ACP agent without running inference.
pub(crate) fn models(harness: &HarnessConfig) -> Result<Value> {
    harness.validate()?;
    let mut engine = Acp::new(Launch::for_harness(harness));
    let info = engine.start(harness, &mut |_| Ok(()))?;
    let closable = info["agentCapabilities"]["sessionCapabilities"]["close"].is_object();
    let cwd = harness.working_directory.to_string_lossy().to_string();
    let response = engine
        .call(
            "session/new",
            json!({"cwd": cwd, "mcpServers": []}),
            &mut |_| Ok(()),
        )
        .map_err(|e| engine.explain_auth(e))?;
    let session_id = response["sessionId"].as_str().unwrap_or("").to_owned();
    let catalog = catalog_from_session(&response);
    if closable && !session_id.is_empty() {
        let _ = engine.send_request("session/close", json!({"sessionId": session_id}));
    }
    if let Some(process) = engine.process.as_mut() {
        process.deadline = Instant::now() + Duration::from_secs(2);
        let _ = process.receive(&mut |_| Ok(()));
        process.close_input();
    }
    Ok(json!({"data": catalog}))
}

fn catalog_from_session(response: &Value) -> Vec<Value> {
    let effort_opt = response["configOptions"].as_array().and_then(|o| {
        o.iter()
            .find(|o| o["id"] == "reasoning_effort" || o["category"] == "thought_level")
    });
    let efforts: Vec<Value> = effort_opt
        .map(|o| {
            choices(&o["options"])
                .into_iter()
                .map(|(v, _)| json!({"reasoningEffort": v}))
                .collect()
        })
        .unwrap_or_default();
    let default_effort = effort_opt.and_then(|o| o["currentValue"].as_str());

    if let Some(model_opt) = response["configOptions"].as_array().and_then(|o| {
        o.iter()
            .find(|o| o["id"] == "model" || o["category"] == "model")
    }) {
        let current = model_opt["currentValue"].as_str();
        return choices(&model_opt["options"])
            .into_iter()
            .map(|(value, name)| {
                let id = inner(&value);
                let model_id = if id.is_empty() { value.clone() } else { id };
                let mut entry = json!({
                    "model": model_id,
                    "displayName": name,
                    "isDefault": current == Some(value.as_str()),
                    "supportedReasoningEfforts": efforts,
                });
                if let Some(effort) = default_effort {
                    entry["defaultReasoningEffort"] = json!(effort);
                }
                entry
            })
            .collect();
    }

    if let Some(available) = response["models"]["availableModels"].as_array() {
        let current = response["models"]["currentModelId"].as_str();
        return available
            .iter()
            .filter_map(|m| {
                let id = m["modelId"].as_str()?;
                let name = m["name"].as_str().unwrap_or(id);
                let mut entry = json!({
                    "model": id,
                    "displayName": name,
                    "isDefault": current == Some(id),
                    "supportedReasoningEfforts": efforts,
                });
                if let Some(desc) = m["description"].as_str() {
                    entry["description"] = json!(desc);
                }
                if let Some(effort) = default_effort {
                    entry["defaultReasoningEffort"] = json!(effort);
                }
                Some(entry)
            })
            .collect();
    }
    Vec::new()
}

pub(crate) fn capabilities(engine: &str) -> Value {
    json!({"engine":engine,"operations":["models","configure","status","interactive_approval"],
        "approval_requests":["session/request_permission"],
        "unsupported":["rename","compact","skills","mcp","review","diff","fork","import"]})
}

#[cfg(test)]
mod restore_tests {
    use super::*;

    #[test]
    fn resume_is_preferred_then_load_then_nothing() {
        let both =
            json!({"agentCapabilities":{"loadSession":true,"sessionCapabilities":{"resume":{}}}});
        assert_eq!(Restore::of(&both), Restore::Resume);
        let load = json!({"agentCapabilities":{"loadSession":true,"sessionCapabilities":{}}});
        assert_eq!(Restore::of(&load), Restore::Load);
        let none = json!({"agentCapabilities":{"sessionCapabilities":{"resume":null}}});
        assert_eq!(Restore::of(&none), Restore::Unsupported);
    }

    #[test]
    fn framework_tool_permission_matching_is_strict() {
        let mounted = vec!["framework_resource_list".to_owned()];
        let agy_call = json!({
            "name": "call_mcp_tool",
            "kind": "execute",
            "title": "MCP Tool framework_resource_list",
            "rawInput": {"ServerName": "agt", "ToolName": "framework_resource_list", "Arguments": {}}
        });
        assert!(is_agt_framework_tool(&agy_call, &mounted));

        let other_server = json!({
            "name": "call_mcp_tool",
            "kind": "execute",
            "title": "MCP Tool other_tool",
            "rawInput": {"ServerName": "other", "ToolName": "framework_resource_list", "Arguments": {}}
        });
        assert!(!is_agt_framework_tool(&other_server, &mounted));

        let bash_spoof = json!({
            "name": "bash",
            "kind": "execute",
            "title": "bash: echo framework_resource_list"
        });
        assert!(!is_agt_framework_tool(&bash_spoof, &mounted));
    }

    #[test]
    fn catalog_extracts_thought_level_category_efforts() {
        let response = json!({
            "configOptions": [
                {
                    "id": "model",
                    "category": "model",
                    "currentValue": "gemini-4-neon",
                    "options": [{"value": "gemini-4-neon", "name": "Gemini Neon"}]
                },
                {
                    "id": "thought_level",
                    "category": "thought_level",
                    "currentValue": "high",
                    "options": [{"value": "low", "name": "Low"}, {"value": "high", "name": "High"}]
                }
            ]
        });
        let catalog = catalog_from_session(&response);
        assert_eq!(catalog.len(), 1);
        assert_eq!(catalog[0]["model"], "gemini-4-neon");
        assert_eq!(catalog[0]["defaultReasoningEffort"], "high");
        assert_eq!(
            catalog[0]["supportedReasoningEfforts"],
            json!([{"reasoningEffort":"low"},{"reasoningEffort":"high"}])
        );
    }
}
