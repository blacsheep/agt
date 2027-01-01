//! Orchestrate one claimed task: admission, context, decision or Run, settlement.
use super::{admission, backend::ScheduledEngine, completion, guard::ScheduledModel};
use crate::TaskState;
use crate::schedule_state::ClaimDeferral;
use crate::{
    MessageTrigger, ModelClient, RunRequest, Runtime, ScheduleStore, ScheduledTask,
    schedule_store::now_ms,
};
use agt_core::CancellationToken;
use agt_mcp::DefaultMcpClientFactory;
use anyhow::Result;
use serde_json::json;
use std::path::Path;

pub(crate) fn execute(
    home: &Path,
    mut task: ScheduledTask,
    model: &mut dyn ModelClient,
    token: &CancellationToken,
) -> Result<()> {
    let mut store = ScheduleStore::open(home)?;
    let Some(admitted) = admission::prepare(home, &mut store, &mut task, token)? else {
        return Ok(());
    };
    let engine = ScheduledEngine::load(home, &admitted.binding.agent, admitted.engine)?;
    let mut scheduled_model = ScheduledModel {
        inner: model,
        home: home.into(),
        task: task.clone(),
        token: token.clone(),
    };
    let mut triage_recorder = crate::token_usage::UsageRecorder::new(
        home,
        &mut scheduled_model,
        crate::token_usage::UsageMeta::for_task(
            &admitted.binding.agent,
            "native",
            &task,
            agt_core::UsagePurpose::Triage,
        ),
    );
    if engine.triage(home, &task, &mut triage_recorder)? {
        task.defer_claim(ClaimDeferral::QueueTriage);
        store.update(&task, now_ms())?;
        return Ok(());
    }
    let Some(Prepared {
        input,
        active,
        view,
    }) = prepare_input(
        home,
        &mut store,
        &mut task,
        &admitted,
        &engine,
        &mut scheduled_model,
        token,
    )?
    else {
        return Ok(());
    };
    let admission::Admission {
        binding,
        messaging,
        trigger,
        ..
    } = admitted;
    if task.state == TaskState::Evaluating {
        let view = view.expect("a Native task decides");
        let mut participation_recorder = crate::token_usage::UsageRecorder::new(
            home,
            &mut scheduled_model,
            crate::token_usage::UsageMeta::for_task(
                &binding.agent,
                "native",
                &task,
                agt_core::UsagePurpose::Participation,
            ),
        );
        return engine.evaluate(
            &mut store,
            &mut task,
            &mut participation_recorder,
            &view,
            &active,
        );
    }
    let depth = trigger.metadata["automated_depth"]
        .as_u64()
        .unwrap_or(0)
        .saturating_add(1)
        .min(u64::from(u32::MAX)) as u32;
    let mut request = RunRequest::new(&binding.agent, input);
    request.model_view = view;
    request.request_key = if !task.work_notification {
        task.work_id
            .as_ref()
            .map(|id| {
                crate::work::WorkLedger::open(home)
                    .and_then(|l| l.get(id))
                    .map(|i| crate::work::execution_key(&i))
            })
            .transpose()?
            .unwrap_or_else(|| format!("schedule:{}:{}", task.id, task.version))
    } else {
        format!("schedule:{}:{}", task.id, task.version)
    };
    request.max_steps = binding.max_steps;
    request.working_directory = binding.working_directory;
    request.trigger = Some(MessageTrigger {
        message_id: trigger.id.clone(),
        conversation_id: trigger.conversation_id.clone(),
        principal: binding.principal.clone(),
        depth,
    });
    scheduled_model.task = task.clone();
    let mut runtime = Runtime::open(home, &mut scheduled_model, &DefaultMcpClientFactory)?;
    runtime.discussion = Some(task.discussion.clone());
    runtime.scheduled_task = Some(task.clone());
    let record = runtime.run(request, token)?;
    drop(runtime);
    completion::settle(
        home,
        &mut store,
        &mut task,
        record,
        &messaging,
        (binding.principal, trigger.conversation_id),
        token,
    )
}

/// A claimed task's input: the scheduling envelope recorded with the Run, the members
/// working now, and what a Native model is shown.
struct Prepared {
    input: String,
    active: Vec<String>,
    view: Option<crate::ModelView>,
}

