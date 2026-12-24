use super::*;
use crate::work::{TaskControl, WorkLedger, WorkState};
use agt_service::WorkControl;

fn delegate(scheduler: &mut Scheduler, chat: &str) -> String {
    let mut lead = claim(scheduler, "a");
    let control = TaskControl::hosted(
        &scheduler.home,
        Actor {
            principal: PrincipalId::new("a"),
            role: Role::Participant,
            automated_depth: Some(1),
        },
        lead.clone(),
    );
    let args = json!({"assignee":"b","conversation":chat,"input":"implement the requested fix","request_key":"work-1"});
    let item = control.call("task_request", args.clone()).unwrap();
    assert_eq!(item["state"], "queued");
    assert_eq!(
        control.call("task_request", args).unwrap()["id"],
        item["id"]
    );
    lead.state = TaskState::Completed;
    scheduler.store.update(&lead, now_ms()).unwrap();
    crate::work::reconcile(&scheduler.home).unwrap();
    scheduler.scan().unwrap();
    item["id"].as_str().unwrap().into()
}
fn claim_work(scheduler: &mut Scheduler, id: &str) -> ScheduledTask {
    renew_lease(scheduler);
    let id = format!("work:{id}");
    let now = now_ms();
    scheduler
        .store
        .claim(&id, &scheduler.owner, now)
        .unwrap()
        .unwrap_or_else(|| {
            panic!(
                "{}",
                scheduler.store.claim_state(&id, &scheduler.owner, now)
            )
        })
}
fn results(home: &Path, chat: &str) -> Vec<agt_im::Message> {
    im(home)
        .unwrap()
        .list_messages(
            &ConversationId::new(chat),
            &PrincipalId::new("user"),
            MessageListOptions {
                limit: 200,
                before: None,
                after: None,
            },
        )
        .unwrap()
        .messages
        .into_iter()
        .filter(|m| m.metadata["work_kind"] == "result")
        .collect()
}

#[test]
fn explicit_work_is_separate_and_result_wakes_only_requester() {
    let (home, user, chat) = fixture();
    let mut scheduler = begin(home.path(), &user, &chat);
    let id = delegate(&mut scheduler, &chat);
    let task = claim_work(&mut scheduler, &id);
    assert!(!task.decision_required);
    assert_eq!(task.triggers.len(), 1);
    // Existing ordinary chat cannot take the same principal's execution slot.
    let ordinary = scheduler
        .store
        .tasks()
        .unwrap()
        .into_iter()
        .find(|t| t.principal == "b" && t.work_id.is_none())
        .unwrap();
    assert!(
        scheduler
            .store
            .claim(&ordinary.id, &scheduler.owner, now_ms())
            .unwrap()
            .is_none()
    );
    execute(
        home.path(),
        task,
        &mut Answer(json!({"role":"assistant","content":"implemented and tested"})),
        &CancellationToken::new(),
    )
    .unwrap();
    assert!(results(home.path(), &chat).is_empty()); // Run completion precedes publication.
    crate::work::reconcile(home.path()).unwrap();
    crate::work::reconcile(home.path()).unwrap();
    assert_eq!(results(home.path(), &chat).len(), 1);
    assert!(matches!(
        WorkLedger::open(home.path())
            .unwrap()
            .get(&id)
            .unwrap()
            .state,
        WorkState::Succeeded { .. }
    ));
    scheduler.scan().unwrap();
    let notices: Vec<_> = scheduler
        .store
        .tasks()
        .unwrap()
        .into_iter()
        .filter(|t| t.work_notification)
        .collect();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].principal, "a");
    assert!(!notices[0].decision_required);
    assert!(quiet_ready(&notices[0], now_ms(), now_ms()));
}

#[test]
fn task_run_that_posts_its_result_is_told_to_answer_instead() {
    struct PostThenAnswer {
        chat: String,
        step: usize,
    }
    impl ModelClient for PostThenAnswer {
        fn complete(
            &mut self,
            _: &ResolvedAgent,
            messages: &[Value],
            _: &[Value],
        ) -> crate::Result<Value> {
            self.step += 1;
            if self.step == 1 {
                let args =
                    json!({"conversation":self.chat,"body":"my findings","request_key":"post"});
                return Ok(
                    json!({"role":"assistant","tool_calls":[{"id":"post","type":"function","function":{"name":"framework_message_send","arguments":args.to_string()}}]}),
                );
            }
            let result: Value =
                serde_json::from_str(messages.last().unwrap()["content"].as_str().unwrap())
                    .unwrap();
            assert_eq!(result["code"], "task_result_required", "{result}");
            Ok(json!({"role":"assistant","content":"my findings"}))
        }
    }
    let (home, user, chat) = fixture();
    let mut scheduler = begin(home.path(), &user, &chat);
    let id = delegate(&mut scheduler, &chat);
    let task = claim_work(&mut scheduler, &id);
    execute(
        home.path(),
        task,
        &mut PostThenAnswer {
            chat: chat.clone(),
            step: 0,
        },
        &CancellationToken::new(),
    )
    .unwrap();
    crate::work::reconcile(home.path()).unwrap();
    crate::work::reconcile(home.path()).unwrap();
    let published = results(home.path(), &chat);
    assert_eq!(published.len(), 1);
    assert!(published[0].body.contains("my findings"));
    assert!(matches!(
        WorkLedger::open(home.path())
            .unwrap()
            .get(&id)
            .unwrap()
            .state,
        WorkState::Succeeded { .. }
    ));
}

