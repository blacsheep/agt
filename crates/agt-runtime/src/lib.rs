//! Explicit, bounded agent execution. IM remains a runtime-independent store.
pub mod approval;
mod audit;
mod clock;
mod context_store;
mod conversation_context;
mod conversation_instructions;
mod engine;
pub mod events;
mod harness;
mod harness_input;
mod harness_sessions;
mod model_input;
pub use model_input::ModelView;
mod permission;
mod routing;
mod run_inputs;
mod string_enum;
pub use harness_sessions::{
    ExecutionState as HarnessExecutionState, HarnessSession, HarnessSessions, SessionExecution,
    SessionWorktree,
};
mod local_execution;
pub use local_execution::LocalExecution;
mod goals;
mod participation;
mod progress;
mod schedule_state;
mod schedule_store;
mod scheduler;
mod store;
mod termination;
mod timers;
pub mod token_usage;
pub use termination::Termination;
pub mod work;
pub use audit::{CallRecord, CallState};
pub use schedule_store::{
    Discussion, DiscussionState, ScheduleStatus, ScheduleStore, ScheduledTask, TaskState,
};
pub use scheduler::{
    Scheduler, delete_scheduled_conversation, dissolve_scheduled_group, reset_conversation_context,
    start_discussion,
};

pub use engine::Runtime;
pub use progress::RunProgress;
// Model I/O lives in agt-inference; these paths keep the existing runtime API.
pub use agt_inference::{
    ChatCompletions, ContextCheckpoint, ModelClient, ModelEvent, Reason, ResolvedAgent, Result,
    RuntimeError, StopCode,
};
pub(crate) use agt_inference::{canonical_agent, context, fingerprint, model};
pub use store::{RunRecord, RunState, RunStore};

/// Build a readable, bounded MCP tool alias matching `^[a-z0-9_]{1,64}$`.
/// Format: `<prefix><server>_<tool>_<8-hex>` (truncated cleanly to 64 chars total).
/// The 8-hex digest keeps aliases compact while disambiguating slug collisions; callers still reject duplicate aliases explicitly.
pub(crate) fn mcp_tool_alias(prefix: &str, reference: &str, server: &str, tool: &str) -> String {
    let key = serde_json::to_vec(&(reference, tool)).expect("serializable MCP key");
    let hash = &fingerprint(&key)[..8];
    let slug_part = |raw: &str| {
        let mut out = String::new();
        for ch in raw.chars() {
            if ch.is_ascii_alphanumeric() {
                out.push(ch.to_ascii_lowercase());
            } else if !out.is_empty() && !out.ends_with('_') {
                out.push('_');
            }
        }
        while out.ends_with('_') {
            out.pop();
        }
        out
    };
    let s = slug_part(server);
    let t = slug_part(tool);
    let mut readable = match (s.is_empty(), t.is_empty()) {
        (false, false) => format!("{s}_{t}"),
        (false, true) => s,
        (true, false) => t,
        (true, true) => "tool".to_owned(),
    };
    let budget = 64usize.saturating_sub(prefix.len() + 1 + hash.len());
    if readable.len() > budget {
        readable.truncate(budget);
        while readable.ends_with('_') {
            readable.pop();
        }
        if readable.is_empty() {
            readable.push_str("tool");
        }
    }
    format!("{prefix}{readable}_{hash}")
}

#[cfg(test)]
mod alias_tests {
    use super::mcp_tool_alias;

    #[test]
    fn readable_mcp_aliases_are_bounded_and_safe() {
        let a = mcp_tool_alias("framework_mcp_", "default/github", "github", "create_issue");
        assert!(a.starts_with("framework_mcp_github_create_issue_"));
        assert!(a.len() <= 64);

        let unicode = mcp_tool_alias("mcp_", "default/helper", "helper", "读取/a__b");
        assert!(unicode.starts_with("mcp_helper_a_b_"));
        assert!(
            unicode
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        );

        let cjk = mcp_tool_alias("mcp_", "default/工具", "工具", "搜索");
        assert!(cjk.starts_with("mcp_tool_"));

        let long = mcp_tool_alias(
            "framework_mcp_",
            "default/very-long-server-name",
            "very-long-server-name",
            "extremely_long_operation_name_that_exceeds_sixty_four_characters",
        );
        assert!(long.len() <= 64);
        assert!(!long.ends_with('_'));

        assert_ne!(
            mcp_tool_alias("mcp_", "default/a", "a", "query"),
            mcp_tool_alias("mcp_", "team/a", "a", "query")
        );
    }
}

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RunRequest {
    pub agent: String,
    pub input: String,
    pub request_key: String,
    pub delegates: Vec<String>,
    /// Legacy compatibility field; ignored by execution.
    #[serde(default)]
    pub max_steps: u32,
    pub working_directory: std::path::PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<MessageTrigger>,
    /// What a Native model is shown instead of `input`, for scheduled runs. `input`
    /// keeps the full scheduling envelope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_view: Option<ModelView>,
}

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
pub struct MessageTrigger {
    pub message_id: agt_im::MessageId,
    pub conversation_id: agt_im::ConversationId,
    pub principal: agt_im::PrincipalId,
    pub depth: u32,
}

impl RunRequest {
    pub fn new(agent: impl Into<String>, input: impl Into<String>) -> Self {
        Self {
            agent: agent.into(),
            input: input.into(),
            request_key: uuid::Uuid::new_v4().to_string(),
            delegates: Vec::new(),
            max_steps: 0,
            working_directory: std::path::PathBuf::from("."),
            trigger: None,
            model_view: None,
        }
    }

    fn normalize(mut self) -> Result<Self> {
        self.agent = canonical_agent(&self.agent)?;
        self.working_directory = std::fs::canonicalize(&self.working_directory)
            .map_err(|_| RuntimeError::Invalid("working directory does not exist".into()))?;
        if !self.working_directory.is_dir() {
            return Err(RuntimeError::Invalid(
                "working directory must be a directory".into(),
            ));
        }
        self.delegates = self
            .delegates
            .iter()
            .map(|v| canonical_agent(v))
            .collect::<Result<_>>()?;
        self.delegates.sort();
        self.delegates.dedup();
        if self.delegates.contains(&self.agent) {
            return Err(RuntimeError::Invalid(
                "self delegation is not allowed".into(),
            ));
        }
        let input_limit = if self.trigger.is_some() {
            1024 * 1024
        } else {
            256 * 1024
        };
        if self.input.trim().is_empty() || self.input.len() > input_limit {
            return Err(RuntimeError::Invalid(format!(
                "input must contain 1..{input_limit} bytes"
            )));
        }
        if self.request_key.trim().is_empty() || self.request_key.len() > 256 {
            return Err(RuntimeError::Invalid(
                "request key must contain 1..256 bytes".into(),
            ));
        }
        Ok(self)
    }
}

mod context_history;
pub use context_history::context_reset_history;

mod harness_control;
pub use harness_control::SessionControl;

mod tool_details;
mod tool_progress;
pub use tool_details::{ToolDetail, ToolDetailField};
