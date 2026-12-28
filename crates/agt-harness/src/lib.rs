//! Execution engine adapters and reusable harness definitions. No IM or scheduling policy.
mod acp;
mod approval;
mod claude;
mod codex;
mod engine;
mod execution;
pub use approval::{ApprovalHandler, ApprovalRequest, DeliveryProgress};
pub use engine::{
    ACP, ANTIGRAVITY, CLAUDE_CODE, CODEX, DEEPSEEK_HARNESS, ENGINES, Engine, OPENCODE, PI,
    capabilities, compact, connect, inspect, models, rename, test,
};
mod diagnostics;
pub use diagnostics::{Failure, FailureCode, ProcessDiagnostics};
mod mcp_http;
pub use mcp_http::{STDIO_BRIDGE_TOKEN_ENV, register_stdio_bridge, run_stdio_bridge};
mod pi;
mod process;
mod resource;
mod tools;
pub mod worktree;
pub use codex::Codex;
pub use execution::{Event, Execution, Tool};
pub use resource::{HarnessConfig, HarnessStore, Sandbox, StoredHarness, WorkspaceMode};