#[test]
fn publication_ack_failure_replays_message_without_reexecuting() {
    let (home, user, chat) = fixture();
    let mut scheduler = begin(home.path(), &user, &chat);
    let id = delegate(&mut scheduler, &chat);
    let task = claim_work(&mut scheduler, &id);
    execute(
        home.path(),
        task,
        &mut Answer(json!({"role":"assistant","content":"\"".repeat(200_000)})),
        &CancellationToken::new(),
    )
    .unwrap();
    scheduler.store.connection.execute_batch("CREATE TRIGGER reject_ack BEFORE UPDATE ON work_publications WHEN NEW.message_id IS NOT NULL BEGIN SELECT RAISE(ABORT,'injected crash window'); END;").unwrap();
    crate::work::reconcile(home.path()).unwrap();
    assert_eq!(results(home.path(), &chat).len(), 1);
    let notice = results(home.path(), &chat).remove(0);
    assert!(serde_json::to_string(&notice.body).unwrap().len() < 120 * 1024);
    assert!(notice.body.contains("truncated"));
    assert_eq!(
        WorkLedger::open(home.path())
            .unwrap()
            .pending_publications(10)
            .unwrap()
            .len(),
        1
    );
    scheduler
        .store
        .connection
        .execute_batch("DROP TRIGGER reject_ack;")
        .unwrap();
    crate::work::reconcile(home.path()).unwrap();
    assert_eq!(results(home.path(), &chat).len(), 1);
    assert!(
        WorkLedger::open(home.path())
            .unwrap()
            .pending_publications(10)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        crate::RunStore::open(home.path())
            .unwrap()
            .list(100)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn unbound_run_claim_fails_as_not_started_and_is_never_requeued() {
    let (home, user, chat) = fixture();
    let mut scheduler = begin(home.path(), &user, &chat);
    let id = delegate(&mut scheduler, &chat);
    let mut task = claim_work(&mut scheduler, &id);
    let mut request = RunRequest::new("b", "never reached the engine");
    request.request_key = crate::work::run_key(&id);
    let mut runs = crate::RunStore::open(home.path()).unwrap();
    let (run, _) = runs.claim(&request, None).unwrap(); // Crash before the work association.
    task.state = TaskState::Interrupted;
    scheduler.store.update(&task, now_ms()).unwrap();
    crate::work::reconcile(home.path()).unwrap();
    let item = WorkLedger::open(home.path()).unwrap().get(&id).unwrap();
    assert!(
        matches!(item.state, WorkState::Failed { .. }),
        "{:?}",
        item.state
    );
    let termination = item.termination.unwrap();
    assert_eq!(termination.code, crate::StopCode::ExecutionOwnerLost);
    assert_eq!(termination.side_effects, "not_started");
    let run = runs.get(&run.id).unwrap();
    assert_eq!(run.state, RunState::Failed);
    assert!(!crate::work::runnable(home.path(), &scheduler.store, &task).unwrap());
    assert_eq!(results(home.path(), &chat).len(), 1);
}

#[test]
fn lost_scheduler_marks_bound_run_unknown_and_the_owner_can_resolve_agent_work() {
    check_lost_work("failed", true);
}

#[test]
fn published_report_does_not_verify_lost_work_or_retry_it_after_restart() {
    check_lost_work("succeeded", false);
}

fn check_lost_work(outcome: &str, private: bool) {
    let (home, user, chat) = fixture();
    let mut scheduler = begin(home.path(), &user, &chat);
    let destination = if private {
        im(home.path())
            .unwrap()
            .create_direct(&PrincipalId::new("a"), &PrincipalId::new("b"))
            .unwrap()
            .id
            .to_string()
    } else {
        chat
    };
    let id = delegate(&mut scheduler, &destination);
    let task = claim_work(&mut scheduler, &id);
    let mut request = RunRequest::new("b", "executing when the scheduler died");
    request.request_key = crate::work::run_key(&id);
    let mut runs = crate::RunStore::open(home.path()).unwrap();
    let (run, _) = runs.claim(&request, None).unwrap();
    crate::work::bind_run(home.path(), &task, &run).unwrap();
    // It had started a tool, so whatever it changed is unknown.
    runs.start_call(crate::CallRecord::new(&run, Some("write_file"), json!({})))
        .unwrap();
    // A new scheduler takes over after the old lease expired.
    assert!(
        scheduler
            .store
            .acquire(
                "scheduler:next",
                now_ms() + 2 * crate::schedule_store::LEASE_MS
            )
            .unwrap()
    );
    let run = runs.get(&run.id).unwrap();
    assert_eq!(run.state, RunState::OutcomeUnknown);
    assert_eq!(
        run.termination.unwrap().code,
        crate::StopCode::SchedulerLeaseLost
    );
    crate::work::reconcile(home.path()).unwrap();
    let operator = |role| {
        TaskControl::local(
            home.path(),
            Actor {
                principal: PrincipalId::new("user"),
                role,
                automated_depth: None,
            },
        )
    };
    // Without Manager rights the owner is just a non-member.
    assert!(
        operator(Role::Participant)
            .call("task_get", json!({"task_id":id}))
            .is_err()
    );
    let owner = operator(Role::Manager);
    let get = || owner.call("task_get", json!({"task_id":id})).unwrap();
    if !private {
        let report = json!({
            "task_id":id, "expected_revision":get()["revision"],
            "body":"Independent inspection finished"
        });
        owner.call("task_report", report).unwrap();
        crate::work::reconcile(home.path()).unwrap();
        assert_eq!(get()["report"]["state"], "published");
        assert_eq!(get()["requester_notification"], "handled");
    }
    let item = get();
    assert_eq!(item["state"], "outcome_unknown");
    assert_eq!(item["execution_status"], "outcome_unknown");
    let status = || {
        let store = ScheduleStore::open(home.path()).unwrap();
        json!(store.snapshot().unwrap())
    };
    let history = scheduler.store.get(&task.id).unwrap();
    assert_eq!(history.state, TaskState::Interrupted);
    assert_eq!(history.reason.as_deref(), Some("coordinator lease expired"));
    assert_eq!(status()["work_outcomes"][&task.id], "outcome_unknown");
    let verify = json!({
        "task_id":id, "expected_revision":item["revision"],
        "outcome":outcome, "evidence":"checked actual files"
    });
    assert!(
        operator(Role::Participant)
            .call("task_resolve", verify.clone())
            .is_err()
    );
    let resolved = owner.call("task_resolve", verify).unwrap();
    assert_eq!(resolved["resolution"]["outcome"], outcome);
    crate::work::reconcile(home.path()).unwrap();
    let mut reopened = ScheduleStore::open(home.path()).unwrap();
    let restart = now_ms() + 4 * crate::schedule_store::LEASE_MS;
    assert!(reopened.acquire("scheduler:restart", restart).unwrap());
    crate::work::reconcile(home.path()).unwrap();
    let snapshot = status();
    assert_eq!(snapshot["work_outcomes"][&task.id], outcome);
    assert!(!snapshot.to_string().contains("checked actual files"));
    assert_eq!(json!(reopened.get(&task.id).unwrap()), json!(history));
    assert_eq!(runs.get(&run.id).unwrap().state, RunState::OutcomeUnknown);
    assert!(!crate::work::runnable(home.path(), &reopened, &history).unwrap());
    let listed = owner
        .call("task_list", json!({"conversation":destination}))
        .unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 1);
    for view in [get(), listed[0].clone()] {
        assert_eq!(view["state"], "outcome_unknown");
        assert_eq!(view["execution_status"], outcome);
        assert_eq!(view["resolution"]["evidence"], "checked actual files");
    }
    let args = json!({
        "task_id":id, "expected_revision":get()["revision"],
        "reason":"checked effects", "request_key":"manual-retry"
    });
    let retry = owner.call("task_retry", args);
    if outcome == "failed" {
        assert_eq!(retry.unwrap()["request"]["retry_of"], id);
    } else {
        assert!(retry.is_err());
    }
}

#[test]
fn failed_work_binding_closes_the_claimed_run() {
    let (home, user, chat) = fixture();
    let mut scheduler = begin(home.path(), &user, &chat);
    let id = delegate(&mut scheduler, &chat);
    let task = claim_work(&mut scheduler, &id);
    let mut request = RunRequest::new("b", "wrong key cannot bind");
    request.request_key = format!("work:{id}:attempt:9");
    let mut model = Answer(json!({"role":"assistant","content":"unreachable"}));
    let mut runtime =
        crate::Runtime::open(home.path(), &mut model, &agt_mcp::DefaultMcpClientFactory).unwrap();
    runtime.scheduled_task = Some(task);
    let error = runtime
        .run(request.clone(), &CancellationToken::new())
        .unwrap_err();
    assert!(
        error.to_string().contains("cannot bind work Run"),
        "{error}"
    );
    drop(runtime);
    let run = crate::RunStore::open(home.path())
        .unwrap()
        .by_request_key(&request.request_key)
        .unwrap()
        .unwrap();
    assert_eq!(run.state, RunState::Failed);
    assert_eq!(run.model_steps, 0);
}

#[test]
fn reconcile_leaves_a_live_claim_for_its_job_to_bind() {
    let (home, user, chat) = fixture();
    let mut scheduler = begin(home.path(), &user, &chat);
    let id = delegate(&mut scheduler, &chat);
    let task = claim_work(&mut scheduler, &id);
    // The job has claimed its Run but not yet bound it when the scheduler reconciles.
    let mut request = RunRequest::new("b", "bind after reconcile");
    request.request_key = crate::work::run_key(&id);
    let (run, _) = crate::RunStore::open(home.path())
        .unwrap()
        .claim(&request.normalize().unwrap(), None)
        .unwrap();
    crate::work::reconcile(home.path()).unwrap();
    let item = crate::work::read(&scheduler.store.connection, &id).unwrap();
    assert_eq!(item.state, crate::work::WorkState::Queued);
    crate::work::bind_run(home.path(), &task, &run).unwrap();
    let item = crate::work::read(&scheduler.store.connection, &id).unwrap();
    assert_eq!(
        item.state,
        crate::work::WorkState::Running { run_id: run.id }
    );
}

#[test]
fn work_that_used_no_tool_fails_cleanly_when_the_scheduler_stops() {
    let (home, user, chat) = fixture();
    let mut scheduler = begin(home.path(), &user, &chat);
    let id = delegate(&mut scheduler, &chat);
    let task = claim_work(&mut scheduler, &id);
    let mut request = RunRequest::new("b", "thinking when the scheduler died");
    request.request_key = crate::work::run_key(&id);
    let mut runs = crate::RunStore::open(home.path()).unwrap();
    let (run, _) = runs.claim(&request, None).unwrap();
    crate::work::bind_run(home.path(), &task, &run).unwrap();
    assert!(
        scheduler
            .store
            .acquire(
                "scheduler:next",
                now_ms() + 2 * crate::schedule_store::LEASE_MS
            )
            .unwrap()
    );
    // No tool ran, so nothing outside the Run changed: no person has to resolve it.
    let run = runs.get(&run.id).unwrap();
    assert_eq!(run.state, RunState::Failed);
    assert_eq!(run.termination.unwrap().side_effects, "not_started");
    crate::work::reconcile(home.path()).unwrap();
    let item = WorkLedger::open(home.path()).unwrap().get(&id).unwrap();
    assert!(
        matches!(item.state, WorkState::Failed { .. }),
        "{:?}",
        item.state
    );
}

#[test]
fn manual_disabled_and_reset_do_not_start_pending_work() {
    let (home, user, chat) = fixture();
    let mut scheduler = begin(home.path(), &user, &chat);
    let id = delegate(&mut scheduler, &chat);
    let task = scheduler.store.get(&format!("work:{id}")).unwrap();
    let bindings = BindingStore::open(home.path()).unwrap();
    bindings.set_enabled(&PrincipalId::new("b"), false).unwrap();
    assert!(!crate::work::runnable(home.path(), &scheduler.store, &task).unwrap());
    scheduler.tick(false).unwrap();
    assert_eq!(
        WorkLedger::open(home.path())
            .unwrap()
            .get(&id)
            .unwrap()
            .state,
        WorkState::Queued
    );
    bindings.set_enabled(&PrincipalId::new("b"), true).unwrap();
    bindings
        .set_policy(
            &ConversationId::new(&chat),
            &PrincipalId::new("b"),
            ResponsePolicy::Manual,
        )
        .unwrap();
    assert!(!crate::work::runnable(home.path(), &scheduler.store, &task).unwrap());
    reset_conversation_context(home.path(), &chat, "user").unwrap();
    crate::work::reconcile(home.path()).unwrap();
    assert!(matches!(
        WorkLedger::open(home.path())
            .unwrap()
            .get(&id)
            .unwrap()
            .state,
        WorkState::Canceled { .. }
    ));
    assert!(results(home.path(), &chat).is_empty());
}

#[test]
fn task_access_and_creation_require_fixed_authorization() {
    let (home, user, chat) = fixture();
    let mut scheduler = begin(home.path(), &user, &chat);
    let id = delegate(&mut scheduler, &chat);
    let actor = |name| Actor {
        principal: PrincipalId::new(name),
        role: Role::Participant,
        automated_depth: None,
    };
    assert!(
        TaskControl::local(home.path(), actor("user"))
            .call("task_get", json!({"task_id":id}))
            .is_err()
    );
    assert!(
        TaskControl::local(home.path(), actor("a"))
            .call("task_get", json!({"task_id":id}))
            .is_ok()
    );
    assert!(
        TaskControl::local(home.path(), actor("a"))
            .call(
                "task_request",
                json!({"assignee":"b","conversation":chat,"input":"untrusted", "request_key":"new"})
            )
            .is_err()
    );
    let old = scheduler
        .store
        .tasks()
        .unwrap()
        .into_iter()
        .find(|t| t.principal == "a" && t.work_id.is_none())
        .unwrap();
    assert!(
        TaskControl::hosted(home.path(), actor("a"), old)
            .call(
                "task_request",
                json!({"assignee":"b","conversation":chat,"input":"stale", "request_key":"new"})
            )
            .is_err()
    );
}

fn mount_tasks(home: &Path, agent: &str) {
    AgentStore::new(home)
        .update_in(&agt_core::CategoryName::default(), agent, |config| {
            config
                .builtin_tools
                .push(agt_agent::BuiltinTool::TaskCollaboration);
            Ok(())
        })
        .unwrap();
}

#[test]
fn native_tools_delegate_across_chats_and_report_back_to_origin() {
    struct Script {
        step: usize,
        operation: &'static str,
        args: Value,
    }
    impl ModelClient for Script {
        fn complete(
            &mut self,
            _: &ResolvedAgent,
            messages: &[Value],
            tools: &[Value],
        ) -> crate::Result<Value> {
            assert!(
                tools
                    .iter()
                    .any(|t| t["function"]["name"] == "framework_task_request")
            );
            assert!(
                !tools
                    .iter()
                    .any(|t| t["function"]["name"] == "framework_resource_write")
            );
            self.step += 1;
            if self.step == 1 {
                Ok(
                    json!({"role":"assistant","tool_calls":[{"id":"task-tool","type":"function","function":{"name":self.operation,"arguments":self.args.to_string()}}]}),
                )
            } else {
                let result: Value =
                    serde_json::from_str(messages.last().unwrap()["content"].as_str().unwrap())
                        .unwrap();
                assert!(result.get("code").is_none(), "{result}");
                Ok(json!({"role":"assistant","content":"request processed"}))
            }
        }
    }
    let (home, user, chat) = fixture();
    mount_tasks(home.path(), "a");
    let a = ToolService::open(
        home.path(),
        Actor {
            principal: PrincipalId::new("a"),
            role: Role::Participant,
            automated_depth: None,
        },
    )
    .unwrap();
    let direct = a.call("direct_create", json!({"principal":"b"})).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut scheduler = begin(home.path(), &user, &chat);
    let lead = claim(&mut scheduler, "a");
    execute(home.path(),lead,&mut Script{step:0,operation:"framework_task_request",args:json!({"assignee":"b","conversation":direct,"input":"implement fix","request_key":"native"})},&CancellationToken::new()).unwrap();
    let item = WorkLedger::open(home.path())
        .unwrap()
        .pending_execution()
        .unwrap()
        .remove(0);
    assert_eq!(item.request.origin_conversation, chat);
    crate::work::reconcile(home.path()).unwrap();
    scheduler.scan().unwrap();
    let task = claim_work(&mut scheduler, &item.id);
    execute(
        home.path(),
        task,
        &mut Answer(json!({"role":"assistant","content":"fix verified"})),
        &CancellationToken::new(),
    )
    .unwrap();
    crate::work::reconcile(home.path()).unwrap();
    scheduler.scan().unwrap();
    let notice = scheduler
        .store
        .tasks()
        .unwrap()
        .into_iter()
        .find(|t| t.work_notification)
        .unwrap();
    let notice = scheduler
        .store
        .claim(&notice.id, &scheduler.owner, now_ms())
        .unwrap()
        .unwrap();
    execute(home.path(),notice,&mut Script{step:0,operation:"framework_task_report",args:json!({"task_id":item.id,"expected_revision":WorkLedger::open(home.path()).unwrap().get(&item.id).unwrap().revision,"body":"The delegated fix is verified."})},&CancellationToken::new()).unwrap();
    scheduler.tick(false).unwrap();

    let messages = im(home.path())
        .unwrap()
        .list_messages(
            &ConversationId::new(&chat),
            &PrincipalId::new("user"),
            MessageListOptions {
                limit: 100,
                before: None,
                after: None,
            },
        )
        .unwrap()
        .messages;
    assert!(
        messages
            .iter()
            .any(|m| m.body == "The delegated fix is verified.")
    );
    assert!(
        WorkLedger::open(home.path())
            .unwrap()
            .inbox("a", 0, 20)
            .unwrap()
            .is_empty()
    );
}

#[cfg(unix)]
#[test]
fn codex_dynamic_task_tool_uses_same_durable_contract() {
    let (home, user, chat) = external_fixture();
    mount_tasks(home.path(), "a");
    let executable = home.path().join("codex-fixture");
    let script=std::fs::read_to_string(&executable).unwrap()
        .replace("if 'TOOL' in text:","if 'question' in text:")
        .replace("'tool':'framework_resource_list','arguments':{'kind':'agent'}", &format!("'tool':'framework_task_request','arguments':{}",json!({"assignee":"b","conversation":chat,"input":"codex delegated fix","request_key":"codex-tool"})));
    std::fs::write(&executable, script).unwrap();
    let direct = user
        .call("direct_create", json!({"principal":"a"}))
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut scheduler = begin(home.path(), &user, &direct);
    let task = claim(&mut scheduler, "a");
    execute(
        home.path(),
        task,
        &mut Answer(json!({})),
        &CancellationToken::new(),
    )
    .unwrap();
    let items = WorkLedger::open(home.path())
        .unwrap()
        .pending_execution()
        .unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].request.requester, "a");
    let runs = crate::RunStore::open(home.path())
        .unwrap()
        .list(10)
        .unwrap();
    assert_eq!(runs[0].state, RunState::Completed);
    assert_eq!(runs[0].tool_failures, 0);
}