fn prepare_input(
    home: &Path,
    store: &mut ScheduleStore,
    task: &mut ScheduledTask,
    admitted: &admission::Admission,
    engine: &ScheduledEngine,
    model: &mut dyn ModelClient,
    token: &CancellationToken,
) -> Result<Option<Prepared>> {
    let mut compact_recorder = crate::token_usage::UsageRecorder::new(
        home,
        model,
        crate::token_usage::UsageMeta::for_task(
            &admitted.binding.agent,
            "native",
            task,
            agt_core::UsagePurpose::Compaction,
        ),
    );
    let Some(context) = engine.prepare_context(
        home,
        store,
        task,
        &admitted.messaging.im,
        &mut compact_recorder,
        token,
    )?
    else {
        return Ok(None);
    };
    let active = store.active_members(&task.conversation, &task.principal)?;
    // Only members who are working: a member who is deciding or waiting is not
    // something to wait for.
    let presence: Vec<_> = store
        .tasks()?
        .into_iter()
        .filter(|t| {
            t.conversation == task.conversation && active.contains(&t.principal) && t.is_active()
        })
        .map(|t| json!({"principal":t.principal,"state":t.state}))
        .collect();
    let history = engine.input_history(&context, task);
    let instruction =
        crate::conversation_instructions::execution(task.work_id.is_some(), task.work_notification);
    let report_obligation = crate::work::notification_obligation(home, store, task)?;
    let zone = crate::clock::zone(&agt_config::RuntimeConfig::load(home)?);
    let now = crate::clock::local(now_ms(), &zone);
    let input = ordered_input(&[
        // Same on every call in this conversation.
        ("instruction", json!(instruction)),
        ("your_principal", json!(task.principal)),
        ("conversation", json!(task.conversation)),
        ("timezone", json!(crate::clock::zone_name(&zone))),
        // Changes rarely, or only grows at its end.
        ("discussion", json!(task.discussion)),
        ("conversation_summary", context["summary"].clone()),
        (
            "context_reset_through_seq",
            context["reset_through_seq"].clone(),
        ),
        ("history", history.clone()),
        // Different on every call.
        ("report_obligation", json!(report_obligation)),
        ("last_decision", json!(task.reason)),
        ("presence", json!(&presence)),
        ("trigger", json!({"id": admitted.trigger.id})),
        ("messages", json!(admitted.batch)),
        ("now", json!(now)),
    ]);
    // Native models see sectioned text; the envelope above stays the Run's record.
    // Harness engines render their own turn input from the envelope. A decision gets
    // only the identity as instructions, and sees who is working when it may wait.
    let view = match engine {
        ScheduledEngine::Native(_) => {
            let deciding = task.state == TaskState::Evaluating;
            let zone_name = crate::clock::zone_name(&zone);
            let im = &admitted.messaging.im;
            Some(crate::ModelView {
                instructions: if deciding {
                    crate::model_input::identity(im, task, zone_name)?
                } else {
                    crate::model_input::instructions(im, task, &instruction, zone_name)?
                },
                input: crate::model_input::input(&crate::model_input::Turn {
                    summary: context["summary"].as_str().unwrap_or(""),
                    history: history.as_array().map(Vec::as_slice).unwrap_or(&[]),
                    report_obligation: report_obligation.as_ref(),
                    last_decision: crate::model_input::last_decision(task),
                    working: (deciding && !active.is_empty()).then_some(presence.as_slice()),
                    messages: &admitted.batch,
                    now: &now,
                    earlier_runs: if deciding {
                        None
                    } else {
                        Some(
                            crate::RunStore::open(home)?
                                .earlier_runs(&task.principal, &task.conversation)?,
                        )
                    },
                }),
            })
        }
        ScheduledEngine::Harness => None,
    };
    engine.validate_input(&input, view.as_ref())?;
    Ok(Some(Prepared {
        input,
        active,
        view,
    }))
}

/// A JSON object whose fields keep the given order. Model providers reuse a cached
/// prompt only up to its first changed byte, so fields that stay the same across
/// calls come first and fields that differ on every call come last.
fn ordered_input(fields: &[(&str, serde_json::Value)]) -> String {
    let body: Vec<String> = fields
        .iter()
        .map(|(key, value)| format!("{}:{value}", serde_json::Value::from(*key)))
        .collect();
    format!("{{{}}}", body.join(","))
}

#[cfg(test)]
mod input_order_tests {
    use super::ordered_input;
    use serde_json::json;

    #[test]
    fn fields_keep_their_order_and_stay_valid_json() {
        let input = ordered_input(&[
            ("z", json!(1)),
            ("a", json!({"q\"": [1]})),
            ("now", json!("t")),
        ]);
        assert_eq!(input, r#"{"z":1,"a":{"q\"":[1]},"now":"t"}"#);
        let parsed: serde_json::Value = serde_json::from_str(&input).unwrap();
        assert_eq!(parsed["a"]["q\""], json!([1]));
    }
}
