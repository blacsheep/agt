//! AGT framework tool and mounted MCP proxy policy/audit stages; the engine owns its internal tools.
use super::*;
use agt_service::ToolService;

#[derive(Default)]
pub(super) struct ToolState {
    pub(super) failures: u32,
    pub(super) awaiting: bool,
    pub(super) stopped: Option<RuntimeError>,
    mcp_seq: u64,
}
pub(super) struct ToolBridge<'a> {
    pub(super) home: &'a Path,
    pub(super) task: Option<&'a ScheduledTask>,
    pub(super) service: Option<&'a ToolService>,
    pub(super) mcps: Option<&'a mut mcp::McpGateway>,
    pub(super) permissions: Option<&'a mut crate::permission::PermissionLoop>,
    pub(super) token: &'a CancellationToken,
    pub(super) check: &'a dyn Fn() -> Result<()>,
    pub(super) audit_record: &'a RunRecord,
    pub(super) store: &'a RunStore,
    pub(super) current_chat: Option<String>,
    pub(super) state: ToolState,
    pub(super) stopped: &'a std::cell::Cell<Option<crate::StopCode>>,
    pub(super) deadline: std::time::Instant,
}
impl ToolBridge<'_> {
    fn record_stop(&mut self, err: anyhow::Error) -> anyhow::Error {
        if let Some(runtime) = err.downcast_ref::<RuntimeError>()
            && matches!(runtime, RuntimeError::Canceled | RuntimeError::Stopped(_))
        {
            let code = match runtime {
                RuntimeError::Stopped(code) => *code,
                _ => crate::StopCode::CancellationRequested,
            };
            if self.stopped.get().is_none() {
                self.stopped.set(Some(code));
            }
            self.state.stopped.get_or_insert_with(|| match runtime {
                RuntimeError::Stopped(code) => RuntimeError::Stopped(*code),
                _ => RuntimeError::Canceled,
            });
        }
        err
    }
    fn check_active(&mut self) -> anyhow::Result<()> {
        if let Some(stopped) = &self.state.stopped {
            return Err(match stopped {
                RuntimeError::Stopped(code) => RuntimeError::Stopped(*code),
                _ => RuntimeError::Canceled,
            }
            .into());
        }
        if let Some(code) = self.stopped.get() {
            let err = RuntimeError::Stopped(code);
            return Err(self.record_stop(err.into()));
        }
        if std::time::Instant::now() >= self.deadline {
            let err = RuntimeError::Stopped(crate::StopCode::HarnessTimeout);
            return Err(self.record_stop(err.into()));
        }
        if let Err(err) = (self.check)() {
            let err = self.record_stop(err.into());
            return Err(err);
        }
        // Re-check deadline after `self.check()` since scheduled task guards can wait on a SQLite lock.
        if std::time::Instant::now() >= self.deadline {
            let err = RuntimeError::Stopped(crate::StopCode::HarnessTimeout);
            return Err(self.record_stop(err.into()));
        }
        Ok(())
    }
    pub(super) fn call(&mut self, name: &str, args: Value) -> anyhow::Result<Value> {
        self.check_active()?;
        if self.mcps.as_ref().is_some_and(|m| m.contains(name)) {
            return self.call_mcp(name, args);
        }
        let (service, name) = self.prepare_tool_call(name, &args)?;
        let tool_call = self.before_tool_call(name, &args)?;
        self.store.save_tool_detail(
            &tool_call.run_id,
            &format!("call:{}", tool_call.id),
            &[("arguments", &args)],
        )?;
        let (result, diagnostic) = self.execute_tool_call(service, name, args);
        self.after_tool_call(name, tool_call, result, diagnostic)
    }
    fn call_mcp(&mut self, alias: &str, args: Value) -> anyhow::Result<Value> {
        if self.state.awaiting {
            anyhow::bail!("Wait registered. End this turn now; do not call further tools.");
        }
        self.state.mcp_seq += 1;
        let call_id = format!("mcp-{}", self.state.mcp_seq);
        let label = self
            .mcps
            .as_ref()
            .and_then(|m| m.label(alias))
            .map(str::to_owned);
        let mut tool_record = crate::CallRecord::new(
            self.audit_record,
            Some(alias),
            crate::audit::argument_summary(&args, &[]),
        )
        .with_public_context(&args);
        tool_record.kind = "mcp".into();
        tool_record.public_label = label;
        let validation = self.mcps.as_ref().unwrap().validate(alias, &args);
        if let Err(err) = validation {
            let tool_call = self.store.start_call(tool_record)?;
            let output = json!({"error": err});
            return self.after_tool_call_mcp(alias, tool_call, Ok(output), Some(err), None);
        }
        let read_only = self.mcps.as_ref().unwrap().is_read_only(alias);
        if !read_only {
            let permissions = self
                .permissions
                .as_mut()
                .ok_or_else(|| anyhow::anyhow!("permission loop unavailable for MCP call"))?;
            let scope = crate::approval::Scope::new(self.audit_record, self.task);
            let deadline = self.deadline;
            let stopped_cell = self.stopped;
            let base_check = self.check;
            let check_with_deadline = || {
                if let Some(code) = stopped_cell.get() {
                    return Err(RuntimeError::Stopped(code));
                }
                if std::time::Instant::now() >= deadline {
                    stopped_cell.set(Some(crate::StopCode::HarnessTimeout));
                    return Err(RuntimeError::Stopped(crate::StopCode::HarnessTimeout));
                }
                base_check()
            };
            let auth = permissions.authorize(
                crate::permission::Request {
                    scope: &scope,
                    call: &call_id,
                    tool: alias,
                    agent: &self.audit_record.request.agent,
                    owner_engine: self
                        .audit_record
                        .execution
                        .as_ref()
                        .and_then(|e| e["engine"].as_str())
                        .unwrap_or("harness"),
                    arguments: &args,
                    input: &self.audit_record.request.input,
                },
                self.token,
                &check_with_deadline,
            );
            let (allowed, _) = match auth {
                Ok(value) => value,
                Err(err) => {
                    let err = self.record_stop(err.into());
                    let tool_call = self.store.start_call(tool_record)?;
                    let runtime = match err.downcast_ref::<RuntimeError>() {
                        Some(RuntimeError::Stopped(code)) => RuntimeError::Stopped(*code),
                        Some(RuntimeError::Canceled) => RuntimeError::Canceled,
                        _ => error(err),
                    };
                    return self.after_tool_call_mcp(alias, tool_call, Err(runtime), None, None);
                }
            };
            if !allowed {
                let tool_call = self.store.start_call(tool_record)?;
                self.store.save_tool_detail(
                    &tool_call.run_id,
                    &format!("call:{}", tool_call.id),
                    &[("arguments", &args)],
                )?;
                let denial = RuntimeError::Tool(
                    "Permission denied. This tool was not executed. Do not repeat the same request without new authorization.".into(),
                );
                return self.after_tool_call_mcp(alias, tool_call, Err(denial), None, None);
            }
        }
        let tool_call = self.store.start_call(tool_record)?;
        self.store.save_tool_detail(
            &tool_call.run_id,
            &format!("call:{}", tool_call.id),
            &[("arguments", &args)],
        )?;
        // Re-check deadline right before sending the MCP request in case audit persistence waited on a SQLite lock.
        if let Err(err) = self.check_active() {
            let runtime = match err.downcast_ref::<RuntimeError>() {
                Some(RuntimeError::Stopped(code)) => RuntimeError::Stopped(*code),
                Some(RuntimeError::Canceled) => RuntimeError::Canceled,
                _ => error(err),
            };
            return self.after_tool_call_mcp(alias, tool_call, Err(runtime), None, None);
        }
        let result = self.mcps.as_mut().unwrap().call(alias, args, self.token);
        let diagnostic = result.as_ref().err().and_then(RuntimeError::diagnostic);
        if let Err(RuntimeError::Canceled) = &result {
            if self.stopped.get().is_none() {
                self.stopped
                    .set(Some(crate::StopCode::CancellationRequested));
            }
            self.state.stopped.get_or_insert(RuntimeError::Canceled);
        } else if let Err(RuntimeError::Stopped(code)) = &result {
            if self.stopped.get().is_none() {
                self.stopped.set(Some(*code));
            }
            self.state
                .stopped
                .get_or_insert(RuntimeError::Stopped(*code));
        }
        let business_error = result
            .as_ref()
            .ok()
            .filter(|v| v["is_error"] == true)
            .map(|_| {
                json!({
                    "code": "mcp_tool_error",
                    "message": "External MCP tool reported an error; inspect its result before retrying."
                })
            });
        self.after_tool_call_mcp(alias, tool_call, result, business_error, diagnostic)
    }
    fn after_tool_call_mcp(
        &mut self,
        _name: &str,
        mut tool_call: crate::CallRecord,
        result: Result<Value>,
        logical_error: Option<Value>,
        diagnostic: Option<String>,
    ) -> anyhow::Result<Value> {
        let has_logical_error = logical_error.is_some();
        let failed = result.is_err() || has_logical_error;
        let state = if matches!(
            result,
            Err(RuntimeError::Canceled | RuntimeError::Stopped(_))
        ) {
            self.state.failures += 1;
            crate::CallState::Canceled
        } else if failed {
            self.state.failures += 1;
            crate::CallState::Failed
        } else {
            crate::CallState::Succeeded
        };
        if let Ok(value) = &result
            && !has_logical_error
        {
            tool_call.summarize_result(value);
        }
        let error_value = result
            .as_ref()
            .err()
            .map(crate::audit::runtime_error)
            .or(logical_error);
        tool_call.finish(state, error_value);
        let output = match &result {
            Ok(value) => value.clone(),
            Err(error) => crate::audit::runtime_error(error),
        };
        let diagnostic = diagnostic.map(Value::String);
        let mut fields = vec![("output", &output)];
        fields.extend(diagnostic.as_ref().map(|d| ("diagnostic", d)));
        self.store.save_tool_detail(
            &tool_call.run_id,
            &format!("call:{}", tool_call.id),
            &fields,
        )?;
        self.store.finish_call(&tool_call)?;
        match result {
            Ok(value) if has_logical_error => Err(anyhow::anyhow!("{value}")),
            Ok(value) => Ok(value),
            Err(err) => Err(err.into()),
        }
    }
    fn prepare_tool_call<'a>(
        &self,
        name: &'a str,
        args: &Value,
    ) -> anyhow::Result<(&ToolService, &'a str)> {
        let service = self.service;
        let current_chat = &self.current_chat;
        (self.check)()?;
        if self.state.awaiting {
            anyhow::bail!("Wait registered. End this turn now; do not call further tools.");
        }
        let service = service.ok_or_else(|| anyhow::anyhow!("framework tools unavailable"))?;
        let name = name
            .strip_prefix("framework_")
            .ok_or_else(|| anyhow::anyhow!("unknown framework tool"))?;
        if name == "message_send"
            && current_chat
                .as_ref()
                .is_some_and(|chat| service.send_target(args).as_deref() == Some(chat.as_str()))
        {
            anyhow::bail!(
                "Return your final answer to reply in the current chat; AGT publishes it automatically. framework_message_send may contact other conversations only."
            );
        }
        Ok((service, name))
    }
    fn before_tool_call(&self, name: &str, args: &Value) -> Result<crate::CallRecord> {
        let audit_record = self.audit_record;
        let store = self.store;
        let mut tool_record = crate::CallRecord::new(
            audit_record,
            Some(name),
            crate::audit::argument_summary(args, &[]),
        )
        .with_public_context(args);
        tool_record.kind = "framework".into();
        store.start_call(tool_record)
    }
    /// Returns the result and, for a classified framework failure, its hidden cause.
    fn execute_tool_call(
        &self,
        service: &ToolService,
        name: &str,
        args: Value,
    ) -> (Result<Value>, Option<String>) {
        let diagnostic = std::cell::RefCell::new(None);
        let invoke = || {
            service.call(name, args).map_err(|e| {
                *diagnostic.borrow_mut() = e.diagnostic().map(str::to_owned);
                error(e)
            })
        };
        let fenced = agt_service::catalog::tool(name).is_some_and(|t| t.fenced());
        let result = match self.task {
            Some(task) if fenced => crate::scheduler::guarded(self.home, task, invoke),
            _ => invoke(),
        };
        let diagnostic = diagnostic
            .into_inner()
            .or_else(|| result.as_ref().err().and_then(RuntimeError::diagnostic));
        (result, diagnostic)
    }
    fn after_tool_call(
        &mut self,
        name: &str,
        mut tool_call: crate::CallRecord,
        result: Result<Value>,
        diagnostic: Option<String>,
    ) -> anyhow::Result<Value> {
        if agt_service::catalog::tool(name).is_some_and(|t| t.suspends) && result.is_ok() {
            self.state.awaiting = true;
        }
        let state = if result.is_ok() {
            crate::CallState::Succeeded
        } else {
            self.state.failures += 1;
            crate::CallState::Failed
        };
        if let Ok(value) = &result {
            tool_call.summarize_result(value);
        }
        tool_call.finish(
            state,
            result.as_ref().err().map(crate::audit::runtime_error),
        );
        let output = match &result {
            Ok(value) => value.clone(),
            Err(error) => crate::audit::runtime_error(error),
        };
        let diagnostic = diagnostic.map(Value::String);
        let mut fields = vec![("output", &output)];
        fields.extend(diagnostic.as_ref().map(|d| ("diagnostic", d)));
        self.store.save_tool_detail(
            &tool_call.run_id,
            &format!("call:{}", tool_call.id),
            &fields,
        )?;
        self.store.finish_call(&tool_call)?;
        result.map_err(Into::into)
    }
}
