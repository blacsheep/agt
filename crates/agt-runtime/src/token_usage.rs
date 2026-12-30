//! Persistent token consumption ledger independent of Run lifecycle so
//! Run-less scheduling calls (`participation`, `triage`, conversation `compaction`),
//! `model_review` threads, retries, delegates, and Harness turns are all recorded.
use crate::{ModelClient, ModelEvent, ResolvedAgent, Result, RuntimeError};
use agt_core::{TokenUsage, UsageOutcome, UsagePurpose, UsageQuality, UsageSource};
use rusqlite::{params, params_from_iter};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) const SCHEMA: agt_storage::sqlite::Schema = agt_storage::sqlite::Schema {
    module: "token_usage",
    version: 1,
    ddl: "CREATE TABLE token_usage(
            unit_id TEXT PRIMARY KEY NOT NULL,
            logical_id TEXT NOT NULL,
            attempt_no INTEGER NOT NULL CHECK(attempt_no >= 1),
            unit_kind TEXT NOT NULL CHECK(unit_kind IN ('request', 'turn')),
            started_ms INTEGER NOT NULL,
            finished_ms INTEGER,
            agent_ref TEXT NOT NULL,
            principal TEXT,
            owner_engine TEXT NOT NULL,
            engine TEXT NOT NULL,
            provider_ref TEXT,
            model_ref TEXT,
            requested_model TEXT,
            reported_model TEXT,
            api_format TEXT,
            conversation_id TEXT,
            discussion_id TEXT,
            task_id TEXT,
            work_id TEXT,
            run_id TEXT,
            root_run_id TEXT,
            run_call_id INTEGER,
            approval_id TEXT,
            session_scope TEXT,
            purpose TEXT NOT NULL CHECK(purpose IN (
                'execution',
                'participation',
                'triage',
                'model_review',
                'compaction',
                'mixed'
            )),
            source TEXT NOT NULL CHECK(source IN ('provider', 'harness', 'unavailable')),
            quality TEXT NOT NULL CHECK(quality IN ('exact', 'derived', 'missing')),
            outcome TEXT NOT NULL CHECK(outcome IN ('succeeded', 'failed', 'canceled')),
            error_code TEXT,
            input INTEGER CHECK(input >= 0),
            output INTEGER CHECK(output >= 0),
            cached INTEGER CHECK(cached >= 0),
            cache_write INTEGER CHECK(cache_write >= 0),
            reasoning INTEGER CHECK(reasoning >= 0),
            total INTEGER CHECK(total >= 0),
            UNIQUE(logical_id, attempt_no));
        CREATE INDEX tu_time ON token_usage(started_ms, unit_id);
        CREATE INDEX tu_agent_time ON token_usage(agent_ref, started_ms);
        CREATE INDEX tu_purpose_time ON token_usage(purpose, started_ms);
        CREATE INDEX tu_conversation ON token_usage(conversation_id, started_ms);
        CREATE INDEX tu_run ON token_usage(run_id);",
};

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

/// Metadata attached to every recorded token usage entry.
#[derive(Clone, Debug)]
pub(crate) struct UsageMeta {
    pub(crate) logical_id: String,
    pub(crate) unit_kind: &'static str,
    pub(crate) agent_ref: String,
    pub(crate) principal: Option<String>,
    pub(crate) owner_engine: String,
    pub(crate) engine: String,
    pub(crate) conversation_id: Option<String>,
    pub(crate) discussion_id: Option<String>,
    pub(crate) task_id: Option<String>,
    pub(crate) work_id: Option<String>,
    pub(crate) run_id: Option<String>,
    pub(crate) root_run_id: Option<String>,
    pub(crate) run_call_id: Option<i64>,
    pub(crate) approval_id: Option<String>,
    pub(crate) session_scope: Option<String>,
    pub(crate) purpose: UsagePurpose,
}

