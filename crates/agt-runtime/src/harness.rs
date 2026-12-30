//! Whole-task external execution: deliberately outside ModelClient and model retries.
use crate::{Result, RunRecord, RunStore, RuntimeError, ScheduledTask};
use agt_core::CancellationToken;
use agt_harness::{Event, Execution};
use rusqlite::params;
use serde_json::{Value, json};
use std::{cell::Cell, path::Path};

mod approval;
mod events;
mod finish;
mod mcp;
mod prepare;
mod tools;
use prepare::PreparedHarness;

struct HarnessRun<'a> {
    home: &'a Path,
    token: &'a CancellationToken,
    task: Option<&'a ScheduledTask>,
    prepared: &'a PreparedHarness,
    mcp_tools: Vec<agt_harness::Tool>,
    session: crate::harness_sessions::HarnessSession,
    execution_lock: crate::harness_sessions::ExecutionLock<'a>,
    thread: Option<String>,
    input: String,
    completed: Cell<bool>,
    stopped: &'a Cell<Option<crate::StopCode>>,
}

fn error(e: impl std::fmt::Display) -> RuntimeError {
    RuntimeError::Invalid(format!("harness: {e}"))
}
pub(crate) fn agent_config(home: &Path, name: &str) -> Result<agt_agent::AgentConfig> {
    let name = crate::canonical_agent(name)?;
    let (c, n) = name.split_once('/').unwrap();
    agt_agent::AgentStore::new(home)
        .read_in(&agt_core::CategoryName::new(c).map_err(error)?, n)
        .map(|s| s.config)
        .map_err(error)
}
pub(crate) fn execute(
    home: &Path,
    record: &mut RunRecord,
    store: &mut RunStore,
    token: &CancellationToken,
    task: Option<&ScheduledTask>,
    discussion: Option<&str>,
) -> Result<String> {
    let prepared = PreparedHarness::load(home, record, task, discussion)?;
    let execution_lock = prepared
        .sessions
        .execution_lock(&prepared.scope)
        .map_err(error)?;
    // Read configuration after acquiring the same lock used by session controls.
    let mut session = prepared.sessions.get(&prepared.scope).map_err(error)?;
    let (previous, mut thread, input, effective_config) =
        prepared.input(home, record, store, task, &session)?;
    if effective_config.workspace == agt_harness::WorkspaceMode::Worktree {
        session.worktree = prepared.sessions.worktree(&prepared.scope).map_err(error)?;
    }
    let worktree_info = session
        .worktree
        .as_ref()
        .map(|w| json!({"repo":w.repo,"path":w.path,"branch":w.branch}));
    crate::progress::stage(record, store, task, "preparing")?;
    // Phase 1: verify session identity and static configuration (including MCP server digests)
    // before spawning any MCP subprocesses.
    if let Some(previous) = &previous {
        prepared.verify_checkpoint_static(store, &session, previous)?;
    }
    let mut mcp_gateway = if prepared.mcps.is_empty() {
        None
    } else {
        Some(mcp::McpGateway::connect(&prepared.mcps, token)?)
    };
    let mcp_tools: Vec<agt_harness::Tool> = mcp_gateway
        .as_ref()
        .map(|g| g.tools.clone())
        .unwrap_or_default();
    let mut all_tools = prepared.tools.clone();
    all_tools.extend(mcp_tools.iter().cloned());
    if all_tools.len() > 128 {
        return Err(RuntimeError::Tool("more than 128 tools attached".into()));
    }
    if !mcp_tools.is_empty() {
        record.config_fingerprint =
            prepared.fingerprint(&session.config, session.worktree.as_ref(), &mcp_tools)?;
    }
    if let Some(previous) = &previous {
        thread = Some(prepared.verify_checkpoint(store, &session, record, previous)?);
    }
    let mut permissions = if mcp_gateway.is_some() {
        Some(crate::permission::PermissionLoop::load(home)?)
    } else {
        None
    };
    let stopped = Cell::new(None);
    let run = HarnessRun {
        home,
        token,
        task,
        prepared: &prepared,
        mcp_tools,
        session,
        execution_lock,
        thread,
        input,
        completed: Cell::new(false),
        stopped: &stopped,
    };
    run.check()?;
    let mut invocation = crate::CallRecord::new(
        record,
        None,
        json!({"engine":effective_config.engine,"request_attempts":1}),
    );
    invocation.kind = "harness".into();
    let mut invocation = store.start_call(invocation)?;
    let audit_record = record.clone();
    let mut execution = json!({"engine":effective_config.engine,"harness":prepared.reference,"session_record":prepared.scope,"timeout_seconds":effective_config.timeout_seconds});
    if let Some(wt) = worktree_info {
        execution["worktree"] = wt;
    }
    record.execution = Some(execution);
    let check = || run.check();
    let deadline = std::time::Instant::now()
        + std::time::Duration::from_secs(effective_config.timeout_seconds);
    let mut bridge = tools::ToolBridge {
        home,
        task,
        service: prepared.service.as_ref(),
        mcps: mcp_gateway.as_mut(),
        permissions: permissions.as_mut(),
        token,
        check: &check,
        audit_record: &audit_record,
        store,
        current_chat: record
            .request
            .trigger
            .as_ref()
            .map(|t| t.conversation_id.to_string()),
        state: tools::ToolState::default(),
        owner_engine: &effective_config.engine,
        stopped: &stopped,
        deadline,
    };
    let mut approval_bridge = approval::Bridge {
        store: crate::approval::ApprovalStore::open(home).map_err(error)?,
        scope: crate::approval::Scope::new(&audit_record, task),
        check: &check,
        wake: approval::Wake::open(home),
    };
    let mut event = |event: Event<'_>| run.event(record, store, event);
    let mut client = match agt_harness::connect(&effective_config, &mut event) {
        Ok(client) => client,
        Err(e) => {
            record
                .termination
                .get_or_insert_with(|| crate::Termination::from_error(&e));
            let e = run.check().err().unwrap_or_else(|| error(e));
            invocation.finish(
                if matches!(e, RuntimeError::Canceled | RuntimeError::Stopped(_)) {
                    crate::CallState::Canceled
                } else {
                    crate::CallState::Failed
                },
                Some(crate::audit::runtime_error(&e)),
            );
            store.finish_call(&invocation)?;
            return Err(e);
        }
    };
    let result = client.execute(
        &effective_config,
        Execution {
            input: &run.input,
            instructions: &prepared.instructions,
            thread: run.thread.as_deref(),
            tools: &all_tools,
        },
        &mut event,
        &mut |name, args| bridge.call(name, args),
        Some(&mut approval_bridge),
    );
    if let Err(error) = &result {
        if let Some(code) = stopped.get() {
            if let Some(termination) = &mut record.termination {
                termination.code = code;
                termination.source = code.source().into();
            } else {
                record.termination = Some(crate::Termination::new(code));
            }
        } else {
            record
                .termination
                .get_or_insert_with(|| crate::Termination::from_error(error));
        }
        record.execution.as_mut().unwrap()["diagnostics"] = json!(client.diagnostics());
    }
    drop(client);
    let state = bridge.state;
    drop(mcp_gateway);
    run.finish(record, store, invocation, &state, result)
}
