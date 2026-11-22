use crate::{Event, Execution, Failure, FailureCode, HarnessConfig, ProcessDiagnostics};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

mod approval;
mod cancellation;
mod control;
mod transport;
mod turn;

/// A single local app-server connection. The engine owns its model/tool loop.
pub struct Codex {
    transport: transport::Transport,
}
impl Codex {
    pub fn connect(
        harness: &HarnessConfig,
        event: &mut dyn FnMut(Event<'_>) -> Result<()>,
    ) -> Result<Self> {
        Ok(Self {
            transport: transport::Transport::connect(harness, event)?,
        })
    }
    pub fn diagnostics(&mut self) -> ProcessDiagnostics {
        self.transport.diagnostics()
    }
}