impl UsageMeta {
    pub(crate) fn for_task(
        agent_ref: impl Into<String>,
        owner_engine: impl Into<String>,
        task: &crate::ScheduledTask,
        purpose: UsagePurpose,
    ) -> Self {
        Self {
            logical_id: format!("{}:{}", purpose.as_str(), uuid::Uuid::new_v4().simple()),
            unit_kind: "request",
            agent_ref: agent_ref.into(),
            principal: Some(task.principal.clone()),
            owner_engine: owner_engine.into(),
            engine: "native".into(),
            conversation_id: Some(task.conversation.clone()),
            discussion_id: Some(task.discussion.clone()),
            task_id: Some(task.id.clone()),
            work_id: task.work_id.clone(),
            run_id: None,
            root_run_id: None,
            run_call_id: None,
            approval_id: None,
            session_scope: None,
            purpose,
        }
    }

    pub(crate) fn for_run(
        record: &crate::RunRecord,
        owner_engine: impl Into<String>,
        engine: impl Into<String>,
        purpose: UsagePurpose,
    ) -> Self {
        Self {
            logical_id: format!("{}:{}", purpose.as_str(), uuid::Uuid::new_v4().simple()),
            unit_kind: "request",
            agent_ref: record.request.agent.clone(),
            principal: record
                .request
                .trigger
                .as_ref()
                .map(|t| t.principal.to_string()),
            owner_engine: owner_engine.into(),
            engine: engine.into(),
            conversation_id: record
                .request
                .trigger
                .as_ref()
                .map(|t| t.conversation_id.to_string()),
            discussion_id: None,
            task_id: None,
            work_id: None,
            run_id: Some(record.id.clone()),
            root_run_id: record
                .parent_run_id
                .clone()
                .or_else(|| Some(record.id.clone())),
            run_call_id: None,
            approval_id: None,
            session_scope: None,
            purpose,
        }
    }
}

pub(crate) fn classify_error(err: &RuntimeError) -> (UsageOutcome, Option<&'static str>) {
    match err {
        RuntimeError::Canceled | RuntimeError::Stopped(_) => {
            (UsageOutcome::Canceled, Some("canceled"))
        }
        RuntimeError::ContextWindowRejected => {
            (UsageOutcome::Failed, Some("context_window_rejected"))
        }
        RuntimeError::HttpStatus(_) => (UsageOutcome::Failed, Some("http_status")),
        RuntimeError::ModelTransient(_) => (UsageOutcome::Failed, Some("transient")),
        _ => (UsageOutcome::Failed, Some("error")),
    }
}

pub(crate) struct UsageAttempt<'a> {
    pub(crate) attempt_no: u32,
    pub(crate) started_ms: i64,
    pub(crate) finished_ms: i64,
    pub(crate) model_agent: Option<&'a ResolvedAgent>,
    pub(crate) usage: Option<&'a TokenUsage>,
    pub(crate) source: UsageSource,
    pub(crate) outcome: UsageOutcome,
    pub(crate) error_code: Option<&'a str>,
}

