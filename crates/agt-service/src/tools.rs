use crate::catalog::ToolGroup;
use crate::{Actor, Binding, BindingStore, MessageInput, Messaging, Resources, Role, ToolError};
use agt_im::{ConversationId, PrincipalId, PrincipalInput, PrincipalKind};
use anyhow::{Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// Verified in-memory snapshot of a mounted skill so failed refreshes never leak disk changes.
#[derive(Clone, Debug)]
struct SkillSnapshot {
    reference: String,
    name: String,
    description: String,
    content: String,
    files: Vec<String>,
    /// `Ok(text)` for UTF-8 files within limits, `Err(reason)` for unsupported/binary/oversized files.
    file_contents: std::collections::BTreeMap<String, std::result::Result<String, String>>,
}

fn snapshot_skills(
    home: &Path,
    skills: &[agt_core::ResourceRef],
) -> Result<std::collections::BTreeMap<String, SkillSnapshot>> {
    let store = agt_skill::SkillStore::new(home);
    let mut snapshots = std::collections::BTreeMap::new();
    for skill_ref in skills {
        let category = skill_ref.category();
        let package = skill_ref.package();
        let meta = store.read_metadata_in(category, package)?;
        if meta.metadata.allowed_tools.is_some() {
            bail!("skill allowed-tools enforcement is not supported yet");
        }
        let doc = store.read_document_summary_in(category, package)?;
        let files = store.list_files_in(category, package)?;
        let mut file_contents = std::collections::BTreeMap::new();
        for file in &files {
            match store.read_file_in(category, package, file) {
                Ok(text) => {
                    file_contents.insert(file.clone(), Ok(text));
                }
                Err(
                    err @ (agt_skill::SkillError::LimitExceeded { .. }
                    | agt_skill::SkillError::UnsupportedFileType { .. }),
                ) => {
                    file_contents.insert(file.clone(), Err(err.to_string()));
                }
                Err(agt_skill::SkillError::Io { ref source, .. })
                    if source.kind() == std::io::ErrorKind::InvalidData =>
                {
                    file_contents.insert(
                        file.clone(),
                        Err("Supporting file is not valid UTF-8.".to_owned()),
                    );
                }
                Err(err) => return Err(err.into()),
            }
        }
        let key = format!("{category}/{package}");
        snapshots.insert(
            key.clone(),
            SkillSnapshot {
                reference: key,
                name: doc.skill.name,
                description: doc.skill.description,
                content: doc.content,
                files,
                file_contents,
            },
        );
    }
    Ok(snapshots)
}

fn paginate_json_bytes(
    text: &str,
    offset: Option<usize>,
    limit: Option<usize>,
    max_bytes: Option<usize>,
    mut render: impl FnMut(&str, usize, usize, Option<usize>, bool) -> Value,
) -> Result<Value> {
    if limit == Some(0) {
        return Err(ToolError::new("invalid_arguments", "limit must be at least 1.").into());
    }
    let chars: Vec<char> = text.chars().collect();
    let total_chars = chars.len();
    let start = offset.unwrap_or(0).min(total_chars);
    let max_chars = limit
        .map(|l| l.min(total_chars.saturating_sub(start)))
        .unwrap_or(total_chars.saturating_sub(start));
    let mut build = |take: usize| -> Value {
        let end = start + take;
        let slice: String = chars[start..end].iter().collect();
        let truncated = end < total_chars;
        let next_offset = truncated.then_some(end);
        render(&slice, start, total_chars, next_offset, truncated)
    };
    let Some(budget) = max_bytes else {
        return Ok(build(max_chars));
    };
    let full = build(max_chars);
    if serde_json::to_string(&full)?.len() <= budget {
        return Ok(full);
    }
    // Binary search the largest UTF-8 character slice whose serialized JSON fits inside `budget`.
    let mut lo = 1usize;
    let mut hi = max_chars;
    let mut best = None;
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        let candidate = build(mid);
        if serde_json::to_string(&candidate)?.len() <= budget {
            best = Some(candidate);
            lo = mid + 1;
        } else {
            hi = mid - 1;
        }
    }
    best.ok_or_else(|| {
        ToolError::new(
            "budget_exceeded",
            "Tool output budget is too small to return a paginated skill chunk.",
        )
        .into()
    })
}

/// Application operations shared by CLI, stdio MCP and hosted agent tools.
pub struct ToolService {
    home: PathBuf,
    messaging: Messaging,
    resource_management: bool,
    mcp_probe_enabled: bool,
    /// Frozen snapshot of the skills mounted on the running Agent (`None` outside hosted runs).
    mounted_skills: Option<Vec<agt_core::ResourceRef>>,
    skill_snapshots: std::collections::BTreeMap<String, SkillSnapshot>,
    skill_page_bytes: Option<usize>,
    harness: Option<Box<dyn crate::HarnessControl>>,
    execution: Option<Box<dyn crate::ExecutionControl>>,
    work: Option<Box<dyn crate::WorkControl>>,
}
impl ToolService {
    pub fn open(home: &Path, actor: Actor) -> Result<Self> {
        Ok(Self {
            home: home.to_owned(),
            mcp_probe_enabled: actor.role == Role::Manager,
            messaging: Messaging::open(home, actor)?,
            resource_management: false,
            mounted_skills: None,
            skill_snapshots: std::collections::BTreeMap::new(),
            skill_page_bytes: None,
            harness: None,
            execution: None,
            work: None,
        })
    }
    /// The conversation a message_send call would post to: its `conversation`, or the
    /// existing direct chat with its `principal`. Never creates a chat, so hosts can
    /// check the target (for example against the current conversation) before the send.
    pub fn send_target(&self, args: &Value) -> Option<String> {
        if let Some(conversation) = args["conversation"].as_str() {
            return Some(conversation.to_owned());
        }
        let principal = args["principal"].as_str()?;
        self.messaging
            .im
            .find_direct(
                &self.messaging.actor.principal,
                &PrincipalId::new(principal),
            )
            .ok()
            .flatten()
            .map(|id| id.to_string())
    }

    /// Every tool with its full description, for CLI listings and MCP clients.
    pub fn schemas(&self) -> Vec<Value> {
        self.schemas_for(crate::catalog::Audience::Everyone)
    }

    /// Tools as one kind of caller sees them: descriptions keep only the rules that
    /// hold for it. Names, parameters and permissions are the same for every audience.
    pub fn schemas_for(&self, audience: crate::catalog::Audience) -> Vec<Value> {
        let mut result = self.all_schemas();
        for schema in &mut result {
            if let Some(text) = schema["description"].as_str() {
                schema["description"] = crate::catalog::describe_for(text, audience).into();
            }
        }
        result
    }