#[test]
fn failure_reaches_disabled_requester_without_triggering_a_run() {
    let (home, user, chat) = fixture();
    let mut scheduler = begin(home.path(), &user, &chat);
    let id = delegate(&mut scheduler, &chat);
    let task = claim_work(&mut scheduler, &id);
    // A silent task is a failed explicit request, not a discarded conversation turn.
    execute(
        home.path(),
        task,
        &mut Answer(json!({"role":"assistant","content":"[[silent]]"})),
        &CancellationToken::new(),
    )
    .unwrap();
    BindingStore::open(home.path())
        .unwrap()
        .set_enabled(&PrincipalId::new("a"), false)
        .unwrap();
    crate::work::reconcile(home.path()).unwrap();
    assert!(matches!(
        WorkLedger::open(home.path())
            .unwrap()
            .get(&id)
            .unwrap()
            .state,
        WorkState::Failed { .. }
    ));
    assert_eq!(results(home.path(), &chat).len(), 1);
    assert_eq!(
        WorkLedger::open(home.path())
            .unwrap()
            .inbox("a", 0, 20)
            .unwrap()
            .len(),
        1
    );
    scheduler.scan().unwrap();
    assert!(
        !scheduler
            .store
            .candidates()
            .unwrap()
            .iter()
            .any(|t| t.work_notification)
    );
    BindingStore::open(home.path())
        .unwrap()
        .set_enabled(&PrincipalId::new("a"), true)
        .unwrap();
    scheduler.scan().unwrap();
    assert!(
        scheduler
            .store
            .candidates()
            .unwrap()
            .iter()
            .any(|t| t.work_notification)
    );
}

