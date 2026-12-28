#![cfg(unix)]
use agt_harness::{
    ApprovalHandler, ApprovalRequest, DeliveryProgress, Event, Execution, Failure, FailureCode,
    HarnessConfig, Sandbox, Tool,
};
use serde_json::{Value, json};

fn write_executable(path: &std::path::Path, script: &str) {
    use std::io::Write;
    let mut child = std::process::Command::new("sh")
        .args(["-c", "cat > \"$0\" && chmod 700 \"$0\""])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success());
}

fn fixture() -> (tempfile::TempDir, HarnessConfig) {
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("pi");
    write_executable(&exe, include_str!("../fixtures/pi.py"));
    let config = HarnessConfig {
        engine: "pi".into(),
        executable: exe,
        working_directory: dir.path().into(),
        model: None,
        description: String::new(),
        reasoning_effort: None,
        sandbox: Sandbox::WorkspaceWrite,
        timeout_seconds: 10,
        args: Vec::new(),
        auth_method: None,
        inherit_mcp_servers: true,
        workspace: Default::default(),
        worktree_setup: None,
    };
    (dir, config)
}

fn tools() -> Vec<Tool> {
    vec![Tool {
        name: "framework_resource_list".into(),
        description: "list".into(),
        input_schema: json!({"type":"object","properties":{"kind":{"type":"string"}}}),
    }]
}

#[derive(Default)]
struct Human {
    requests: Vec<ApprovalRequest>,
    deliveries: Vec<DeliveryProgress>,
    choice: Option<Value>,
}

impl ApprovalHandler for Human {
    fn request(&mut self, r: &ApprovalRequest) -> anyhow::Result<String> {
        self.requests.push(r.clone());
        Ok("host-approval".into())
    }
    fn poll(&mut self, _: &str) -> anyhow::Result<Option<Value>> {
        Ok(self.choice.clone())
    }
    fn delivery(&mut self, _: &str, progress: DeliveryProgress) -> anyhow::Result<()> {
        self.deliveries.push(progress);
        Ok(())
    }
}

#[test]
fn pi_turn_bridges_tools_streams_reply_and_resumes_session() {
    let (dir, mut config) = fixture();
    config.model = Some("anthropic/claude-sonnet-4".into());
    config.reasoning_effort = Some("high".into());
    let (mut preview, mut thread, mut model, mut effort, mut settled) = (
        String::new(),
        String::new(),
        String::new(),
        String::new(),
        Vec::new(),
    );
    let mut event = |e: Event<'_>| {
        match e {
            Event::Text(t) => preview.push_str(t),
            Event::Thread(t) => thread = t.into(),
            Event::Model(m) => model = m.into(),
            Event::ReasoningEffort(r) => effort = r.into(),
            Event::Settled(s) => settled.push(s),
            _ => {}
        }
        Ok(())
    };
    let mut engine = agt_harness::connect(&config, &mut event).unwrap();
    let tools = tools();
    let mut calls = 0;
    let output = engine
        .execute(
            &config,
            Execution {
                input: "TOOL",
                instructions: "role instructions",
                thread: None,
                tools: &tools,
            },
            &mut event,
            &mut |name, args| {
                assert_eq!(name, "framework_resource_list");
                assert_eq!(args["kind"], "agent");
                calls += 1;
                Ok(json!(["a"]))
            },
            None,
        )
        .unwrap();
    assert_eq!(calls, 1);
    assert!(output.contains("tool:[\"a\"]"), "{output}");
    assert!(
        output.contains("model:anthropic/claude-sonnet-4"),
        "{output}"
    );
    assert!(output.contains("thinking:high"), "{output}");
    assert!(preview.starts_with("working done"));
    assert!(thread.ends_with("pi-session-1.jsonl"));
    assert_eq!(model, "anthropic/claude-sonnet-4");
    assert_eq!(effort, "high");
    assert_eq!(settled, ["completed"]);

    let args: Vec<String> =
        serde_json::from_str(&std::fs::read_to_string(dir.path().join("args.json")).unwrap())
            .unwrap();
    assert!(args.windows(2).any(|w| w == ["--mode", "rpc"]));
    assert!(
        args.windows(2)
            .any(|w| w == ["--append-system-prompt", "role instructions"])
    );
    assert!(args.iter().any(|a| a == "--extension"));

    // Resume passes --session with the persisted session file.
    let mut engine2 = agt_harness::connect(&config, &mut |_| Ok(())).unwrap();
    let resumed = engine2
        .execute(
            &config,
            Execution {
                input: "hello",
                instructions: "role instructions",
                thread: Some(&thread),
                tools: &[],
            },
            &mut |_| Ok(()),
            &mut |_, _| unreachable!(),
            None,
        )
        .unwrap();
    assert!(resumed.contains("session:pi-session-1.jsonl"), "{resumed}");
    let args2: Vec<String> =
        serde_json::from_str(&std::fs::read_to_string(dir.path().join("args.json")).unwrap())
            .unwrap();
    assert!(args2.windows(2).any(|w| w == ["--session", &thread]));
}