    fn all_schemas(&self) -> Vec<Value> {
        let mut result = schemas(self.messaging.actor.role, self.resource_management);
        if agt_config::RuntimeConfig::load(&self.home).is_ok_and(|c| c.memory.enabled) {
            result.extend(crate::memory::schemas());
        }
        if self.mounted_skills.is_some()
            && (self.resource_management
                || self.mounted_skills.as_ref().is_some_and(|s| !s.is_empty()))
        {
            let string = json!({"type":"string"});
            let offset = json!({"type":"integer","minimum":0,"description":"Optional UTF-8 character offset (default 0) for paginated reads."});
            let limit = json!({"type":"integer","minimum":1,"description":"Optional maximum UTF-8 characters to return per call."});
            result.extend([
                schema(
                    "skill_read",
                    "Load the SKILL.md instructions and list supporting files for a skill mounted on this Agent. Use progressive disclosure: call only when the current task matches the skill description. Supports optional offset/limit character pagination when truncated is true.",
                    json!({"reference": string, "offset": offset, "limit": limit}),
                    &["reference"],
                ),
                schema(
                    "skill_file",
                    "Read a UTF-8 supporting file (e.g. references/guide.md or scripts/check.sh) inside a skill mounted on this Agent. Path must be relative using '/' and stay inside the skill directory. Supports optional offset/limit character pagination when truncated is true.",
                    json!({"reference": string, "path": string, "offset": offset, "limit": limit}),
                    &["reference", "path"],
                ),
            ]);
        }
        if self.execution.is_some() {
            result.push(schema("local_exec", "Run a Bash command on the AGT host with the service account permissions. Requires local_execution capability and workspace execution.enabled. Working directory is not a sandbox. Foreground only: returns exit status and bounded combined output; timeout/cancel kills the process group, but file/external effects are not rolled back. Do not launch detached services. Prefer commands that complete one bounded operation. Never print credentials. Nonzero exit is returned for you to inspect. Do not repeat mutations blindly after interruption.", json!({"command":{"type":"string"},"directory":{"type":"string","description":"Optional. Defaults to the Agent working directory; relative paths resolve against it."}}), &["command"]));
        }
        if self.harness.is_some()
            && (self.resource_management || self.messaging.actor.role == Role::Manager)
        {
            result.extend(super::harness_tools::schemas());
        }
        // Local times are preferred; Unix milliseconds remain accepted.
        let time = json!({"type":["string","integer"],"description":"Local time such as 2026-11-01T09:00, or with an offset"});
        if self.work.is_some() {
            let string = json!({"type":"string"});
            result.extend([
                schema("task_execution_policy", "Declare scheduling intent for a queued task you requested or are assigned. Requires current revision. parallel=true allows same-identity parallel explicit tasks only when workspace scheduler.parallel_work is enabled and BOTH tasks opt in. Use Harness workspace: worktree for isolated parallel Git work. Ordinary chat and Harness session leases stay serialized. Cannot edit admitted work; use task_defer for dependencies. Explain your decision in reason.",json!({"task_id":string,"expected_revision":{"type":"integer"},"reason":string,"execution_policy":json!({"type":"object","properties":{"parallel":{"type":"boolean"}},"additionalProperties":false})}),&["task_id","expected_revision","reason","execution_policy"]),
                schema("task_request", "Reliably enqueue an asynchronous task for another bound Agent; prefer it over ordinary messages when a result must be tracked before the workflow continues. conversation must include you and assignee (create a direct chat or group first if needed). Returns queued, not completion; disabled or manual assignees stay queued. Do not also send the request with message_send, and do not ask the assignee to post its result: its final answer is published to conversation as the task result, and the result or failure is delivered back to you to report to the original user. Requested while you handle another task's result, the new task carries that request on: it reports to the conversation where the request began. execution_policy optionally sets parallel before admission (default serial); use Harness workspace: worktree for parallel Git changes. Hosted calls inherit the current discussion and permissions.<cli> Trusted human CLI calls must provide their already-authorized source_message.</cli> Priority defaults to normal; Agents may request low/normal/high, urgent requires a human Manager. Use task_await only when this execution host lists it.", json!({"assignee":string,"conversation":string,"input":string,"request_key":string,"source_message":string,"priority":{"enum":["low","normal","high","urgent"]},"execution_policy":json!({"type":"object","properties":{"parallel":{"type":"boolean"}},"additionalProperties":false})}), &["assignee","conversation","input","request_key"]),
                schema("task_reprioritize", "Change a queued task's priority with expected_revision from task_get. Assignee may choose low/normal/high; requesting human Manager controls urgent. Does not preempt admitted/running work. Changes inherit the current discussion authorization.", json!({"task_id":string,"expected_revision":{"type":"integer"},"priority":{"enum":["low","normal","high","urgent"]},"reason":string}), &["task_id","expected_revision","priority","reason"]),
                schema("task_defer", "Defer a queued task only. Choose exactly one: not_before, or after_task plus deadline. Times are local, such as 2026-11-01T09:00 in the workspace time zone (see now in your input), or carry an offset; Unix milliseconds are also accepted. Barrier target must have the same assignee and discussion; cycles are rejected. Success/failure/cancellation releases the barrier, unknown outcome does not. Expired unresolved barriers stay blocked for review. Does not suspend any running task or freeze the requester. Query task_get for the shared waiting condition and revision.", json!({"task_id":string,"expected_revision":{"type":"integer"},"reason":string,"not_before":time,"after_task":string,"deadline":time}), &["task_id","expected_revision","reason"]),
                schema("task_cancel", "Cancel a task and its exclusively owned descendants. Queued/suspended work stops immediately; running work receives a cancellation request, and may become outcome_unknown if external effects cannot be confirmed. Terminal results are preserved. Requires current expected_revision and reason; hosted requester/assignee or human Manager in the shared conversation only.", json!({"task_id":string,"expected_revision":{"type":"integer"},"reason":string}), &["task_id","expected_revision","reason"]),
                schema("task_resolve", "Human Manager only: record evidence after inspecting an outcome_unknown execution. outcome is succeeded or failed. This does not execute tools or overwrite the original unknown record; it publishes the verification to the requester. Requires expected_revision and evidence. Never guess an external outcome.", json!({"task_id":string,"expected_revision":{"type":"integer"},"outcome":{"enum":["succeeded","failed"]},"evidence":string}), &["task_id","expected_revision","outcome","evidence"]),
                schema("task_retry", "Explicitly create a new task from failed/canceled/interrupted work or an unknown result verified as failed. Preserves the old task and links retry_of. Requires expected_revision, new request_key and reason. Requester or human Manager only; discussion and membership authorization must remain valid. Never automatically retry unknown external side effects.", json!({"task_id":string,"expected_revision":{"type":"integer"},"request_key":string,"reason":string}), &["task_id","expected_revision","request_key","reason"]),
                schema("task_reply", "Answer a pending business input request. Requester or human Manager in the shared conversation only. input_request_id is the waiting Run ID from task_get; include current expected_revision and a unique request_key. Replays with the same answer are idempotent. Does not grant sandbox/MCP/approval permissions.",json!({"task_id":string,"input_request_id":string,"expected_revision":{"type":"integer"},"answer":string,"request_key":string}),&["task_id","input_request_id","expected_revision","answer","request_key"]),
                schema("task_report", "Persist an explicit report to the task's original conversation after reviewing its result. A normal final answer or [[silent]] does not satisfy this obligation. Use this instead of message_send for the final report so delivery survives restart and is tracked separately from reading the result. Hosted requester or human Manager only; fixed original destination and current authorization. Same body is idempotent; conflicting replacement rejected. Does not mark the task successful or approve execution.", json!({"task_id":string,"expected_revision":{"type":"integer"},"body":string}), &["task_id","expected_revision","body"]),
                schema("task_attention", "Workspace owner (human Manager) only: list minimal task incident metadata for unknown outcomes, blocked reports/publications, missing requester or expired dependencies. Does not expose private task input/results or grant membership. Supports limit and before cursor.", json!({"limit":{"type":"integer"},"before":{"type":"integer"}}), &[]),
                schema("task_get", "Read task state, execution_status (canceling until confirmed), structured termination cause/confirmation/side_effects, execution IDs, publication and notification blockers. Confirmed interruption is distinct from outcome_unknown; stopped execution does not roll back external changes. Task ID alone grants no access.", json!({"task_id":string}), &["task_id"]),
                schema("task_list", "List your requested and assigned tasks, newest first. queued_only=true selects pending work to inspect before reprioritizing/defer. Optional conversation filters before pagination; use the last list_cursor as before for older tasks. Querying does not acknowledge notifications.", json!({"limit":{"type":"integer"},"queued_only":{"type":"boolean"},"conversation":string,"before":{"type":"integer"}}), &[]),
                schema("timer_create", "Schedule a message this conversation receives later, once or on a cron schedule. It is posted as the conversation's human (marked [AGT timer]) and starts a discussion as if they had sent it, so mentioned members respond even after the current discussion expired. Use it for reminders (\"remind me in 5 minutes\": mention yourself, then remind the user when it fires) and recurring work (\"collect the data on the 1st of each month\"). Give exactly one of: after_seconds; at, a local time such as 2026-11-01T09:00 in the workspace time zone (or with an offset); cron, five fields minute hour day-of-month month day-of-week (L, # and W allowed), at least 10 minutes apart. timezone, an IANA zone, overrides the workspace one. Write text so it stands alone when it arrives. mentions are the members who must respond; usually include yourself. Check the returned next_at and schedule against the request. discussion_seconds (60..604800) sets how long the started discussion stays authorized, for long recurring jobs; otherwise the workspace setting applies. Agents set timers only in their current conversation and only where the workspace owner is a member (not in chats between agents); at most 20 active per conversation.<cli> Trusted human CLI calls must name conversation.</cli>", json!({"conversation":string,"text":{"type":"string","maxLength":4000},"name":{"type":"string","maxLength":80},"mentions":{"type":"array","items":string,"maxItems":10},"after_seconds":{"type":"integer","minimum":10,"maximum":31_622_400},"at":string,"cron":string,"timezone":string,"discussion_seconds":{"type":"integer","minimum":60,"maximum":604800}}), &["text"]),
                schema("timer_list", "List active timers in conversations you belong to, with the next local fire time, schedule, creator and state. include_finished adds fired one-off and canceled timers. Optional conversation filter.", json!({"conversation":string,"include_finished":{"type":"boolean"}}), &[]),
                schema("timer_cancel", "Cancel a timer. Agents may cancel timers they set; human members may cancel any timer in their conversation. Canceling a finished timer changes nothing.", json!({"timer_id":string,"reason":string}), &["timer_id"]),
                schema("goal_create", "Own an outcome until it is done, for requests that take many steps or other agents' work. text is the outcome in the requester's words; done_when is how you will check it, concretely (files, events, replies). When the workspace has been quiet for a while and the goal is still open, you receive an [AGT goal review] message in this conversation and must then complete it, unblock the work, or wait for a person. Agents set goals only in their current conversation; at most 5 open goals per identity.<cli> Trusted human CLI calls must name conversation.</cli>", json!({"conversation":string,"text":{"type":"string","maxLength":2000},"done_when":{"type":"string","maxLength":2000}}), &["text","done_when"]),
                schema("goal_get", "Read a goal you own, or one in a conversation where you are a person: state (active, waiting_human, done, abandoned), reviews so far and outcome.", json!({"goal_id":string}), &["goal_id"]),
                schema("goal_list", "List your open goals, or with include_finished also done and abandoned ones. People see the goals in their conversations.", json!({"include_finished":{"type":"boolean"}}), &[]),
                schema("goal_complete", "Mark a goal done once done_when is met. evidence names what you checked (files, task results, messages). Reviews stop.", json!({"goal_id":string,"evidence":{"type":"string","maxLength":2000}}), &["goal_id","evidence"]),
                schema("goal_wait_human", "The goal can only continue after a person answers: agt posts your question in the goal's conversation and mentions the person. Reviews pause until a person writes there; with no answer for 30 minutes (then 1, 2, 4, 8 hours) you review it again in case the blocker cleared. Not for waiting on agents, players or tasks: then just end your turn; their replies, or the next review once the workspace goes quiet, wake you. Not for passing failures of an outside service such as a network reset, timeout or rate limit: retry, or timer_create a retry a few minutes later, and ask only once retries keep failing or a person must change something.", json!({"goal_id":string,"question":{"type":"string","maxLength":2000}}), &["goal_id","question"]),
                schema("goal_abandon", "Stop working toward a goal that can no longer be reached or is no longer wanted, with the reason. Reviews stop.", json!({"goal_id":string,"reason":{"type":"string","maxLength":2000}}), &["goal_id","reason"]),
            ]);
        }
        if self.work.as_ref().is_some_and(|w| w.supports_await()) {
            result.push(schema("task_yield","Save this task and release the execution slot until not_before, a future local time such as 2026-11-01T09:00 (see now in your input), allowing other queued work to run. Call alone and end the turn. The original discussion budget and permissions still apply.",json!({"not_before":time,"reason":{"type":"string"}}),&["not_before","reason"]));
            result.push(schema("task_input","Save this task and ask its requester for business input, resuming on task_reply or deadline, a future local time such as 2026-11-01T09:00. Call alone and end the turn. This is not an execution approval or sandbox permission request.",json!({"question":{"type":"string"},"deadline":time}),&["question","deadline"]));
            result.push(schema("task_await", "Register a durable wait, not just a spoken promise to wait. Suspend this explicit work task until all 1..20 requested dependencies resolve, or deadline, a future local time such as 2026-11-01T09:00. Call alone, never in a parallel tool batch. Runtime saves completed tool results and releases the execution slot; continuation receives the outcome, including failure, unknown outcome or timeout. Other tasks for this Agent can run while waiting. Does not cancel the dependency on timeout.", json!({"task_id":{"type":"string"},"task_ids":{"type":"array","items":{"type":"string"}},"deadline":time}), &["deadline"]));
        }
        if !self.mcp_probe_enabled {
            result.retain(|schema| schema["name"] != "mcp_probe");
        }
        result
    }
    /// Whether this execution engine supports AGT MCP probing.
    /// Resource-management capability is also required; Native calls use tool approval.
    pub fn with_mcp_probe(mut self, enabled: bool) -> Self {
        self.mcp_probe_enabled = enabled;
        self
    }
    pub fn with_work_control(mut self, work: Box<dyn crate::WorkControl>) -> Self {
        self.work = Some(work);
        self
    }
    pub fn with_execution_control(mut self, control: Box<dyn crate::ExecutionControl>) -> Self {
        self.execution = Some(control);
        self
    }
    pub fn with_harness_control(mut self, control: Box<dyn crate::HarnessControl>) -> Self {
        self.harness = Some(control);
        self
    }
    pub fn with_resource_management(mut self, enabled: bool) -> Self {
        self.resource_management = enabled;
        self
    }
    /// Cap serialized `skill_read` / `skill_file` JSON response size in UTF-8 bytes so engines
    /// with output truncation return clean paginated JSON instead of dropping middle instructions.
    pub fn with_skill_page_bytes(mut self, bytes: usize) -> Self {
        self.skill_page_bytes = Some(bytes.max(128));
        self
    }
    /// Scope `skill_read` and `skill_file` to a frozen, validated snapshot of mounted skills.
    pub fn with_mounted_skills(mut self, skills: Vec<agt_core::ResourceRef>) -> Result<Self> {
        let snapshots = snapshot_skills(&self.home, &skills)?;
        self.skill_snapshots = snapshots;
        self.mounted_skills = Some(skills);
        Ok(self)
    }
    /// Atomically replace the mounted-skills snapshot; leaves the previous snapshot intact on error.
    pub fn load_mounted_skills(&mut self, skills: Vec<agt_core::ResourceRef>) -> Result<()> {
        let snapshots = snapshot_skills(&self.home, &skills)?;
        self.skill_snapshots = snapshots;
        self.mounted_skills = Some(skills);
        Ok(())
    }
    /// Deterministic SHA-256 digest of the frozen skill snapshots (contents and file listings).
    pub fn skill_snapshot_digest(&self) -> String {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        for (key, snap) in &self.skill_snapshots {
            let entry = serde_json::to_vec(&(
                key,
                &snap.name,
                &snap.description,
                &snap.content,
                &snap.files,
                &snap.file_contents,
            ))
            .expect("serializable skill snapshot");
            hasher.update((entry.len() as u64).to_be_bytes());
            hasher.update(&entry);
        }
        format!("{:x}", hasher.finalize())
    }
    fn resolve_mounted_skill(&self, raw: &str) -> Result<&SkillSnapshot> {
        let (category, name) = crate::resources::resource_ref("skill", raw)?;
        let package: agt_core::PackageRef = name.parse()?;
        if !self
            .mounted_skills
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .any(|s| s.category() == &category && s.package() == &package)
        {
            return Err(
                ToolError::new("permission_denied", "Skill is not mounted on this Agent.").into(),
            );
        }
        let key = format!("{category}/{package}");
        self.skill_snapshots.get(&key).ok_or_else(|| {
            ToolError::new(
                "skill_unavailable",
                "Mounted skill snapshot is unavailable.",
            )
            .into()
        })
    }
    fn require_resource_management(&self) -> Result<()> {
        if self.resource_management {
            Ok(())
        } else {
            self.messaging.actor.require_manager()
        }
    }
    pub fn with_discussion(mut self, discussion: Option<String>) -> Self {
        self.messaging = self.messaging.with_discussion(discussion);
        self
    }
    pub fn with_run(mut self, run: Option<String>) -> Self {
        self.messaging = self.messaging.with_run(run);
        self
    }
    pub fn call(&self, name: &str, args: Value) -> std::result::Result<Value, ToolError> {
        let schema = self
            .schemas()
            .into_iter()
            .find(|s| s["name"] == name)
            .ok_or_else(|| {
                ToolError::new(
                    "tool_unavailable",
                    "Tool is unknown or unavailable to your fixed role; use tools/list.",
                )
            })?;
        validate_arguments(&schema["inputSchema"], &args)?;
        let conversation = args["conversation"].as_str().map(str::to_owned);
        self.call_inner(name, args).map_err(|error| {
            let error = ToolError::classify(error);
            match conversation {
                Some(given) => self.hint_conversation(error, &given),
                None => error,
            }
        })
    }