#[cfg(unix)]
#[test]
fn codex_assignee_completes_work_and_reports_to_human_requester() {
    let (home, user, chat) = external_fixture();
    let mut scheduler = begin(home.path(), &user, &chat);
    let source = scheduler
        .store
        .tasks()
        .unwrap()
        .into_iter()
        .find(|t| t.principal == "a")
        .unwrap()
        .message;
    let control = TaskControl::local(
        home.path(),
        Actor {
            principal: PrincipalId::new("user"),
            role: Role::Manager,
            automated_depth: None,
        },
    );
    let item=control.call("task_request",json!({"assignee":"a","conversation":chat,"input":"implement and test","request_key":"codex-assignee","source_message":source})).unwrap();
    let id = item["id"].as_str().unwrap();
    crate::work::reconcile(home.path()).unwrap();
    scheduler.scan().unwrap();
    let task = claim_work(&mut scheduler, id);
    execute(
        home.path(),
        task,
        &mut Answer(json!({})),
        &CancellationToken::new(),
    )
    .unwrap();
    crate::work::reconcile(home.path()).unwrap();
    let result = control.call("task_get", json!({"task_id":id})).unwrap();
    assert_eq!(result["state"], "succeeded");
    assert_eq!(result["output"], "fixture final answer");
    assert_eq!(result["publication"], "published");
    assert_eq!(results(home.path(), &chat).len(), 1);
    let run = crate::RunStore::open(home.path())
        .unwrap()
        .get(result["run_id"].as_str().unwrap())
        .unwrap();
    assert_eq!(run.execution.as_ref().unwrap()["engine"], "codex");
}

