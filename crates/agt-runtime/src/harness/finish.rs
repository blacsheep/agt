//! Confirmed results, audit settlement and resumable work checkpoints.
use super::*;
impl HarnessRun<'_> {
    pub(super) fn finish(
        &self,
        record: &mut RunRecord,
        store: &mut RunStore,
        mut invocation: crate::CallRecord,
        state: &tools::ToolState,
        result: anyhow::Result<String>,
    ) -> Result<String> {
        let prepared = self.prepared;
        let sessions = &prepared.sessions;
        let scope = &prepared.scope;
        let execution_lock = &self.execution_lock;
        let session_db = &sessions.db;
        let history = &prepared.history;
        let task = self.task;
        let home = self.home;
        let session = &self.session;
        let harness = &session.config;
        let thread = &self.thread;
        if let Some(progress) = &record.progress {
            record.execution.as_mut().unwrap()["activity"] = json!({"items":progress.activities,"local_checked_at":progress.local_checked_at,"protocol_at":progress.protocol_at,"meaningful_at":progress.meaningful_at});
        }
        if result.is_ok() && thread.is_none() && !session.title.is_empty() {
            let saved = sessions.get(scope).map_err(error)?;
            if let Some(thread) = saved.session_id {
                let mut metadata_config = harness.clone();
                metadata_config.timeout_seconds = 10;
                if agt_harness::rename(&metadata_config, &thread, &session.title).is_err() {
                    record.execution.as_mut().unwrap()["title_sync_failed"] = json!(true);
                }
            }
        }
        // A completed result may win the race against a cancellation request.
        let completion_won = result.is_ok()
            && record
                .execution
                .as_ref()
                .is_some_and(|e| e["turn_status"] == "completed");
        let result = if let Some(stopped) = &state.stopped {
            let (err, code) = match stopped {
                RuntimeError::Stopped(code) => (RuntimeError::Stopped(*code), *code),
                _ => (
                    RuntimeError::Canceled,
                    crate::StopCode::CancellationRequested,
                ),
            };
            // Always preserve the runtime stop cause even if the engine subsequently returned an error.
            if let Some(termination) = &mut record.termination {
                termination.code = code;
                termination.source = code.source().into();
            } else {
                record.termination = Some(crate::Termination::new(code));
            }
            Err(err)
        } else {
            (if completion_won {
                execution_lock.check().map_err(error)
            } else {
                self.check()
            })
            .and_then(|_| {
                if state.awaiting && self.completed.get() {
                    Ok(String::new())
                } else {
                    result.map_err(error)
                }
            })
        };
        let submitted = record
            .execution
            .as_ref()
            .is_some_and(|e| e["submitted"] == true);
        if submitted {
            let now_ts = crate::schedule_store::now_ms();
            let outcome = if result.is_ok() {
                agt_core::UsageOutcome::Succeeded
            } else if matches!(
                result,
                Err(RuntimeError::Canceled | RuntimeError::Stopped(_))
            ) {
                agt_core::UsageOutcome::Canceled
            } else {
                agt_core::UsageOutcome::Failed
            };
            let mut usage_meta = crate::token_usage::UsageMeta::for_run(
                record,
                harness.engine.clone(),
                harness.engine.clone(),
                agt_core::UsagePurpose::Mixed,
            );
            usage_meta.unit_kind = "turn";
            usage_meta.session_scope = Some(scope.clone());
            usage_meta.run_call_id = Some(invocation.id);
            crate::token_usage::record_attempt(
                home,
                &usage_meta,
                crate::token_usage::UsageAttempt {
                    attempt_no: 1,
                    started_ms: invocation.started_at as i64,
                    finished_ms: now_ts,
                    model_agent: None,
                    usage: None,
                    source: agt_core::UsageSource::Unavailable,
                    outcome,
                    error_code: None,
                },
            );
        }
        invocation.finish(
            if result.is_ok() {
                crate::CallState::Succeeded
            } else if matches!(
                result,
                Err(RuntimeError::Canceled | RuntimeError::Stopped(_))
            ) {
                crate::CallState::Canceled
            } else {
                crate::CallState::Failed
            },
            result.as_ref().err().map(crate::audit::runtime_error),
        );
        store.finish_call(&invocation)?;
        record.tool_failures = state.failures;
        let output = result?;
        let save = || {
            execution_lock
                .fenced(|| {
                    session_db.execute(
                        "UPDATE harness_sessions SET through_seq=?2,source_hash=?3 WHERE scope=?1",
                        params![
                            scope,
                            task.map(|t| t.through_seq).unwrap_or(0),
                            crate::fingerprint(&serde_json::to_vec(
                                &crate::conversation_context::identity(history.iter())
                            )?)
                        ],
                    )?;
                    Ok(())
                })
                .map_err(error)
        };
        // Preserve the engine's confirmed result even if publication authorization was revoked.
        save()?;
        if state.awaiting {
            if let Some(t) = task {
                crate::scheduler::guarded(home, t, || Ok(()))?;
            }
            let session = sessions.get(scope).map_err(error)?;
            record.config_fingerprint = prepared.fingerprint(
                &session.config,
                session.worktree.as_ref(),
                &self.mcp_tools,
            )?;
            record.state = crate::RunState::Suspended;
            record.progress = None;
            store.save_checkpoint(
                record,
                &crate::work::wait::Checkpoint::External {
                    session_record: scope.clone(),
                    thread_id: session
                        .session_id
                        .ok_or_else(|| error("completed turn has no thread"))?,
                    config_fingerprint: record.config_fingerprint.clone(),
                    static_config_fingerprint: Some(
                        prepared.static_fingerprint(&session.config, session.worktree.as_ref())?,
                    ),
                },
            )?;
            execution_lock
                .finish(
                    crate::harness_sessions::ExecutionState::Succeeded,
                    Some(&output),
                )
                .map_err(error)?;
            return Ok(String::new());
        }
        execution_lock
            .finish(
                crate::harness_sessions::ExecutionState::Succeeded,
                Some(&output),
            )
            .map_err(error)?;
        Ok(output)
    }
}