    /// A conversation id the caller is not in is refused like any other one, so as not
    /// to reveal which ids exist. When it is a near miss of one the caller is in, a
    /// model has most likely mistyped a long id: name the one it can use.
    fn hint_conversation(&self, error: ToolError, given: &str) -> ToolError {
        if !matches!(error.code, "permission_denied" | "not_found") {
            return error;
        }
        let Ok(entries) = self
            .messaging
            .im
            .list_conversations(&self.messaging.actor.principal)
        else {
            return error;
        };
        let ids: Vec<String> = entries
            .into_iter()
            .filter(|e| e.left_message_seq.is_none() && !e.dissolved)
            .map(|e| e.conversation.id.to_string())
            .collect();
        match closest_id(given, &ids) {
            Some(id) => {
                let mut hint = ToolError::new(
                    error.code,
                    "You are in no conversation with this id. It is close to one you are in, shown in details; copy ids exactly instead of retyping them.",
                );
                hint.field = Some("conversation".into());
                hint.details = Some(Box::new(json!({"conversation": given, "did_you_mean": id})));
                hint
            }
            None => error,
        }
    }

    fn call_inner(&self, name: &str, args: Value) -> Result<Value> {
        let spec = crate::catalog::tool(name).expect("every schema has catalog metadata");
        match spec.group {
            ToolGroup::Execution => {
                return self.execution.as_ref().expect("schema checked").call(args);
            }
            ToolGroup::Memory => {
                return crate::memory::call(
                    &self.home,
                    &self.messaging.im,
                    &self.messaging.actor.principal,
                    name,
                    args,
                );
            }
            ToolGroup::Harness => {
                self.require_resource_management()?;
                return self
                    .harness
                    .as_ref()
                    .expect("schema checked")
                    .call(name, args);
            }
            ToolGroup::Task => {
                return self.work.as_ref().expect("schema checked").call(name, args);
            }
            ToolGroup::Messaging | ToolGroup::Identity | ToolGroup::Resource => {}
        }
        let m = &self.messaging;
        let resources = Resources::new(&self.home);
        Ok(match name {
            "resource_list" => {
                let d: Kind = serde_json::from_value(args)?;
                resources.list(&d.kind)?
            }
            "resource_read" => {
                let d: Reference = serde_json::from_value(args)?;
                resources.read(&d.kind, &d.reference)?
            }
            "skill_read" => {
                let d: SkillRead = serde_json::from_value(args)?;
                let snap = self.resolve_mounted_skill(&d.reference)?;
                let mut include_files = d.offset.unwrap_or(0) == 0;
                let mut include_description = true;
                if let Some(budget) = self.skill_page_bytes {
                    let first_char: String = snap
                        .content
                        .chars()
                        .skip(d.offset.unwrap_or(0))
                        .take(1)
                        .collect();
                    let make_probe = |with_files: bool, with_desc: bool| {
                        let mut v = json!({
                            "reference": snap.reference,
                            "name": snap.name,
                            "content": first_char,
                            "offset": d.offset.unwrap_or(0),
                            "total_chars": snap.content.chars().count(),
                            "truncated": true,
                            "next_offset": d.offset.unwrap_or(0) + first_char.chars().count(),
                        });
                        if with_desc {
                            v["description"] = json!(snap.description);
                        }
                        if with_files {
                            v["files"] = json!(snap.files);
                        } else if d.offset.unwrap_or(0) == 0 && !snap.files.is_empty() {
                            v["files_omitted"] = json!(true);
                        }
                        v
                    };
                    if include_files
                        && serde_json::to_string(&make_probe(true, true))?.len() > budget
                    {
                        include_files = false;
                    }
                    if serde_json::to_string(&make_probe(include_files, true))?.len() > budget {
                        include_description = false;
                    }
                }
                paginate_json_bytes(
                    &snap.content,
                    d.offset,
                    d.limit,
                    self.skill_page_bytes,
                    |content, offset, total_chars, next_offset, truncated| {
                        let mut value = json!({
                            "reference": snap.reference,
                            "name": snap.name,
                            "content": content,
                            "offset": offset,
                            "total_chars": total_chars,
                            "truncated": truncated,
                            "next_offset": next_offset,
                        });
                        if include_description {
                            value["description"] = json!(snap.description);
                        }
                        if include_files {
                            value["files"] = json!(snap.files);
                        } else if offset == 0 && !snap.files.is_empty() {
                            value["files_omitted"] = json!(true);
                        }
                        value
                    },
                )?
            }
            "skill_file" => {
                let d: SkillFile = serde_json::from_value(args)?;
                let snap = self.resolve_mounted_skill(&d.reference)?;
                let raw = match snap.file_contents.get(&d.path) {
                    Some(Ok(text)) => text,
                    Some(Err(_)) => {
                        return Err(ToolError::new(
                            "unsupported_file",
                            "Supporting file is not valid UTF-8 or exceeds size limit.",
                        )
                        .into());
                    }
                    None => {
                        return Err(ToolError::new(
                            "not_found",
                            "Supporting file not found in mounted skill snapshot.",
                        )
                        .into());
                    }
                };
                paginate_json_bytes(
                    raw,
                    d.offset,
                    d.limit,
                    self.skill_page_bytes,
                    |content, offset, total_chars, next_offset, truncated| {
                        json!({
                            "reference": snap.reference,
                            "path": d.path,
                            "content": content,
                            "offset": offset,
                            "total_chars": total_chars,
                            "truncated": truncated,
                            "next_offset": next_offset,
                        })
                    },
                )?
            }
            "resource_write" => {
                self.require_resource_management()?;
                let d: Write = serde_json::from_value(args)?;

                let mut value = resources.write_with(
                    &d.kind,
                    &d.reference,
                    d.create,
                    d.data,
                    &crate::resources::WriteOptions {
                        expected_revision: d.expected_revision,
                        add: d.add,
                        remove: d.remove,
                        clear: d.clear,
                    },
                )?;
                if d.kind == "agent" {
                    let (category, name) = crate::named_ref(&d.reference)?;
                    let reference = format!("{category}/{name}");
                    let bindings = BindingStore::open(&self.home)?
                        .list_with_state()?
                        .into_iter()
                        .filter(|b| b.binding.agent == reference)
                        .collect::<Vec<_>>();
                    let enabled = bindings.iter().any(|b| b.enabled);
                    let next_steps = if bindings.is_empty() {
                        vec![
                            "Configuration saved only; this Agent is NOT enabled. Inspect principal_list/binding_list, create a kind=agent identity if needed, then agent_bind(principal, agent).",
                            "Verify binding_list contains the intended Agent identity with enabled=true before reporting it ready or assigning work.",
                        ]
                    } else if !enabled {
                        vec![
                            "Running settings exist but all identities are disabled. Call agent_set_enabled(principal, enabled=true) for the intended identity, then verify binding_list.",
                        ]
                    } else {
                        vec![
                            "At least one identity is enabled. Check each intended identity in bindings before assigning work.",
                        ]
                    };
                    value["activation"] = json!({"configured":!bindings.is_empty(),"enabled":enabled,"bindings":bindings,"next_steps":next_steps});
                }
                value
            }
            "resource_delete" => {
                self.require_resource_management()?;
                let d: Delete = serde_json::from_value(args)?;
                resources.delete(&d.kind, &d.reference, d.recursive, d.confirm)?
            }
            "provider_models" => {
                let d: ProviderReference = serde_json::from_value(args)?;
                resources.provider_models(&d.reference)?
            }
            "resource_test" => {
                let d: Reference = serde_json::from_value(args)?;
                resources.test(&d.kind, &d.reference)?
            }
            "mcp_probe" => {
                self.require_resource_management()?;
                let d: McpProbe = serde_json::from_value(args)?;
                resources.mcp_probe(&d.reference)?
            }
            "agent_mcp_list" => {
                self.require_resource_management()?;
                let d: AgentMountList = serde_json::from_value(args)?;
                resources.agent_mcps(&d.agent)?
            }
            "resource_category_list" => {
                let d: Kind = serde_json::from_value(args)?;
                serde_json::to_value(resources.category_list(&d.kind)?)?
            }
            "resource_category_create" | "resource_category_delete" => {
                self.require_resource_management()?;
                let d: Category = serde_json::from_value(args)?;
                let category = agt_core::CategoryName::new(d.category)?;
                let path = if name == "resource_category_create" {
                    resources.category_create(&d.kind, &category)?
                } else {
                    resources.category_delete(&d.kind, &category)?
                };
                json!({"category": category, "path": path})
            }
            "principal_create" => {
                self.require_resource_management()?;
                let d: Principal = serde_json::from_value(args)?;
                if m.actor.role != Role::Manager && d.kind != PrincipalKind::Agent {
                    bail!("resource management can create only Agent identities");
                }
                serde_json::to_value(m.im.create_principal(PrincipalInput {
                    id: PrincipalId::new(d.id),
                    kind: d.kind,
                    display_name: d.name,
                    metadata: json!({}),
                })?)?
            }
            "principal_list" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Directory {
                    #[serde(default)]
                    include_deleted: bool,
                }
                let d: Directory = serde_json::from_value(args)?;
                let principals = if d.include_deleted {
                    m.im.list_principals_including_deleted()?
                } else {
                    m.im.list_principals()?
                };
                json!(
                    principals.into_iter()
                        .map(|p| json!({"id":p.id,"name":p.display_name,"kind":p.kind,"deleted":p.deleted_at.is_some()}))
                        .collect::<Vec<_>>()
                )
            }
            "agent_bind" => {
                self.require_resource_management()?;
                let mut args = args;
                let fields = args.as_object_mut().expect("validated object");
                fields
                    .entry("working_directory")
                    .or_insert(json!(self.home));
                fields.entry("max_steps").or_insert(json!(0));
                let binding: Binding = serde_json::from_value(args)?;
                let store = BindingStore::open(&self.home)?;
                let binding = store.bind(binding)?;
                let status = store
                    .list_with_state()?
                    .into_iter()
                    .find(|b| b.binding.principal == binding.principal)
                    .ok_or_else(|| {
                        anyhow::anyhow!("binding changed concurrently; check binding_list")
                    })?;
                let mut value = serde_json::to_value(&status)?;
                value["next_step"] = json!(if status.enabled {
                    "Enabled. This identity can process authorized messages according to its policy."
                } else {
                    "Still disabled. Call agent_set_enabled(principal, enabled=true) before assigning work."
                });
                value
            }
            "agent_set_enabled" => {
                self.require_resource_management()?;
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Enable {
                    principal: PrincipalId,
                    enabled: bool,
                }
                let d: Enable = serde_json::from_value(args)?;
                BindingStore::open(&self.home)?.set_enabled(&d.principal, d.enabled)?;
                json!({"principal":d.principal,"enabled":d.enabled})
            }
            "agent_unbind" => {
                self.require_resource_management()?;
                let d: Target = serde_json::from_value(args)?;
                BindingStore::open(&self.home)?.unbind(&d.principal)?;
                json!({"unbound":d.principal})
            }
            "binding_list" => {
                self.require_resource_management()?;
                let _: Empty = serde_json::from_value(args)?;
                serde_json::to_value(BindingStore::open(&self.home)?.list_with_state()?)?
            }
            "direct_create" => {
                let d: Target = serde_json::from_value(args)?;
                serde_json::to_value(m.im.create_direct(&m.actor.principal, &d.principal)?)?
            }
            "group_create" => {
                let d: Group = serde_json::from_value(args)?;
                serde_json::to_value(m.im.create_group(
                    &m.actor.principal,
                    Some(d.title),
                    d.members,
                )?)?
            }
            "conversation_list" => {
                let d: ConversationList = serde_json::from_value(args)?;
                serde_json::to_value(m.im.list_conversation_entries(
                    &m.actor.principal,
                    d.include_hidden,
                    d.groups_only,
                )?)?
            }
            "conversation_hide" | "conversation_show" => {
                let d: Conversation = serde_json::from_value(args)?;
                m.im.set_conversation_hidden(
                    &d.conversation,
                    &m.actor.principal,
                    name == "conversation_hide",
                )?;
                json!({"updated":true})
            }
            "group_dissolve" => {
                let d: Conversation = serde_json::from_value(args)?;
                m.im.dissolve_group(&d.conversation, &m.actor.principal)?;
                json!({"dissolved":true})
            }
            "member_list" => {
                let d: Conversation = serde_json::from_value(args)?;
                let own = m.im.get_member(&d.conversation, &m.actor.principal)?;
                serde_json::to_value(if own.left_message_seq.is_some() {
                    vec![own]
                } else {
                    m.im.list_members(&d.conversation)?
                })?
            }
            "member_add" | "member_remove" => {
                let d: Member = serde_json::from_value(args)?;
                m.member(&d.conversation)?;
                if name == "member_add" {
                    serde_json::to_value(m.im.add_member(
                        &d.conversation,
                        &m.actor.principal,
                        &d.principal,
                    )?)?
                } else {
                    serde_json::to_value(m.im.remove_member(
                        &d.conversation,
                        &m.actor.principal,
                        &d.principal,
                    )?)?
                }
            }
            "member_role_set" => {
                let d: MemberRoleSet = serde_json::from_value(args)?;
                m.member(&d.conversation)?;
                serde_json::to_value(m.im.set_member_role(
                    &d.conversation,
                    &m.actor.principal,
                    &d.principal,
                    d.role,
                )?)?
            }
            "response_policy" => {
                let d: Policy = serde_json::from_value(args)?;
                m.member(&d.conversation)?;
                BindingStore::open(&self.home)?.set_policy(
                    &d.conversation,
                    &m.actor.principal,
                    d.policy,
                )?;
                json!({"updated":true})
            }
            "message_send" => {
                let args = direct_target(m, args)?;
                serde_json::to_value(m.send(serde_json::from_value::<MessageInput>(args)?)?)?
            }
            "message_history" => {
                let d: History = serde_json::from_value(args)?;
                serde_json::to_value(m.history(&d.conversation, d.before, d.limit)?)?
            }
            "message_inbox" => {
                let d: Inbox = serde_json::from_value(args)?;
                let mut items = Vec::new();
                for delivery in
                    m.im.deliveries(&m.actor.principal, d.pending_only, d.limit)?
                {
                    let message = m.im.get_message(&delivery.message_id)?;
                    m.member(&message.conversation_id)?;
                    items.push(json!({"id":delivery.id,"message_id":delivery.message_id,"conversation":message.conversation_id,"state":delivery.state,"run_id":delivery.run_id,"error":delivery.error}));
                }
                json!(items)
            }
            "message_ack" => {
                let d: Ack = serde_json::from_value(args)?;
                m.im.ack_delivery(d.id, &m.actor.principal)?;
                json!({"acknowledged":d.id})
            }
            "message_status" => {
                let d: MessageIdInput = serde_json::from_value(args)?;
                m.im.visible_message(&d.message_id, &m.actor.principal)?;
                json!(m.im.delivery_status(&d.message_id)?.into_iter().map(|d|json!({"principal":d.principal_id,"state":d.state,"run_id":d.run_id,"error":d.error})).collect::<Vec<_>>())
            }
            _ => bail!("unknown tool"),
        })
    }
}