#[test]
fn pi_approvals_route_through_agt_and_readonly_restricts_tools() {
    for (choice, expected) in [
        ("accept", Ok("permission:accept")),
        ("decline", Ok("permission:decline")),
        ("cancel", Err(())),
    ] {
        let (_dir, config) = fixture();
        let mut human = Human {
            choice: Some(json!(choice)),
            ..Default::default()
        };
        let mut engine = agt_harness::connect(&config, &mut |_| Ok(())).unwrap();
        let result = engine.execute(
            &config,
            Execution {
                input: "PERMISSION",
                instructions: "role",
                thread: None,
                tools: &[],
            },
            &mut |_| Ok(()),
            &mut |_, _| unreachable!(),
            Some(&mut human),
        );
        match expected {
            Ok(note) => assert!(result.unwrap().contains(note), "{choice}"),
            Err(()) => assert!(matches!(
                result.unwrap_err().downcast_ref::<Failure>().unwrap().code,
                FailureCode::Interrupted
            )),
        }
        assert_eq!(human.requests[0].method, "pi/tool_call");
        assert_eq!(human.requests[0].params["tool_name"], "bash");
        assert_eq!(
            human.deliveries,
            [DeliveryProgress::Sending, DeliveryProgress::Sent]
        );
    }

    let (dir, mut config) = fixture();
    config.sandbox = Sandbox::ReadOnly;
    let mut engine = agt_harness::connect(&config, &mut |_| Ok(())).unwrap();
    engine
        .execute(
            &config,
            Execution {
                input: "hello",
                instructions: "role",
                thread: None,
                tools: &[],
            },
            &mut |_| Ok(()),
            &mut |_, _| unreachable!(),
            None,
        )
        .unwrap();
    let args: Vec<String> =
        serde_json::from_str(&std::fs::read_to_string(dir.path().join("args.json")).unwrap())
            .unwrap();
    assert!(
        args.windows(2)
            .any(|w| w == ["--tools", "read,grep,find,ls"])
    );
    let env: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.path().join("env.json")).unwrap())
            .unwrap();
    assert_eq!(env["sandbox"], "read_only");
}

#[test]
fn pi_abort_error_and_empty_reply_are_classified_cleanly() {
    let (dir, config) = fixture();
    let hanging = dir.path().join("hanging");
    let mut settled = Vec::new();
    let mut engine = agt_harness::connect(&config, &mut |_| Ok(())).unwrap();
    let result = engine.execute(
        &config,
        Execution {
            input: "HANG",
            instructions: "role",
            thread: None,
            tools: &[],
        },
        &mut |e| {
            match e {
                Event::Settled(s) => settled.push(s),
                Event::Tick | Event::Protocol if hanging.exists() => anyhow::bail!("canceled"),
                _ => {}
            }
            Ok(())
        },
        &mut |_, _| unreachable!(),
        None,
    );
    assert!(result.is_err());
    assert_eq!(settled, ["interrupted"]);

    let (_dir, config) = fixture();
    let mut engine = agt_harness::connect(&config, &mut |_| Ok(())).unwrap();
    let err = engine
        .execute(
            &config,
            Execution {
                input: "FAIL",
                instructions: "role",
                thread: None,
                tools: &[],
            },
            &mut |_| Ok(()),
            &mut |_, _| unreachable!(),
            None,
        )
        .unwrap_err();
    assert!(matches!(
        err.downcast_ref::<Failure>().unwrap().code,
        FailureCode::EngineFailed
    ));

    let (_dir, config) = fixture();
    let mut engine = agt_harness::connect(&config, &mut |_| Ok(())).unwrap();
    let err = engine
        .execute(
            &config,
            Execution {
                input: "EMPTY",
                instructions: "role",
                thread: None,
                tools: &[],
            },
            &mut |_| Ok(()),
            &mut |_, _| unreachable!(),
            None,
        )
        .unwrap_err();
    assert!(matches!(
        err.downcast_ref::<Failure>().unwrap().code,
        FailureCode::ResultMissing
    ));
}

#[test]
fn pi_connection_check_and_models_discovery_run_no_inference() {
    let (_dir, config) = fixture();
    let checked = agt_harness::test(&config).unwrap();
    assert_eq!(checked["status"], "connected");
    assert_eq!(checked["engine"], "pi");
    assert_eq!(checked["version"], "pi 0.42.0-fixture");

    let catalog = agt_harness::models(&config).unwrap();
    let models = catalog["data"].as_array().unwrap();
    assert_eq!(models.len(), 2);
    assert_eq!(models[0]["model"], "anthropic/claude-sonnet-4");
    assert_eq!(models[0]["defaultReasoningEffort"], "medium");
    assert!(
        !models[0]["supportedReasoningEfforts"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(models[1]["model"], "openai/gpt-4.1-mini");
    assert!(
        models[1]["supportedReasoningEfforts"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}