pub(crate) fn record_attempt(home: &Path, meta: &UsageMeta, attempt: UsageAttempt<'_>) {
    let UsageAttempt {
        attempt_no,
        started_ms,
        finished_ms,
        model_agent,
        usage,
        source,
        outcome,
        error_code,
    } = attempt;
    let quality = match usage {
        Some(u) if u.total.is_some() && (u.input.is_some() || u.output.is_some()) => {
            UsageQuality::Exact
        }
        Some(u) if u.total.is_some() => UsageQuality::Derived,
        _ => UsageQuality::Missing,
    };
    let effective_source = if quality == UsageQuality::Missing {
        UsageSource::Unavailable
    } else {
        source
    };
    let Ok(db) = crate::store::runtime_db(home) else {
        return;
    };
    let unit_id = format!("{}:{}", meta.logical_id, attempt_no);
    let provider_ref = model_agent.map(|a| a.provider.name.as_str());
    let model_ref = model_agent.map(|a| a.model.name.as_str());
    let requested_model = model_agent.map(|a| a.model.model.as_str());
    let api_format = model_agent.map(|a| format!("{:?}", a.model.api_format).to_lowercase());
    let _ = db.execute(
        "INSERT OR REPLACE INTO token_usage(
            unit_id, logical_id, attempt_no, unit_kind, started_ms, finished_ms,
            agent_ref, principal, owner_engine, engine,
            provider_ref, model_ref, requested_model, reported_model, api_format,
            conversation_id, discussion_id, task_id, work_id,
            run_id, root_run_id, run_call_id, approval_id, session_scope,
            purpose, source, quality, outcome, error_code,
            input, output, cached, cache_write, reasoning, total
        ) VALUES(
            ?1,?2,?3,?4,?5,?6,
            ?7,?8,?9,?10,
            ?11,?12,?13,NULL,?14,
            ?15,?16,?17,?18,
            ?19,?20,?21,?22,?23,
            ?24,?25,?26,?27,?28,
            ?29,?30,?31,?32,?33,?34
        )",
        params![
            unit_id,
            meta.logical_id,
            attempt_no,
            meta.unit_kind,
            started_ms,
            finished_ms,
            meta.agent_ref,
            meta.principal,
            meta.owner_engine,
            meta.engine,
            provider_ref,
            model_ref,
            requested_model,
            api_format,
            meta.conversation_id,
            meta.discussion_id,
            meta.task_id,
            meta.work_id,
            meta.run_id,
            meta.root_run_id,
            meta.run_call_id,
            meta.approval_id,
            meta.session_scope,
            meta.purpose.as_str(),
            effective_source.as_str(),
            quality.as_str(),
            outcome.as_str(),
            error_code,
            usage.and_then(|u| u.input).map(|v| v as i64),
            usage.and_then(|u| u.output).map(|v| v as i64),
            usage.and_then(|u| u.cached).map(|v| v as i64),
            usage.and_then(|u| u.cache_write).map(|v| v as i64),
            usage.and_then(|u| u.reasoning).map(|v| v as i64),
            usage.and_then(|u| u.total).map(|v| v as i64),
        ],
    );
}

/// Transparent `ModelClient` wrapper that records every actual request attempt
/// (including retries and multi-chunk summarizations) to `token_usage`.
pub(crate) struct UsageRecorder<'a> {
    home: &'a Path,
    inner: &'a mut dyn ModelClient,
    meta: UsageMeta,
    attempt: u32,
}

impl<'a> UsageRecorder<'a> {
    pub(crate) fn new(home: &'a Path, inner: &'a mut dyn ModelClient, meta: UsageMeta) -> Self {
        Self {
            home,
            inner,
            meta,
            attempt: 0,
        }
    }

    fn finish_call(
        &mut self,
        started: i64,
        agent: &ResolvedAgent,
        result: Result<Value>,
    ) -> Result<Value> {
        let finished = now_ms();
        match result {
            Ok(mut msg) => {
                let usage = msg
                    .get("_agt_usage")
                    .and_then(|v| serde_json::from_value::<TokenUsage>(v.clone()).ok())
                    .or_else(|| {
                        msg.get("_agt_total_tokens")
                            .and_then(Value::as_u64)
                            .filter(|n| *n > 0)
                            .map(TokenUsage::from_total)
                    });
                // Strip host-only structured metadata right after capturing it;
                // `_agt_total_tokens` remains for `NativeRun::request_turn` to update ContextUsage.
                if let Some(obj) = msg.as_object_mut() {
                    obj.remove("_agt_usage");
                }
                record_attempt(
                    self.home,
                    &self.meta,
                    UsageAttempt {
                        attempt_no: self.attempt,
                        started_ms: started,
                        finished_ms: finished,
                        model_agent: Some(agent),
                        usage: usage.as_ref(),
                        source: UsageSource::Provider,
                        outcome: UsageOutcome::Succeeded,
                        error_code: None,
                    },
                );
                Ok(msg)
            }
            Err(err) => {
                let (outcome, code) = classify_error(&err);
                record_attempt(
                    self.home,
                    &self.meta,
                    UsageAttempt {
                        attempt_no: self.attempt,
                        started_ms: started,
                        finished_ms: finished,
                        model_agent: Some(agent),
                        usage: None,
                        source: UsageSource::Unavailable,
                        outcome,
                        error_code: code,
                    },
                );
                Err(err)
            }
        }
    }
}

