//! One interface over the external execution engines; `HarnessConfig::engine`
//! selects the implementation. Adding an engine means adding an arm here.
use crate::acp::{self, Acp};
use crate::claude::{self, ClaudeCode};
use crate::pi::{self, Pi};
use crate::{ApprovalHandler, Codex, Event, Execution, HarnessConfig, ProcessDiagnostics};
use anyhow::{Result, bail};
use serde_json::{Value, json};

pub const CODEX: &str = "codex";
pub const CLAUDE_CODE: &str = "claude-code";
/// DeepSeek Harness (`dsh`), driven over the Agent Client Protocol.
pub const DEEPSEEK_HARNESS: &str = "deepseek-harness";
/// OpenCode (`opencode acp`), driven over the Agent Client Protocol.
pub const OPENCODE: &str = "opencode";
/// Google Antigravity CLI (`agy acp`), driven over the Agent Client Protocol.
pub const ANTIGRAVITY: &str = "antigravity";
/// Pi coding agent (`pi --mode rpc`), driven over its JSONL RPC protocol.
pub const PI: &str = "pi";
/// Any other Agent Client Protocol agent, started with the harness's own `args`.
pub const ACP: &str = "acp";
pub const ENGINES: [&str; 7] = [
    CODEX,
    CLAUDE_CODE,
    DEEPSEEK_HARNESS,
    OPENCODE,
    ANTIGRAVITY,
    PI,
    ACP,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Driver {
    Codex,
    ClaudeCode,
    Acp,
    Pi,
}

fn driver(engine: &str) -> Result<Driver> {
    match engine {
        CODEX => Ok(Driver::Codex),
        CLAUDE_CODE => Ok(Driver::ClaudeCode),
        DEEPSEEK_HARNESS | OPENCODE | ANTIGRAVITY | ACP => Ok(Driver::Acp),
        PI => Ok(Driver::Pi),
        other => bail!("unsupported execution engine: {other}"),
    }
}

/// A connected engine that runs one turn with agt's tools and approvals.
pub trait Engine {
    fn execute(
        &mut self,
        harness: &HarnessConfig,
        execution: Execution<'_>,
        event: &mut dyn FnMut(Event<'_>) -> Result<()>,
        tool: &mut dyn FnMut(&str, Value) -> Result<Value>,
        approvals: Option<&mut dyn ApprovalHandler>,
    ) -> Result<String>;
    fn diagnostics(&mut self) -> ProcessDiagnostics;
}

impl Engine for Codex {
    fn execute(
        &mut self,
        harness: &HarnessConfig,
        execution: Execution<'_>,
        event: &mut dyn FnMut(Event<'_>) -> Result<()>,
        tool: &mut dyn FnMut(&str, Value) -> Result<Value>,
        approvals: Option<&mut dyn ApprovalHandler>,
    ) -> Result<String> {
        self.execute_with_approvals(harness, execution, event, tool, approvals)
    }
    fn diagnostics(&mut self) -> ProcessDiagnostics {
        Codex::diagnostics(self)
    }
}

impl Engine for ClaudeCode {
    fn execute(
        &mut self,
        harness: &HarnessConfig,
        execution: Execution<'_>,
        event: &mut dyn FnMut(Event<'_>) -> Result<()>,
        tool: &mut dyn FnMut(&str, Value) -> Result<Value>,
        approvals: Option<&mut dyn ApprovalHandler>,
    ) -> Result<String> {
        ClaudeCode::execute(self, harness, execution, event, tool, approvals)
    }
    fn diagnostics(&mut self) -> ProcessDiagnostics {
        ClaudeCode::diagnostics(self)
    }
}

impl Engine for Acp {
    fn execute(
        &mut self,
        harness: &HarnessConfig,
        execution: Execution<'_>,
        event: &mut dyn FnMut(Event<'_>) -> Result<()>,
        tool: &mut dyn FnMut(&str, Value) -> Result<Value>,
        approvals: Option<&mut dyn ApprovalHandler>,
    ) -> Result<String> {
        Acp::execute(self, harness, execution, event, tool, approvals)
    }
    fn diagnostics(&mut self) -> ProcessDiagnostics {
        Acp::diagnostics(self)
    }
}

impl Engine for Pi {
    fn execute(
        &mut self,
        harness: &HarnessConfig,
        execution: Execution<'_>,
        event: &mut dyn FnMut(Event<'_>) -> Result<()>,
        tool: &mut dyn FnMut(&str, Value) -> Result<Value>,
        approvals: Option<&mut dyn ApprovalHandler>,
    ) -> Result<String> {
        Pi::execute(self, harness, execution, event, tool, approvals)
    }
    fn diagnostics(&mut self) -> ProcessDiagnostics {
        Pi::diagnostics(self)
    }
}

/// Start the engine a harness names. Codex connects now; other engines start per turn.
pub fn connect(
    harness: &HarnessConfig,
    event: &mut dyn FnMut(Event<'_>) -> Result<()>,
) -> Result<Box<dyn Engine>> {
    Ok(match driver(&harness.engine)? {
        Driver::Codex => Box::new(Codex::connect(harness, event)?),
        Driver::ClaudeCode => {
            harness.validate()?;
            Box::new(ClaudeCode::new())
        }
        Driver::Acp => {
            harness.validate()?;
            Box::new(Acp::new(acp::Launch::for_harness(harness)))
        }
        Driver::Pi => {
            harness.validate()?;
            Box::new(Pi::new())
        }
    })
}

/// Check that the engine starts, without running inference.
pub fn test(harness: &HarnessConfig) -> Result<Value> {
    match driver(&harness.engine)? {
        Driver::Codex => Codex::test(harness),
        Driver::ClaudeCode => claude::test(harness),
        Driver::Acp => acp::test(harness),
        Driver::Pi => pi::test(harness),
    }
}

/// What each engine supports, keyed by engine.
pub fn capabilities() -> Value {
    let mut codex = Codex::capabilities();
    let engines = json!({
        CODEX: codex.clone(),
        CLAUDE_CODE: claude::capabilities(),
        DEEPSEEK_HARNESS: acp::capabilities(DEEPSEEK_HARNESS),
        OPENCODE: acp::capabilities(OPENCODE),
        ANTIGRAVITY: acp::capabilities(ANTIGRAVITY),
        PI: pi::capabilities(),
        ACP: acp::capabilities(ACP),
    });
    codex["engines"] = engines;
    codex
}

pub fn models(harness: &HarnessConfig) -> Result<Value> {
    match driver(&harness.engine)? {
        Driver::Codex => Codex::models(harness),
        Driver::ClaudeCode => Ok(claude::models()),
        Driver::Acp => acp::models(harness),
        Driver::Pi => pi::models(harness),
    }
}

pub fn inspect(harness: &HarnessConfig, operation: &str) -> Result<Value> {
    match driver(&harness.engine)? {
        Driver::Codex => Codex::inspect(harness, operation),
        _ => bail!(
            "{operation} is not supported by the {} engine",
            harness.engine
        ),
    }
}

/// Rename the engine's session. Non-Codex sessions keep agt's title only.
pub fn rename(harness: &HarnessConfig, thread: &str, name: &str) -> Result<()> {
    match driver(&harness.engine)? {
        Driver::Codex => Codex::rename(harness, thread, name),
        Driver::ClaudeCode | Driver::Acp | Driver::Pi => Ok(()),
    }
}

pub fn compact(
    harness: &HarnessConfig,
    thread: &str,
    event: &mut dyn FnMut(Event<'_>) -> Result<()>,
) -> Result<()> {
    match driver(&harness.engine)? {
        Driver::Codex => Codex::compact(harness, thread, event),
        _ => bail!(
            "compaction is not supported by the {} engine",
            harness.engine
        ),
    }
}