#[cfg(unix)]
#[test]
fn disconnected_codex_work_is_unknown_and_cannot_be_retried() {
    let (home, user, chat) = external_fixture();
    let mut scheduler = begin(home.path(), &user, &chat);
    let source = scheduler
        .store
        .tasks()
        .unwrap()
        .into_iter()
        .find(|t| t.principal == "a")
        .unwrap()
        .message;
    let control = TaskControl::local(
        home.path(),
        Actor {
            principal: PrincipalId::new("user"),
            role: Role::Manager,
            automated_depth: None,
        },
    );
    let item=control.call("task_request",json!({"assignee":"a","conversation":chat,"input":"DISCONNECT","request_key":"codex-assignee","source_message":source})).unwrap();
    let id = item["id"].as_str().unwrap();
    crate::work::reconcile(home.path()).unwrap();
    scheduler.scan().unwrap();
    let task = claim_work(&mut scheduler, id);
    execute(
        home.path(),
        task,
        &mut Answer(json!({})),
        &CancellationToken::new(),
    )
    .ok();
    crate::work::reconcile(home.path()).unwrap();
    let result = control.call("task_get", json!({"task_id":id})).unwrap();
    assert_eq!(result["state"], "outcome_unknown");
    assert!(control.call("task_retry",json!({"task_id":id,"expected_revision":result["revision"],"request_key":"unsafe-retry","reason":"retry"})).is_err());
}