/// The one id within a few edits of `given`, if exactly one is that close. Ids are
/// long and random, so a near miss is a typo, not a different conversation.
fn closest_id<'a>(given: &str, ids: &'a [String]) -> Option<&'a str> {
    if ids.iter().any(|id| id == given) {
        return None;
    }
    let limit = given.len().max(8) / 3;
    let mut best: Option<(usize, &str)> = None;
    let mut tied = false;
    for id in ids {
        let distance = edit_distance(given, id);
        match best {
            _ if distance > limit => {}
            Some((closest, _)) if distance > closest => {}
            Some((closest, _)) if distance == closest => tied = true,
            _ => {
                best = Some((distance, id));
                tied = false;
            }
        }
    }
    best.filter(|_| !tied).map(|(_, id)| id)
}

fn edit_distance(a: &str, b: &str) -> usize {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.iter().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, y) in b.iter().enumerate() {
            let above = row[j + 1];
            row[j + 1] = (diagonal + usize::from(x != y))
                .min(row[j] + 1)
                .min(above + 1);
            diagonal = above;
        }
    }
    row[b.len()]
}

/// message_send addresses either a conversation or one member; a member means the direct
/// chat with them, found or created here, after the host has authorized the send.
fn direct_target(m: &crate::Messaging, mut args: Value) -> Result<Value> {
    let principal = args.as_object_mut().and_then(|a| a.remove("principal"));
    match (args.get("conversation").and_then(Value::as_str), principal) {
        (Some(_), Some(_)) => Err(ToolError::invalid(
            Some("principal"),
            "Give either conversation or principal, not both.",
        )
        .into()),
        (None, None) => Err(ToolError::invalid(
            Some("conversation"),
            "Give conversation, or principal to send to your direct chat with that member.",
        )
        .into()),
        (Some(_), None) => Ok(args),
        (None, Some(principal)) => {
            let principal = principal
                .as_str()
                .filter(|p| !p.trim().is_empty())
                .ok_or_else(|| {
                    ToolError::invalid(Some("principal"), "principal must be a member id.")
                })?;
            let chat =
                m.im.create_direct(&m.actor.principal, &PrincipalId::new(principal))?;
            args["conversation"] = json!(chat.id);
            Ok(args)
        }
    }
}

