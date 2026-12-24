use super::*;
fn queued_work(store: &mut ScheduleStore, n: i64, actor: &str, parallel: bool) -> String {
    let request: crate::work::WorkRequest = serde_json::from_value(serde_json::json!({"requester":"user","assignee":actor,"origin_conversation":"chat","report_to":"chat","discussion":"round","context_epoch":0,"input":"test","request_key":format!("request-{n}")})).unwrap();
    let work = crate::work::WorkLedger::enqueue_on(&store.connection, request).unwrap();
    let policy = crate::work::execution_policy::Policy { parallel };
    crate::work::execution_policy::create(&store.connection, &work.id, &policy).unwrap();
    let mut scheduled = task(n, actor, "chat", false);
    scheduled.work_id = Some(work.id);
    store.ingest(scheduled).unwrap();
    n.to_string()
}
#[test]
fn explicit_parallel_work_respects_identity_rules() {
    let (_home, mut store) = fixture();
    store.config.scheduler.parallel_work = true;
    let a = queued_work(&mut store, 1, "a", true);
    let b = queued_work(&mut store, 2, "a", true);
    let c = queued_work(&mut store, 3, "b", true);
    let serial = queued_work(&mut store, 4, "a", false);
    let mut first = store.claim(&a, "scheduler:one", 0).unwrap().unwrap();
    let mut second = store.claim(&b, "scheduler:one", 0).unwrap().unwrap();
    assert!(store.claim(&c, "scheduler:one", 0).unwrap().is_some());
    assert!(store.claim(&serial, "scheduler:one", 0).unwrap().is_none());
    first.state = crate::TaskState::Completed;
    store.update(&first, 0).unwrap();
    assert!(store.claim(&serial, "scheduler:one", 0).unwrap().is_none());
    second.state = crate::TaskState::Completed;
    store.update(&second, 0).unwrap();
    assert!(store.claim(&serial, "scheduler:one", 0).unwrap().is_some());
}
#[test]
fn workspace_gate_and_unlimited_budgets_are_enforced() {
    let (_home, mut store) = fixture();
    let a = queued_work(&mut store, 1, "a", true);
    let b = queued_work(&mut store, 2, "a", true);
    store.claim(&a, "scheduler:one", 0).unwrap().unwrap();
    assert!(store.claim(&b, "scheduler:one", 0).unwrap().is_none());
    store.config.scheduler.replies_per_agent = None;
    store.config.scheduler.discussion_seconds = None;
    store.start("unlimited", "other", 0).unwrap();
    assert_eq!(
        store.discussion("unlimited").unwrap().unwrap().max_replies,
        None
    );
    assert_eq!(
        store.discussion("unlimited").unwrap().unwrap().expires_at,
        9_007_199_254_740_991
    );
    store
        .connection
        .execute("UPDATE usage SET replies=100000 WHERE principal='a'", [])
        .unwrap();
    store.config.scheduler.parallel_work = true;
    assert!(store.claim(&b, "scheduler:one", 0).unwrap().is_some());
}
#[test]
fn legacy_exclusive_resources_json_is_ignored_safely() {
    let policy: crate::work::execution_policy::Policy =
        serde_json::from_str(r#"{"parallel":true,"exclusive_resources":["repo:a"]}"#).unwrap();
    assert!(policy.parallel);
}
