//! What every engine adapter shares: one turn's request, the tools agt mounts for it,
//! and the events an engine reports while it runs. Engine-neutral: Codex threads, Claude
//! Code sessions and ACP sessions are all an opaque `thread` id here.
use serde_json::Value;

/// An agt tool mounted for the engine.
#[derive(Clone)]
pub struct Tool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}
/// One turn: the input, the instructions that lead it, and the engine session to
/// continue (`None` starts a new one).
pub struct Execution<'a> {
    pub input: &'a str,
    pub instructions: &'a str,
    pub thread: Option<&'a str>,
    pub tools: &'a [Tool],
}
/// What an engine reports during a turn.
pub enum Event<'a> {
    Tick,
    Stopping(&'a anyhow::Error),
    InterruptRequested,
    Protocol,
    Submitted,
    Accepted,
    Settled(&'static str),
    Activity {
        tool_name: Option<&'a str>,
        id: &'a str,
        kind: &'static str,
        status: &'static str,
    },
    ToolDetail {
        id: &'a str,
        item: &'a Value,
    },
    Completed,
    Text(&'a str),
    Tool,
    Thread(&'a str),
    Turn(&'a str),
    Model(&'a str),
    ReasoningEffort(&'a str),
}