#[test]
fn task_listing_filters_before_pagination_and_exposes_safe_timeline() {
    let (home, user, chat) = fixture();
    let scheduler = begin(home.path(), &user, &chat);
    let source = scheduler
        .store
        .tasks()
        .unwrap()
        .into_iter()
        .find(|t| t.principal == "a")
        .unwrap()
        .message;
    let control = TaskControl::local(
        home.path(),
        Actor {
            principal: PrincipalId::new("user"),
            role: Role::Manager,
            automated_depth: None,
        },
    );
    for key in ["first", "second"] {
        control.call("task_request",json!({"assignee":"a","conversation":chat,"input":key,"request_key":key,"source_message":source})).unwrap();
    }
    let first = control
        .call("task_list", json!({"conversation":chat,"limit":1}))
        .unwrap();
    let second = control
        .call(
            "task_list",
            json!({"conversation":chat,"limit":1,"before":first[0]["list_cursor"]}),
        )
        .unwrap();
    assert_ne!(first[0]["id"], second[0]["id"]);
    assert!(first[0]["timeline"].is_array());
    assert_eq!(
        control
            .call("task_list", json!({"conversation":"unrelated"}))
            .unwrap(),
        json!([])
    );
}

#[cfg(unix)]
#[test]
fn completed_codex_without_durable_result_requires_verification() {
    let (home, user, chat) = external_fixture();
    let mut scheduler = begin(home.path(), &user, &chat);
    let source = scheduler
        .store
        .tasks()
        .unwrap()
        .into_iter()
        .find(|t| t.principal == "a")
        .unwrap()
        .message;
    let control = TaskControl::local(
        home.path(),
        Actor {
            principal: PrincipalId::new("user"),
            role: Role::Manager,
            automated_depth: None,
        },
    );
    let item=control.call("task_request",json!({"assignee":"a","conversation":chat,"input":"EMPTY","request_key":"codex-assignee","source_message":source})).unwrap();
    let id = item["id"].as_str().unwrap();
    crate::work::reconcile(home.path()).unwrap();
    scheduler.scan().unwrap();
    let task = claim_work(&mut scheduler, id);
    execute(
        home.path(),
        task,
        &mut Answer(json!({})),
        &CancellationToken::new(),
    )
    .ok();
    crate::work::reconcile(home.path()).unwrap();
    let result = control.call("task_get", json!({"task_id":id})).unwrap();
    assert_eq!(result["state"], "outcome_unknown");
    assert!(control.call("task_retry",json!({"task_id":id,"expected_revision":result["revision"],"request_key":"unsafe-retry","reason":"retry"})).is_err());
}