impl ModelClient for UsageRecorder<'_> {
    fn complete(
        &mut self,
        agent: &ResolvedAgent,
        messages: &[Value],
        tools: &[Value],
    ) -> Result<Value> {
        self.attempt += 1;
        let started = now_ms();
        let result = self.inner.complete(agent, messages, tools);
        self.finish_call(started, agent, result)
    }

    fn complete_stream(
        &mut self,
        agent: &ResolvedAgent,
        messages: &[Value],
        tools: &[Value],
        progress: &mut dyn FnMut(ModelEvent<'_>) -> Result<()>,
    ) -> Result<Value> {
        self.attempt += 1;
        let started = now_ms();
        let result = self.inner.complete_stream(agent, messages, tools, progress);
        self.finish_call(started, agent, result)
    }

    fn check_canceled(&self) -> Result<()> {
        self.inner.check_canceled()
    }
}

/// Optional filters for token usage summary and list queries.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct UsageFilter {
    pub agent: Option<String>,
    pub model: Option<String>,
    pub conversation: Option<String>,
    pub run_id: Option<String>,
    pub purpose: Option<String>,
    pub since_ms: Option<i64>,
    pub until_ms: Option<i64>,
    pub missing_only: bool,
    pub limit: Option<usize>,
}

/// Per-group token usage rollup separating business execution, auto-judgment, and compaction.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct UsageRow {
    pub agent_ref: String,
    pub requests: u64,
    pub reported_requests: u64,
    pub missing_requests: u64,
    pub input: u64,
    pub output: u64,
    pub cached: u64,
    pub cache_write: u64,
    pub reasoning: u64,
    pub execution_tokens: u64,
    pub participation_tokens: u64,
    pub triage_tokens: u64,
    pub model_review_tokens: u64,
    pub compaction_tokens: u64,
    pub mixed_tokens: u64,
    /// `participation + triage + model_review`
    pub judgment_tokens: u64,
    /// `judgment_tokens + compaction_tokens`
    pub auxiliary_tokens: u64,
    pub total_tokens: u64,
}

fn build_where(filter: &UsageFilter) -> (String, Vec<rusqlite::types::Value>) {
    let mut clauses = Vec::new();
    let mut args = Vec::new();
    if let Some(agent) = &filter.agent {
        let canonical = crate::canonical_agent(agent).unwrap_or_else(|_| agent.clone());
        clauses.push("agent_ref = ?");
        args.push(rusqlite::types::Value::Text(canonical));
    }
    if let Some(model) = &filter.model {
        clauses.push("(model_ref = ? OR requested_model = ?)");
        args.push(rusqlite::types::Value::Text(model.clone()));
        args.push(rusqlite::types::Value::Text(model.clone()));
    }
    if let Some(conv) = &filter.conversation {
        clauses.push("conversation_id = ?");
        args.push(rusqlite::types::Value::Text(conv.clone()));
    }
    if let Some(run_id) = &filter.run_id {
        clauses.push("(run_id = ? OR root_run_id = ?)");
        args.push(rusqlite::types::Value::Text(run_id.clone()));
        args.push(rusqlite::types::Value::Text(run_id.clone()));
    }
    if let Some(purpose) = &filter.purpose {
        clauses.push("purpose = ?");
        args.push(rusqlite::types::Value::Text(purpose.clone()));
    }
    if let Some(since) = filter.since_ms {
        clauses.push("started_ms >= ?");
        args.push(rusqlite::types::Value::Integer(since));
    }
    if let Some(until) = filter.until_ms {
        clauses.push("started_ms <= ?");
        args.push(rusqlite::types::Value::Integer(until));
    }
    if filter.missing_only {
        clauses.push("total IS NULL");
    }
    if clauses.is_empty() {
        (String::new(), args)
    } else {
        (format!("WHERE {}", clauses.join(" AND ")), args)
    }
}