fn schema(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    json!({"name":name,"description":description,"inputSchema":{"type":"object","properties":properties,"required":required,"additionalProperties":false}})
}
fn schemas(role: Role, resource_management: bool) -> Vec<Value> {
    let string = json!({"type":"string"});
    let mut tools = vec![
        schema(
            "message_status",
            "Inspect per-recipient processing status for a message in your conversation. Does not expose private model input or transcripts.",
            json!({"message_id":string}),
            &["message_id"],
        ),
        schema(
            "principal_list",
            "List available participant identities. Set include_deleted to resolve historical names; deleted identities cannot join new conversations.",
            json!({"include_deleted":{"type":"boolean"}}),
            &[],
        ),
        schema(
            "direct_create",
            "Create or find a private conversation between yourself and another participant.",
            json!({"principal":string}),
            &["principal"],
        ),
        schema(
            "group_create",
            "Create a group. Agent creators must have a configured workspace owner, who is automatically included as group owner; the creating Agent is an admin. Messages broadcast to current members.",
            json!({"title":string,"members":{"type":"array","items":string}}),
            &["title", "members"],
        ),
        schema(
            "conversation_list",
            "List your personal conversation entries, including read-only departed/dissolved history. groups_only lists your current groups; include_hidden finds removed entries.",
            json!({"include_hidden":{"type":"boolean"},"groups_only":{"type":"boolean"}}),
            &[],
        ),
        schema(
            "conversation_hide",
            "Remove only your conversation entry; membership, messages and Agent execution are unchanged. New messages reveal the entry again for active members.",
            json!({"conversation":string}),
            &["conversation"],
        ),
        schema(
            "conversation_show",
            "Restore your personal conversation entry without rejoining or reactivating a group.",
            json!({"conversation":string}),
            &["conversation"],
        ),
        schema(
            "group_dissolve",
            "Permanently dissolve a group you own. Retains read-only history and stops further messages; cannot be restored.",
            json!({"conversation":string}),
            &["conversation"],
        ),
        schema(
            "member_list",
            "List members of a conversation you belong to.",
            json!({"conversation":string}),
            &["conversation"],
        ),
        schema(
            "member_add",
            "Invite a participant. Requires group owner/admin membership.",
            json!({"conversation":string,"principal":string}),
            &["conversation", "principal"],
        ),
        schema(
            "member_remove",
            "Remove a participant (owner/admin only) or leave a group yourself. The group owner cannot leave or be removed; ownership transfer is not supported, so the owner can only dissolve the group with group_dissolve.",
            json!({"conversation":string,"principal":string}),
            &["conversation", "principal"],
        ),
        schema(
            "response_policy",
            "Set your own response policy in a conversation: all, mentioned, manual. Direct chats respond unless manual.",
            json!({"conversation":string,"policy":{"enum":["all","mentioned","manual"]}}),
            &["conversation", "policy"],
        ),
        schema(
            "message_send",
            "Send ordinary conversation content as your fixed identity, to a conversation or, with principal instead, to your direct chat with one member; use task_request for work whose result must be tracked, and task_report for a task report obligation. Reuse request_key only for identical content; never resend a successful message under a new key. Sending the same message again under the same key, even from a later Run, returns the first one with duplicate: true; a conflict error shows the message the key already sent. <native>In an ordinary Native chat run, a successful send to the triggering conversation suppresses automatic final publication; explicit task runs reject sends to the triggering conversation, so return the reply as your final answer there.</native> <harness>Harness runs reject sends to the triggering conversation; return the reply as your final answer there.</harness> mentions ask those members to respond: they are member ids (member_list shows ids and display names), not display names, and a wrong one is refused with the member list. Sending does not wait for agents. input_mode is steering (at the next safe tool boundary) or follow_up (after the current task); the default is steering for humans, follow_up for agents. It does not bypass response policy.",
            json!({"conversation":string,"body":string,"request_key":string,"input_mode":{"type":["string","null"],"enum":["steering","follow_up",null]},"mentions":{"type":"array","items":string},"reply_to":{"type":["string","null"],"description":"Existing message ID in this conversation. Omit or null for a new message; blank strings are treated as absent."},"principal":{"type":"string","description":"Instead of conversation: a member id, to send to your direct chat with them (found or created)."}}),
            &["body", "request_key"],
        ),
        schema(
            "message_history",
            "Read shared messages oldest-to-newest within a page. Pass next_cursor as before for older history.",
            json!({"conversation":string,"before":{"type":["string","null"],"description":"Use next_cursor from this conversation; omit/null/blank for latest page."},"limit":{"type":"integer","minimum":1,"maximum":200,"default":50}}),
            &["conversation"],
        ),
        schema(
            "message_inbox",
            "List your deliveries and processing status. Read messages through message_history.<cli> External clients acknowledge using message_ack.</cli>",
            json!({"pending_only":{"type":"boolean","default":true},"limit":{"type":"integer","minimum":1,"maximum":200,"default":50}}),
            &[],
        ),
        schema(
            "message_ack",
            "Acknowledge your pending delivery. Cannot acknowledge a hosted execution already processing.",
            json!({"id":{"type":"integer","minimum":1}}),
            &["id"],
        ),
    ];
    // Agents are never group owners, so only people see the role tool.
    if role == Role::Manager {
        tools.push(schema(
            "member_role_set",
            "Group owner only: make a member an admin, who can then add and remove members, or make an admin a member again. Ownership cannot be transferred.",
            json!({"conversation":string,"principal":string,"role":{"enum":["admin","member"]}}),
            &["conversation", "principal", "role"],
        ));
    }
    if role == Role::Manager || resource_management {
        let kind = json!({"enum":["provider","model","prompt","skill","mcp","agent","harness"]});
        tools.extend([
            schema("resource_list","List resource summaries. Secrets are redacted.",json!({"kind":kind}),&["kind"]),
            schema("resource_read","Read a resource by category/name (default category optional). Skills support @scope/package. Secrets are redacted.",json!({"kind":kind,"reference":string}),&["kind","reference"]),
            schema("resource_write","Create or update resource. Updates optionally accept expected_revision from resource_read (stale revisions return conflict). Agent add/remove objects support skills, mcps, builtin_tools arrays; additions deduplicate, removing absent references fails. Do not combine collection replacement, clear, or add/remove of the same item. clear supports Agent description/skills/mcps/builtin_tools, Model max_tokens/reasoning_effort, Harness model/reasoning_effort. These update operations are forbidden on create. data: provider create {base_url,api_key} or {base_url,api_key_env}; api_key_env names an environment variable of the running AGT process whose current value is copied into the stored credential at write time (later changes to the variable are not picked up), update any field; model create {provider,model,params?: ModelConfigUpdate}, update ModelConfigUpdate fields directly, plus provider (name or category/name) and model to point the resource at another provider or model name; Agents that use it pick the change up on their next Run. ModelConfigUpdate fields: temperature 0..2, max_tokens positive integer, timeout seconds, api_format chat-completions|responses|anthropic-messages|gemini (must match the provider; Anthropic base_url like https://api.anthropic.com/v1, Gemini https://generativelanguage.googleapis.com/v1beta), reasoning_effort none|minimal|low|medium|high|xhigh|max or a provider-specific string, tool_call boolean (Native Agents need true to use any tool), context_window. ModelConfigUpdate.context_window is the input token window (4096..2000000, default 272000) used by runtime auto compaction; it does not limit output tokens; prompt {text}; skill create {description}, update {text: full SKILL.md}; mcp single-server {mcpServers:{name:config}} where name must equal the resource name; stdio config requires an absolute cwd and a command that is a PATH program name or absolute path (relative args resolve against cwd; servers never inherit the Agent working directory); harness {engine: codex|claude-code|deepseek-harness|opencode|antigravity|pi|acp,executable: absolute path (codex, claude, dsh, opencode, agy, pi or another ACP agent command),args?: [string] and auth_method?: string (acp only),inherit_mcp_servers?: boolean (codex only; false disables the MCP servers in Codex's own config so only agt tools are offered),working_directory: absolute path,workspace?: shared|worktree (worktree isolates each session on its own Git branch under <home>/worktrees/),worktree_setup?: string (worktree mode only; optional shell command run once in each newly created worktree with AGT_WORKTREE_REPO, AGT_WORKTREE_PATH, AGT_WORKTREE_BRANCH),sandbox: read_only|workspace_write,model?: string,reasoning_effort?: string,description?: string,timeout_seconds?: 10..86400}; Harness writes require resource_management or Manager. Creating a Harness saves connection configuration; it does not install Codex or create a container. Use harness_models to discover real models and reasoning levels; use harness_session_configure to change only one Agent/chat. Changing a resource default does not change existing sessions. agent {model OR harness,prompt?,skills?,mcps?,builtin_tools?: [resource_management, task_collaboration, local_execution],description?}, Exactly one of model/harness required on create. External Agents execute only private messages or explicit mentions; their working directory comes from the harness. Agent arrays replace mounts (empty unmounts all); omitted fields unchanged. Saving configuration does not mean a running Agent has loaded it. Native self MCP/Skill updates are refreshed after the current tool batch; inspect the subsequent capability refresh result before using new tools. Other changes apply to new Runs. Categories must exist. Use exactly one of api_key/api_key_env; credentials are never returned. resource_management grants resource and Agent lifecycle management; task_collaboration separately grants asynchronous task requests, inspection, queue controls, cancellation, business replies, task_report and timers during hosted runs; explicit Native/Codex work also exposes task_await/task_yield/task_input for checkpointed suspension. task_attention is restricted to the human workspace owner. Mount task_collaboration on the requesting lead; assignees only need a valid binding. Agent writes return a configuration summary plus activation status and next_steps. Do not report an Agent ready until its intended binding has enabled=true. local_execution enables native host Bash only when the human workspace config execution.enabled is true; it is not a sandbox and is not inherited by new Agents. Codex uses its own configured execution sandbox. Creating an Agent definition does not enable it: use principal_create(kind=agent), then agent_bind; use binding_list to inspect existing identities first.",json!({"kind":kind,"reference":string,"create":{"type":"boolean"},"data":{"type":"object"},"expected_revision":{"type":"string"},"add":{"type":"object","additionalProperties":{"type":"array","items":{"type":"string"}}},"remove":{"type":"object","additionalProperties":{"type":"array","items":{"type":"string"}}},"clear":{"type":"array","items":{"type":"string"}}}),&["kind","reference","create","data"]),
            schema("resource_delete","First omit confirm (or use null) to get dependency-aware deletion plan; then pass exact ordered items as confirm. Empty array does not authorize a nonempty plan. Protects the default prompt.",json!({"kind":kind,"reference":string,"recursive":{"type":"boolean","default":false},"confirm":{"type":["array","null"],"items":string}}),&["kind","reference"]),
            schema("provider_models", "Fetch model IDs using stored Provider credentials. Calls /models; does not run inference.", json!({"reference":string}), &["reference"]),
            schema("resource_test", "Validate Provider or MCP configuration only. Does not contact servers or execute MCP commands.", json!({"kind":{"enum":["provider","mcp"]},"reference":string}), &["kind","reference"]),
            schema("mcp_probe", "Explicitly start/connect a registered MCP exactly as Runs do (stdio servers start in their configured cwd), initialize, list tools and validate their input schemas. Closes the connection; does not call tools. Unlike resource_test this executes configured server commands or contacts its URL. Does not prove business behavior; run contract tests separately.", json!({"reference":string}), &["reference"]),
            schema("agent_mcp_list", "List configured MCP mounts on an Agent. Mounts load on new Runs; Native self updates may refresh after the tool batch. There is no separate binding or discussion MCP switch: every MCP call still goes through the workspace permission policy. Mounted MCP servers are proxied through AGT for both Native and external Harness Agents.", json!({"agent":string}), &["agent"]),
            schema("resource_category_list", "List categories in a resource domain.", json!({"kind":kind}), &["kind"]),
            schema("resource_category_create", "Create a category in a resource domain.", json!({"kind":kind,"category":string}), &["kind","category"]),
            schema("resource_category_delete", "Delete an empty non-default category. Nonempty and default categories are protected.", json!({"kind":kind,"category":string}), &["kind","category"]),
        ]);
    }
    if role == Role::Manager || resource_management {
        let principal_kinds = if role == Role::Manager {
            json!({"enum":["user","agent","bot","service","other"]})
        } else {
            json!({"enum":["agent"]})
        };
        tools.extend([
            schema("principal_create","Register a new identity (resource-managed Agents may create only kind=agent). Does not enable execution: create the Agent resource, register its identity, then agent_bind. Use principal_list before creating; never reuse another Agent identity accidentally.",json!({"id":string,"name":string,"kind":principal_kinds}),&["id","name","kind"]),
            schema("agent_bind","Configure an Agent identity to run an existing Agent definition. New bindings start enabled; updating an existing disabled binding preserves disabled state, so call agent_set_enabled(true) to resume. Defaults: workspace home directory, unlimited model steps, mentioned policy. For Codex (Harness) Agents the working directory always comes from the Harness and policy all is saved as mentioned; check the returned binding. MCP tools come from the Agent definition mounts. May trigger pending authorized messages. Check binding_list first: reusing a principal updates its existing binding.",json!({"principal":string,"agent":string,"working_directory":string,"policy":{"enum":["all","mentioned","manual"]},"max_steps":{"type":"integer","description":"Deprecated compatibility field; ignored. Model steps are unlimited."}}),&["principal","agent"]),
            schema("agent_set_enabled","Enable or disable an existing binding across all conversations while preserving identity, history and running settings. Needs agent_bind first. Enabling may process pending authorized messages; disabling cancels further work, but cannot undo external requests. Disabling yourself stops your current hosted task.",json!({"principal":string,"enabled":{"type":"boolean"}}),&["principal","enabled"]),
            schema("agent_unbind","Remove an Agent identity’s running settings and disable execution; identity and messages remain. For ordinary stopping use agent_set_enabled(false) instead. Unbind before deleting a bound Agent resource. Deleting that resource then retires its last-bound identities; historical names/messages remain, but retired identities cannot be reused.",json!({"principal":string}),&["principal"]),
            schema("binding_list","List saved agent bindings, including their enabled state.",json!({}),&[]),
        ]);
    }
    tools
}