// Prompt wake-ups use Unix datagram hints; elsewhere listeners poll storage.
#[cfg(unix)]
#[test]
fn binding_changes_wake_and_project_without_exposing_configuration() {
    let (home, _user, _chat) = fixture();
    let mut events = crate::events::Events::open(home.path()).unwrap();
    events.project().unwrap();
    let cursor = events.page("user", None, None).unwrap().cursor;
    let listener = agt_storage::wake::Listener::open(home.path()).unwrap();
    BindingStore::open(home.path())
        .unwrap()
        .set_enabled(&PrincipalId::new("a"), false)
        .unwrap();
    assert!(listener.wait(Duration::from_millis(50)).unwrap());
    events.project().unwrap();
    let page = events.page("user", None, Some(&cursor)).unwrap();
    assert!(
        page.changes
            .iter()
            .any(|c| c.kind == "access" && c.conversation.is_none())
    );
}

#[cfg(unix)]
#[test]
fn title_metadata_failure_does_not_reclassify_successful_codex_execution() {
    let (home, user, _chat) = external_fixture();
    let direct = user
        .call("direct_create", json!({"principal":"a"}))
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let sessions = crate::HarnessSessions::open(home.path()).unwrap();
    let session = sessions.current(home.path(), "a", &direct).unwrap();
    sessions.rename(&session.id, "Session title").unwrap();
    std::fs::write(home.path().join("rename-fails"), "1").unwrap();
    let sent = user
        .call(
            "message_send",
            json!({"conversation":direct,"body":"do the task","request_key":"title-test"}),
        )
        .unwrap();
    start_discussion(
        home.path(),
        &direct,
        Some(sent["message"]["id"].as_str().unwrap()),
    )
    .unwrap();
    let mut scheduler = Scheduler::open(home.path(), 2).unwrap();
    scheduler.scan().unwrap();
    let task = claim(&mut scheduler, "a");
    execute(
        home.path(),
        task.clone(),
        &mut Answer(json!({})),
        &CancellationToken::new(),
    )
    .unwrap();
    let completed = scheduler.store.get(&task.id).unwrap();
    assert_eq!(completed.state, TaskState::Completed);
    let run = crate::RunStore::open(home.path())
        .unwrap()
        .get(completed.run_id.as_deref().unwrap())
        .unwrap();
    assert_eq!(run.execution.unwrap()["title_sync_failed"], true);
    assert_eq!(run.state, crate::RunState::Completed);
}

mod execution_policy_tools;

mod expiry;

#[cfg(unix)]
mod termination;

mod notification_processing;