/// Return per-agent usage rollups plus a workspace-wide grand total.
pub fn summary(home: &Path, filter: &UsageFilter) -> anyhow::Result<Value> {
    let db = crate::store::runtime_db(home)?;
    let (where_sql, args) = build_where(filter);
    let sql = format!(
        "SELECT
            agent_ref,
            COUNT(*),
            SUM(CASE WHEN total IS NOT NULL THEN 1 ELSE 0 END),
            SUM(CASE WHEN total IS NULL THEN 1 ELSE 0 END),
            COALESCE(SUM(input), 0),
            COALESCE(SUM(output), 0),
            COALESCE(SUM(cached), 0),
            COALESCE(SUM(cache_write), 0),
            COALESCE(SUM(reasoning), 0),
            COALESCE(SUM(CASE WHEN purpose = 'execution' THEN total ELSE 0 END), 0),
            COALESCE(SUM(CASE WHEN purpose = 'participation' THEN total ELSE 0 END), 0),
            COALESCE(SUM(CASE WHEN purpose = 'triage' THEN total ELSE 0 END), 0),
            COALESCE(SUM(CASE WHEN purpose = 'model_review' THEN total ELSE 0 END), 0),
            COALESCE(SUM(CASE WHEN purpose = 'compaction' THEN total ELSE 0 END), 0),
            COALESCE(SUM(CASE WHEN purpose = 'mixed' THEN total ELSE 0 END), 0),
            COALESCE(SUM(total), 0)
         FROM token_usage
         {where_sql}
         GROUP BY agent_ref
         ORDER BY COALESCE(SUM(total), 0) DESC, agent_ref ASC"
    );
    let mut stmt = db.prepare(&sql)?;
    let rows = stmt
        .query_map(params_from_iter(args.iter()), |r| {
            let participation: u64 = r.get::<_, i64>(10)? as u64;
            let triage: u64 = r.get::<_, i64>(11)? as u64;
            let model_review: u64 = r.get::<_, i64>(12)? as u64;
            let compaction: u64 = r.get::<_, i64>(13)? as u64;
            let judgment = participation + triage + model_review;
            Ok(UsageRow {
                agent_ref: r.get(0)?,
                requests: r.get::<_, i64>(1)? as u64,
                reported_requests: r.get::<_, i64>(2)? as u64,
                missing_requests: r.get::<_, i64>(3)? as u64,
                input: r.get::<_, i64>(4)? as u64,
                output: r.get::<_, i64>(5)? as u64,
                cached: r.get::<_, i64>(6)? as u64,
                cache_write: r.get::<_, i64>(7)? as u64,
                reasoning: r.get::<_, i64>(8)? as u64,
                execution_tokens: r.get::<_, i64>(9)? as u64,
                participation_tokens: participation,
                triage_tokens: triage,
                model_review_tokens: model_review,
                compaction_tokens: compaction,
                mixed_tokens: r.get::<_, i64>(14)? as u64,
                judgment_tokens: judgment,
                auxiliary_tokens: judgment + compaction,
                total_tokens: r.get::<_, i64>(15)? as u64,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut total = UsageRow {
        agent_ref: "total".into(),
        ..Default::default()
    };
    for row in &rows {
        total.requests += row.requests;
        total.reported_requests += row.reported_requests;
        total.missing_requests += row.missing_requests;
        total.input += row.input;
        total.output += row.output;
        total.cached += row.cached;
        total.cache_write += row.cache_write;
        total.reasoning += row.reasoning;
        total.execution_tokens += row.execution_tokens;
        total.participation_tokens += row.participation_tokens;
        total.triage_tokens += row.triage_tokens;
        total.model_review_tokens += row.model_review_tokens;
        total.compaction_tokens += row.compaction_tokens;
        total.mixed_tokens += row.mixed_tokens;
        total.judgment_tokens += row.judgment_tokens;
        total.auxiliary_tokens += row.auxiliary_tokens;
        total.total_tokens += row.total_tokens;
    }
    Ok(json!({ "total": total, "agents": rows }))
}

/// List recent individual token usage records matching `filter`.
pub fn list(home: &Path, filter: &UsageFilter) -> anyhow::Result<Vec<Value>> {
    let db = crate::store::runtime_db(home)?;
    let (where_sql, mut args) = build_where(filter);
    let limit = filter.limit.unwrap_or(50).clamp(1, 500) as i64;
    args.push(rusqlite::types::Value::Integer(limit));
    let sql = format!(
        "SELECT
            unit_id, started_ms, finished_ms, agent_ref, owner_engine, engine,
            model_ref, requested_model, conversation_id, task_id, run_id, root_run_id,
            purpose, source, quality, outcome, error_code,
            input, output, cached, cache_write, reasoning, total
         FROM token_usage
         {where_sql}
         ORDER BY started_ms DESC, unit_id DESC
         LIMIT ?"
    );
    let mut stmt = db.prepare(&sql)?;
    let rows = stmt
        .query_map(params_from_iter(args.iter()), |r| {
            Ok(json!({
                "unit_id": r.get::<_, String>(0)?,
                "started_ms": r.get::<_, i64>(1)?,
                "finished_ms": r.get::<_, Option<i64>>(2)?,
                "agent_ref": r.get::<_, String>(3)?,
                "owner_engine": r.get::<_, String>(4)?,
                "engine": r.get::<_, String>(5)?,
                "model_ref": r.get::<_, Option<String>>(6)?,
                "requested_model": r.get::<_, Option<String>>(7)?,
                "conversation_id": r.get::<_, Option<String>>(8)?,
                "task_id": r.get::<_, Option<String>>(9)?,
                "run_id": r.get::<_, Option<String>>(10)?,
                "root_run_id": r.get::<_, Option<String>>(11)?,
                "purpose": r.get::<_, String>(12)?,
                "source": r.get::<_, String>(13)?,
                "quality": r.get::<_, String>(14)?,
                "outcome": r.get::<_, String>(15)?,
                "error_code": r.get::<_, Option<String>>(16)?,
                "input": r.get::<_, Option<i64>>(17)?,
                "output": r.get::<_, Option<i64>>(18)?,
                "cached": r.get::<_, Option<i64>>(19)?,
                "cache_write": r.get::<_, Option<i64>>(20)?,
                "reasoning": r.get::<_, Option<i64>>(21)?,
                "total": r.get::<_, Option<i64>>(22)?,
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(agent: &str, purpose: UsagePurpose, owner_engine: &str, engine: &str) -> UsageMeta {
        UsageMeta {
            logical_id: format!("{}:{}", purpose.as_str(), uuid::Uuid::new_v4().simple()),
            unit_kind: if engine == "codex" { "turn" } else { "request" },
            agent_ref: agent.into(),
            principal: Some("user".into()),
            owner_engine: owner_engine.into(),
            engine: engine.into(),
            conversation_id: Some("conv-1".into()),
            discussion_id: None,
            task_id: None,
            work_id: None,
            run_id: None,
            root_run_id: None,
            run_call_id: None,
            approval_id: None,
            session_scope: None,
            purpose,
        }
    }

    #[test]
    fn summary_separates_execution_judgment_compaction_and_missing_harness_turns() {
        let home = tempfile::tempdir().unwrap();
        let now = now_ms();
        // Native agent: execution + participation (run-less) + compaction + retry failure
        let exec = meta("default/dev", UsagePurpose::Execution, "native", "native");
        record_attempt(
            home.path(),
            &exec,
            UsageAttempt {
                attempt_no: 1,
                started_ms: now,
                finished_ms: now,
                model_agent: None,
                usage: None,
                source: UsageSource::Unavailable,
                outcome: UsageOutcome::Failed,
                error_code: Some("transient"),
            },
        );
        record_attempt(
            home.path(),
            &exec,
            UsageAttempt {
                attempt_no: 2,
                started_ms: now,
                finished_ms: now,
                model_agent: None,
                usage: Some(&TokenUsage {
                    input: Some(100),
                    output: Some(50),
                    cached: Some(60),
                    cache_write: None,
                    reasoning: Some(10),
                    total: Some(150),
                }),
                source: UsageSource::Provider,
                outcome: UsageOutcome::Succeeded,
                error_code: None,
            },
        );
        let part = meta(
            "default/dev",
            UsagePurpose::Participation,
            "native",
            "native",
        );
        record_attempt(
            home.path(),
            &part,
            UsageAttempt {
                attempt_no: 1,
                started_ms: now,
                finished_ms: now,
                model_agent: None,
                usage: Some(&TokenUsage {
                    input: Some(25),
                    output: Some(5),
                    total: Some(30),
                    ..Default::default()
                }),
                source: UsageSource::Provider,
                outcome: UsageOutcome::Succeeded,
                error_code: None,
            },
        );
        let compact = meta("default/dev", UsagePurpose::Compaction, "native", "native");
        record_attempt(
            home.path(),
            &compact,
            UsageAttempt {
                attempt_no: 1,
                started_ms: now,
                finished_ms: now,
                model_agent: None,
                usage: Some(&TokenUsage {
                    input: Some(80),
                    output: Some(20),
                    total: Some(100),
                    ..Default::default()
                }),
                source: UsageSource::Provider,
                outcome: UsageOutcome::Succeeded,
                error_code: None,
            },
        );
        // Codex agent: missing turn + Native model_review billed to the Codex agent
        let turn = meta("default/coder", UsagePurpose::Mixed, "codex", "codex");
        record_attempt(
            home.path(),
            &turn,
            UsageAttempt {
                attempt_no: 1,
                started_ms: now,
                finished_ms: now,
                model_agent: None,
                usage: None,
                source: UsageSource::Unavailable,
                outcome: UsageOutcome::Succeeded,
                error_code: None,
            },
        );
        let review = meta(
            "default/coder",
            UsagePurpose::ModelReview,
            "codex",
            "native",
        );
        record_attempt(
            home.path(),
            &review,
            UsageAttempt {
                attempt_no: 1,
                started_ms: now,
                finished_ms: now,
                model_agent: None,
                usage: Some(&TokenUsage {
                    input: Some(40),
                    output: Some(10),
                    total: Some(50),
                    ..Default::default()
                }),
                source: UsageSource::Provider,
                outcome: UsageOutcome::Succeeded,
                error_code: None,
            },
        );

        let report = summary(home.path(), &UsageFilter::default()).unwrap();
        let agents: Vec<UsageRow> = serde_json::from_value(report["agents"].clone()).unwrap();
        let total: UsageRow = serde_json::from_value(report["total"].clone()).unwrap();

        let dev = agents
            .iter()
            .find(|r| r.agent_ref == "default/dev")
            .unwrap();
        assert_eq!(dev.requests, 4);
        assert_eq!(dev.reported_requests, 3);
        assert_eq!(dev.missing_requests, 1);
        assert_eq!(dev.execution_tokens, 150);
        assert_eq!(dev.participation_tokens, 30);
        assert_eq!(dev.judgment_tokens, 30);
        assert_eq!(dev.compaction_tokens, 100);
        assert_eq!(dev.auxiliary_tokens, 130);
        assert_eq!(dev.cached, 60);
        assert_eq!(dev.reasoning, 10);
        assert_eq!(dev.total_tokens, 280);

        let coder = agents
            .iter()
            .find(|r| r.agent_ref == "default/coder")
            .unwrap();
        assert_eq!(coder.requests, 2);
        assert_eq!(coder.reported_requests, 1);
        assert_eq!(coder.missing_requests, 1);
        assert_eq!(coder.model_review_tokens, 50);
        assert_eq!(coder.judgment_tokens, 50);
        assert_eq!(coder.total_tokens, 50);

        assert_eq!(total.requests, 6);
        assert_eq!(total.judgment_tokens, 80);
        assert_eq!(total.auxiliary_tokens, 180);
        assert_eq!(total.total_tokens, 330);

        let missing = list(
            home.path(),
            &UsageFilter {
                missing_only: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(missing.len(), 2);
    }

    #[test]
    fn strip_usage_never_leaves_host_metadata() {
        let mut msg = json!({
            "role": "assistant",
            "content": "hi",
            "_agt_total_tokens": 120,
            "_agt_usage": {"input": 100, "output": 20, "cached": 50, "total": 120}
        });
        let (total, usage) = agt_inference::model::take_usage(&mut msg);
        assert_eq!(total, Some(120));
        assert_eq!(usage.unwrap().cached, Some(50));
        assert!(msg.get("_agt_total_tokens").is_none());
        assert!(msg.get("_agt_usage").is_none());
    }
}