// Typed resource and business validation remains in each implementation.
fn validate_arguments(schema: &Value, args: &Value) -> std::result::Result<(), ToolError> {
    let validator =
        agt_core::tool_schema::ToolSchema::compile(schema).map_err(ToolError::from_contract)?;
    validator.validate(args).map_err(ToolError::from_contract)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConversationList {
    #[serde(default)]
    include_hidden: bool,
    #[serde(default)]
    groups_only: bool,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Kind {
    kind: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reference {
    kind: String,
    reference: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderReference {
    reference: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SkillRead {
    reference: String,
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    limit: Option<usize>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SkillFile {
    reference: String,
    path: String,
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    limit: Option<usize>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Category {
    kind: String,
    category: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Write {
    kind: String,
    reference: String,
    create: bool,
    data: Value,
    #[serde(default)]
    expected_revision: Option<String>,
    #[serde(default)]
    add: std::collections::BTreeMap<String, Vec<String>>,
    #[serde(default)]
    remove: std::collections::BTreeMap<String, Vec<String>>,
    #[serde(default)]
    clear: Vec<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Delete {
    kind: String,
    reference: String,
    #[serde(default)]
    recursive: bool,
    confirm: Option<Vec<String>>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Principal {
    id: String,
    name: String,
    kind: PrincipalKind,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
    principal: PrincipalId,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Group {
    title: String,
    members: Vec<PrincipalId>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Conversation {
    conversation: ConversationId,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Member {
    conversation: ConversationId,
    principal: PrincipalId,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MemberRoleSet {
    conversation: ConversationId,
    principal: PrincipalId,
    role: agt_im::MemberRole,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    conversation: ConversationId,
    policy: crate::ResponsePolicy,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct History {
    conversation: ConversationId,
    before: Option<String>,
    #[serde(default = "limit")]
    limit: usize,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Inbox {
    #[serde(default = "yes")]
    pending_only: bool,
    #[serde(default = "limit_u32")]
    limit: u32,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Ack {
    id: i64,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MessageIdInput {
    message_id: agt_im::MessageId,
}
fn limit() -> usize {
    50
}
fn limit_u32() -> u32 {
    50
}
fn yes() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct McpProbe {
    reference: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentMountList {
    agent: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    struct Stub;
    impl crate::WorkControl for Stub {
        fn supports_await(&self) -> bool {
            true
        }
        fn call(&self, _: &str, _: Value) -> Result<Value> {
            unreachable!()
        }
    }
    impl crate::HarnessControl for Stub {
        fn call(&self, _: &str, _: Value) -> Result<Value> {
            unreachable!()
        }
    }
    impl crate::ExecutionControl for Stub {
        fn call(&self, _: Value) -> Result<Value> {
            unreachable!()
        }
    }

    #[test]
    fn a_mistyped_conversation_id_points_to_the_one_meant() {
        let ids = vec![
            "9316daeb-4ac7-4e3b-984a-fe8b17f2f224".to_owned(),
            "371aa175-ce62-4435-a5ee-accdb16aebc2".to_owned(),
        ];
        // The typos a model made in a real game.
        for typo in [
            "9316daeb-4ac7-3e3b-984a-fe8b17f2f224",
            "9316daeb-4ac3-4e7b-984a-fe8b17f2f224",
            "9316daeb-4ac3-9e84-fe8b17f2f224",
        ] {
            assert_eq!(
                super::closest_id(typo, &ids),
                Some(ids[0].as_str()),
                "{typo}"
            );
        }
        // An exact id, or one far from every id the caller has, gets no hint.
        assert_eq!(super::closest_id(&ids[1], &ids), None);
        assert_eq!(
            super::closest_id("0f8fad5b-d9cb-469f-a165-70867728950e", &ids),
            None
        );
        // Two equally close ids are ambiguous.
        let twins = vec![
            "9316daeb-4ac7-4e3b-984a-fe8b17f2f225".to_owned(),
            "9316daeb-4ac7-4e3b-984a-fe8b17f2f226".to_owned(),
        ];
        assert_eq!(
            super::closest_id("9316daeb-4ac7-4e3b-984a-fe8b17f2f227", &twins),
            None
        );
    }

    #[test]
    fn a_later_run_resending_the_same_message_is_a_duplicate_not_a_conflict() {
        let home = tempfile::tempdir().unwrap();
        let im = agt_im::ImStore::open(home.path().join("im/im.db")).unwrap();
        for id in ["owner", "a", "b"] {
            im.create_principal(PrincipalInput {
                id: PrincipalId::new(id),
                kind: if id == "owner" {
                    PrincipalKind::User
                } else {
                    PrincipalKind::Agent
                },
                display_name: id.into(),
                metadata: json!({}),
            })
            .unwrap();
        }
        let owner = ToolService::open(
            home.path(),
            Actor {
                principal: PrincipalId::new("owner"),
                role: Role::Manager,
                automated_depth: None,
            },
        )
        .unwrap();
        let group = owner
            .call("group_create", json!({"title":"g","members":["a","b"]}))
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        // Each wake of an agent is a new Run with its own provenance.
        let agent = |run: &str, depth: u32| {
            ToolService::open(
                home.path(),
                Actor {
                    principal: PrincipalId::new("a"),
                    role: Role::Participant,
                    automated_depth: Some(depth),
                },
            )
            .unwrap()
            .with_run(Some(run.into()))
            .with_discussion(Some("d1".into()))
        };
        let send = json!({"conversation":group,"body":"请二号发言。","mentions":["b"],"request_key":"step-7"});
        let first = agent("run-1", 3)
            .call("message_send", send.clone())
            .unwrap();
        assert_eq!(first["duplicate"], false);
        let again = agent("run-2", 5)
            .call("message_send", send.clone())
            .unwrap();
        assert_eq!(again["duplicate"], true, "{again}");
        assert_eq!(again["message"]["id"], first["message"]["id"]);

        // Reusing the key for something else is refused, and the refusal names what was sent.
        let mut changed = send.clone();
        changed["mentions"] = json!([]);
        let error =
            serde_json::to_value(agent("run-3", 5).call("message_send", changed).unwrap_err())
                .unwrap();
        assert_eq!(error["code"], "conflict");
        assert_eq!(
            error["details"]["existing_message"]["id"],
            first["message"]["id"]
        );
        assert_eq!(error["details"]["existing_message"]["body"], "请二号发言。");
        assert_eq!(
            owner
                .call("message_history", json!({"conversation":group}))
                .unwrap()["messages"]
                .as_array()
                .unwrap()
                .len(),
            1,
            "the message was sent exactly once"
        );

        // A mistyped or foreign id is described as such, not as a missing role.
        let error = serde_json::to_value(
            agent("run-4", 5)
                .call(
                    "message_history",
                    json!({"conversation":"0f8fad5b-d9cb-469f-a165-70867728950e"}),
                )
                .unwrap_err(),
        )
        .unwrap();
        assert_eq!(error["code"], "permission_denied");
        assert!(
            error["message"]
                .as_str()
                .unwrap()
                .contains("not an active member of a conversation with this id"),
            "{error}"
        );
    }

    #[test]
    fn message_send_reaches_one_member_by_principal() {
        let home = tempfile::tempdir().unwrap();
        let im = agt_im::ImStore::open(home.path().join("im/im.db")).unwrap();
        for id in ["owner", "a", "b"] {
            im.create_principal(PrincipalInput {
                id: PrincipalId::new(id),
                kind: if id == "owner" {
                    PrincipalKind::User
                } else {
                    PrincipalKind::Agent
                },
                display_name: id.into(),
                metadata: json!({}),
            })
            .unwrap();
        }
        let a = ToolService::open(
            home.path(),
            Actor {
                principal: PrincipalId::new("a"),
                role: Role::Participant,
                automated_depth: Some(1),
            },
        )
        .unwrap();
        assert_eq!(
            a.send_target(&json!({"principal":"b"})),
            None,
            "nothing is created before the send"
        );
        let first = a
            .call(
                "message_send",
                json!({"principal":"b","body":"one","request_key":"k1"}),
            )
            .unwrap();
        let chat = first["message"]["conversation_id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            a.send_target(&json!({"principal":"b"})).as_deref(),
            Some(chat.as_str())
        );
        // The same chat as direct_create, on later sends too.
        assert_eq!(
            a.call("direct_create", json!({"principal":"b"})).unwrap()["id"],
            chat.as_str()
        );
        let second = a
            .call(
                "message_send",
                json!({"principal":"b","body":"two","request_key":"k2"}),
            )
            .unwrap();
        assert_eq!(second["message"]["conversation_id"], chat.as_str());
        for args in [
            json!({"principal":"b","conversation":chat,"body":"x","request_key":"k3"}),
            json!({"body":"x","request_key":"k4"}),
        ] {
            let error = serde_json::to_value(a.call("message_send", args).unwrap_err()).unwrap();
            assert_eq!(error["code"], "invalid_arguments", "{error}");
        }
    }

    #[test]
    fn a_refused_call_names_the_conversation_the_caller_is_in() {
        let home = tempfile::tempdir().unwrap();
        let im = agt_im::ImStore::open(home.path().join("im/im.db")).unwrap();
        for id in ["owner", "a"] {
            im.create_principal(PrincipalInput {
                id: PrincipalId::new(id),
                kind: if id == "owner" {
                    PrincipalKind::User
                } else {
                    PrincipalKind::Agent
                },
                display_name: id.into(),
                metadata: json!({}),
            })
            .unwrap();
        }
        let owner = ToolService::open(
            home.path(),
            Actor {
                principal: PrincipalId::new("owner"),
                role: Role::Manager,
                automated_depth: None,
            },
        )
        .unwrap();
        let chat = owner
            .call("direct_create", json!({"principal":"a"}))
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let agent = ToolService::open(
            home.path(),
            Actor {
                principal: PrincipalId::new("a"),
                role: Role::Participant,
                automated_depth: Some(1),
            },
        )
        .unwrap();
        // Change one character in the middle, as a model retyping the id might.
        let mut typo: Vec<char> = chat.chars().collect();
        let middle = typo.len() / 2;
        typo[middle] = if typo[middle] == '0' { '1' } else { '0' };
        let typo: String = typo.into_iter().collect();
        assert_ne!(typo, chat);
        let error = agent
            .call("message_history", json!({"conversation":typo}))
            .unwrap_err();
        let error = serde_json::to_value(&error).unwrap();
        assert_eq!(error["details"]["did_you_mean"], chat.as_str(), "{error}");
        assert_eq!(error["field"], "conversation");
        // A random id, close to nothing the caller is in, says nothing more.
        let error = agent
            .call(
                "message_history",
                json!({"conversation":"0f8fad5b-d9cb-469f-a165-70867728950e"}),
            )
            .unwrap_err();
        assert!(
            serde_json::to_value(&error)
                .unwrap()
                .get("details")
                .is_none()
        );
    }

    #[test]
    fn catalog_matches_every_schema() {
        let home = tempfile::tempdir().unwrap();
        agt_im::ImStore::open(home.path().join("im/im.db"))
            .unwrap()
            .create_principal(PrincipalInput {
                id: PrincipalId::new("owner"),
                kind: PrincipalKind::User,
                display_name: "owner".into(),
                metadata: json!({}),
            })
            .unwrap();
        let actor = Actor {
            principal: PrincipalId::new("owner"),
            role: Role::Manager,
            automated_depth: None,
        };
        let service = ToolService::open(home.path(), actor)
            .unwrap()
            .with_work_control(Box::new(Stub))
            .with_harness_control(Box::new(Stub))
            .with_execution_control(Box::new(Stub));
        let schemas = service.schemas();
        let names: Vec<_> = schemas
            .iter()
            .map(|s| s["name"].as_str().unwrap())
            .collect();
        let mut unique: BTreeSet<_> = names.iter().copied().collect();
        assert_eq!(unique.len(), names.len(), "duplicate schema names");
        // Memory and skill progressive-disclosure tools depend on configuration/mounts.
        let memory = crate::memory::schemas();
        unique.extend(memory.iter().map(|s| s["name"].as_str().unwrap()));
        unique.extend(["skill_read", "skill_file"]);
        let catalog: BTreeSet<_> = crate::catalog::TOOLS.iter().map(|t| t.name).collect();
        assert_eq!(catalog.len(), crate::catalog::TOOLS.len());
        assert_eq!(unique, catalog);
        // Every audience gets plain text, and only names, never parameters, differ.
        use crate::catalog::Audience;
        for audience in [Audience::Native, Audience::Harness, Audience::Everyone] {
            let seen = service.schemas_for(audience);
            assert_eq!(seen.len(), schemas.len());
            for (shown, full) in seen.iter().zip(&schemas) {
                let text = shown["description"].as_str().unwrap();
                for tag in ["native>", "harness>", "cli>"] {
                    assert!(
                        !text.contains(tag),
                        "{audience:?} {}: {text}",
                        shown["name"]
                    );
                }
                assert_eq!(shown["inputSchema"], full["inputSchema"]);
            }
        }
        let native = service.schemas_for(Audience::Native);
        let send = native.iter().find(|s| s["name"] == "message_send").unwrap();
        assert!(
            !send["description"]
                .as_str()
                .unwrap()
                .contains("Harness runs")
        );
        assert!(schemas.iter().any(|s| {
            s["description"]
                .as_str()
                .unwrap()
                .contains("Trusted human CLI calls")
        }));
    }

    #[test]
    fn skill_tools_are_scoped_to_mounted_skills() {
        let home = tempfile::tempdir().unwrap();
        let skills = agt_skill::SkillStore::new(home.path());
        let alpha = skills
            .create(agt_skill::SkillCreateOptions::new("alpha", "Alpha skill.").unwrap())
            .unwrap();
        std::fs::write(
            &alpha.path,
            "---\nname: alpha\ndescription: Alpha skill.\n---\nalpha body\n",
        )
        .unwrap();
        std::fs::create_dir_all(alpha.dir.join("references")).unwrap();
        std::fs::write(alpha.dir.join("references/info.md"), "alpha ref\n").unwrap();
        let _beta = skills
            .create(agt_skill::SkillCreateOptions::new("beta", "Beta skill.").unwrap())
            .unwrap();

        let harness = agt_harness::HarnessConfig {
            engine: "codex".into(),
            executable: std::env::current_exe().unwrap(),
            args: Vec::new(),
            auth_method: None,
            inherit_mcp_servers: true,
            working_directory: home.path().to_path_buf(),
            workspace: agt_harness::WorkspaceMode::Shared,
            worktree_setup: None,
            sandbox: agt_harness::Sandbox::ReadOnly,
            model: None,
            reasoning_effort: None,
            description: String::new(),
            timeout_seconds: 60,
        };
        agt_prompt::PromptStore::new(home.path())
            .create("default", "worker prompt")
            .unwrap();
        agt_harness::HarnessStore::new(home.path())
            .write_in(
                &agt_core::CategoryName::default(),
                "worker-h",
                &harness,
                true,
            )
            .unwrap();
        let mut agent = agt_agent::AgentConfig::external(
            "worker",
            agt_core::QualifiedRef::in_default(agt_core::HarnessId::new("worker-h")),
        )
        .unwrap();
        agent
            .skills
            .push(agt_core::ResourceRef::persisted("alpha".parse().unwrap()));
        agt_agent::AgentStore::new(home.path())
            .create_in(&agt_core::CategoryName::default(), &agent)
            .unwrap();

        let im = agt_im::ImStore::open(home.path().join("im/im.db")).unwrap();
        im.create_principal(PrincipalInput {
            id: PrincipalId::new("worker"),
            kind: PrincipalKind::Agent,
            display_name: "Worker".into(),
            metadata: json!({}),
        })
        .unwrap();
        let actor = Actor {
            principal: PrincipalId::new("worker"),
            role: Role::Participant,
            automated_depth: None,
        };
        let without = ToolService::open(home.path(), actor.clone()).unwrap();
        assert!(without.schemas().iter().all(|s| s["name"] != "skill_read"));

        let service = ToolService::open(home.path(), actor)
            .unwrap()
            .with_mounted_skills(agent.skills.clone())
            .unwrap();
        let read = service
            .call("skill_read", json!({"reference": "alpha"}))
            .unwrap();
        assert_eq!(read["reference"], "default/alpha");
        assert!(read["content"].as_str().unwrap().contains("alpha body"));
        assert_eq!(read["files"], json!(["references/info.md"]));

        let file = service
            .call(
                "skill_file",
                json!({"reference": "default/alpha", "path": "references/info.md"}),
            )
            .unwrap();
        assert_eq!(file["content"], "alpha ref\n");

        let denied = service
            .call("skill_read", json!({"reference": "default/beta"}))
            .unwrap_err();
        assert_eq!(denied.code, "permission_denied");
        assert!(
            service
                .call(
                    "skill_file",
                    json!({"reference": "default/alpha", "path": "../beta/SKILL.md"}),
                )
                .is_err()
        );
    }
}