#[cfg(unix)]
#[test]
fn unavailable_hints_dispatch_new_work_promptly() {
    let (home, user, _) = external_fixture();
    let chat = user
        .call("direct_create", json!({"principal":"a"}))
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut scheduler = begin(home.path(), &user, &chat);
    let mut task = scheduler.store.tasks().unwrap().remove(0);
    let source = task.message.clone();
    // Finish the original conversational task, leaving an idle authorized discussion.
    task.state = TaskState::Completed;
    scheduler.store.update(&task, now_ms()).unwrap();
    std::fs::write(home.path().join("runtime/wake"), b"blocked").unwrap();
    let token = CancellationToken::new();
    let cancel = token.clone();
    let path = home.path().to_owned();
    let producer = std::thread::spawn(move || {
        struct CancelOnDrop(CancellationToken);
        impl Drop for CancelOnDrop {
            fn drop(&mut self) {
                self.0.cancel();
            }
        }
        let _guard = CancelOnDrop(cancel);
        std::thread::sleep(Duration::from_millis(300));
        let control = TaskControl::local(
            &path,
            Actor {
                principal: PrincipalId::new("user"),
                role: Role::Manager,
                automated_depth: None,
            },
        );
        let item = control
            .call(
                "task_request",
                json!({
                    "assignee":"a", "conversation":chat, "input":"implement and test",
                    "request_key":"fallback-work", "source_message":source
                }),
            )
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(4);
        loop {
            let result = control
                .call("task_get", json!({"task_id":item["id"]}))
                .unwrap();
            if result["state"] == "succeeded" {
                assert_eq!(result["output"], "fixture final answer");
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "work not completed promptly: {result}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    });
    let result = scheduler.run(true, &token);
    token.cancel();
    producer.join().unwrap();
    result.unwrap();
}

#[test]
fn follow_up_task_reports_where_the_request_began_and_takes_over_the_report() {
    // Handling a result in the chat with the worker, the requester redoes the work in a
    // new task instead of reporting: the person must still hear about it in their chat.
    struct FollowUp {
        step: usize,
        args: Value,
    }
    impl ModelClient for FollowUp {
        fn complete(
            &mut self,
            _: &ResolvedAgent,
            messages: &[Value],
            _: &[Value],
        ) -> crate::Result<Value> {
            self.step += 1;
            if self.step == 1 {
                return Ok(
                    json!({"role":"assistant","tool_calls":[{"id":"follow","type":"function","function":{"name":"framework_task_request","arguments":self.args.to_string()}}]}),
                );
            }
            let result: Value =
                serde_json::from_str(messages.last().unwrap()["content"].as_str().unwrap())
                    .unwrap();
            assert!(result.get("code").is_none(), "{result}");
            Ok(json!({"role":"assistant","content":"[[silent]]"}))
        }
    }
    let (home, user, chat) = fixture();
    mount_tasks(home.path(), "a");
    let a = ToolService::open(
        home.path(),
        Actor {
            principal: PrincipalId::new("a"),
            role: Role::Participant,
            automated_depth: None,
        },
    )
    .unwrap();
    let direct = a.call("direct_create", json!({"principal":"b"})).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut scheduler = begin(home.path(), &user, &chat);
    let lead = claim(&mut scheduler, "a");
    let control = TaskControl::hosted(
        home.path(),
        Actor {
            principal: PrincipalId::new("a"),
            role: Role::Participant,
            automated_depth: Some(1),
        },
        lead.clone(),
    );
    let first = control
        .call("task_request", json!({"assignee":"b","conversation":direct,"input":"synthesize audio","request_key":"first"}))
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut lead = lead;
    lead.state = TaskState::Completed;
    scheduler.store.update(&lead, now_ms()).unwrap();
    crate::work::reconcile(home.path()).unwrap();
    scheduler.scan().unwrap();
    let task = claim_work(&mut scheduler, &first);
    execute(
        home.path(),
        task,
        &mut Answer(json!({"role":"assistant","content":"stopped at clip 20: connection reset"})),
        &CancellationToken::new(),
    )
    .unwrap();
    crate::work::reconcile(home.path()).unwrap();
    scheduler.scan().unwrap();
    let notice = scheduler
        .store
        .tasks()
        .unwrap()
        .into_iter()
        .find(|t| t.work_notification)
        .unwrap();
    assert_eq!(notice.conversation, direct);
    renew_lease(&scheduler);
    let notice = scheduler
        .store
        .claim(&notice.id, &scheduler.owner, now_ms())
        .unwrap()
        .unwrap();
    execute(
        home.path(),
        notice.clone(),
        &mut FollowUp {
            step: 0,
            args: json!({"assignee":"b","conversation":direct,"input":"resume the audio from the cache","request_key":"second"}),
        },
        &CancellationToken::new(),
    )
    .unwrap();

    let ledger = WorkLedger::open(home.path()).unwrap();
    let second = ledger
        .pending_execution()
        .unwrap()
        .into_iter()
        .find(|w| w.request.request_key == "second")
        .unwrap();
    assert_eq!(second.request.origin_conversation, chat);
    assert_eq!(second.request.report_to, direct);
    assert_eq!(second.request.follows.as_deref(), Some(first.as_str()));
    // The hand-over is the report, so the notification is done rather than failed.
    assert_eq!(
        scheduler.store.get(&notice.id).unwrap().state,
        TaskState::Completed
    );
    scheduler.tick(false).unwrap();
    let messages = im(home.path())
        .unwrap()
        .list_messages(
            &ConversationId::new(&chat),
            &PrincipalId::new("user"),
            MessageListOptions {
                limit: 100,
                before: None,
                after: None,
            },
        )
        .unwrap()
        .messages;
    let handover = format!("[AGT task {first} → {}]", second.id);
    assert_eq!(
        messages
            .iter()
            .filter(|m| m.body.starts_with(&handover))
            .count(),
        1
    );
    assert!(
        !WorkLedger::open(home.path())
            .unwrap()
            .inbox("a", 0, 20)
            .unwrap()
            .iter()
            .any(|e| e.work_id == first)
    );
}
