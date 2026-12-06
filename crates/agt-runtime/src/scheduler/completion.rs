//! Persist Run outcomes and publish replies under the existing execution fence.
use super::guarded;
use crate::TaskState;
use crate::{RunState, RuntimeError, ScheduleStore, ScheduledTask, schedule_store::now_ms};
use agt_core::CancellationToken;
use agt_im::{ConversationId, MessageId, PrincipalId};
use agt_service::{Actor, MessageInput, Messaging, Role};
use anyhow::Result;
use std::path::Path;

pub(super) fn settle(
    home: &Path,
    store: &mut ScheduleStore,
    task: &mut ScheduledTask,
    record: crate::RunRecord,
    messaging: &Messaging,
    scope: (PrincipalId, ConversationId),
    token: &CancellationToken,
) -> Result<()> {
    let (principal, conversation) = scope;
    task.run_id = Some(record.id.clone());
    if task.work_id.is_some() && !task.work_notification {
        task.finish_work_run(&record);
        store.update(task, now_ms())?;
        return Ok(());
    }
    if record.state == RunState::Completed {
        let output = record.output.as_deref().unwrap_or("");
        if token.is_canceled() {
            task.state = TaskState::Canceled;
            store.update(task, now_ms())?;
            return Ok(());
        }
        if output.trim() != "[[silent]]" {
            // Lease fencing precedes publication; no stale task may publish.
            if !store.update(task, now_ms())? {
                return Ok(());
            }
            let reply_message =
                messaging
                    .im
                    .get_message(&MessageId::new(crate::run_inputs::reply_target(
                        store, task, &record.id,
                    )?))?;
            let members: Vec<String> = messaging
                .im
                .list_members(&conversation)?
                .into_iter()
                .filter(|m| m.left_message_seq.is_none())
                .map(|m| m.principal_id.to_string())
                .collect();
            let mentions = super::mentions::resolve(output, principal.as_str(), &members)
                .into_iter()
                .map(PrincipalId::new)
                .collect();
            let reply_depth = reply_message.metadata["automated_depth"]
                .as_u64()
                .unwrap_or(0)
                .saturating_add(1)
                .min(u64::from(u32::MAX)) as u32;
            let publisher = Messaging::open(
                home,
                Actor {
                    principal,
                    role: Role::Participant,
                    automated_depth: Some(reply_depth),
                },
            )?
            .with_discussion(Some(task.discussion.clone()))
            .with_run(Some(record.id.clone()));
            if guarded(home, task, || {
                publisher
                    .send(MessageInput {
                        input_mode: None,
                        conversation,
                        body: output.into(),
                        request_key: format!("run-result:{}", record.id),
                        mentions,
                        reply_to: Some(reply_message.id),
                    })
                    .map_err(|e| {
                        RuntimeError::Im(crate::Reason::because(
                            "cannot publish scheduled reply",
                            e,
                        ))
                    })
            })
            .is_err()
            {
                task.interrupt_publication();
                store.update(task, now_ms())?;
                return Ok(());
            }
        }
        // A result handed on to a follow-up task counts as handled; if this cannot be
        // recorded, the obligation stays open and the task fails as before.
        if super::guard::guarded_store(home, task, |s| {
            crate::work::settle_continued(home, s, task)
                .map_err(|e| RuntimeError::Invalid(e.to_string()))
        })
        .unwrap_or(false)
        {
            agt_storage::wake::notify(home);
        }
        let obligation = crate::work::notification_obligation(home, store, task)?;
        task.finish_published_reply(output, obligation.as_ref());
    } else {
        task.finish_unsuccessful_reply(&record);
    }
    store.update(task, now_ms())?;
    Ok(())
}
