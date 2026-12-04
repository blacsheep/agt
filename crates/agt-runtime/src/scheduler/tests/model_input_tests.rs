//! Snapshots of what models actually receive, with a rough token estimate per call.
//! They pin the current model input so later changes to its shape show up as a
//! reviewable diff. Regenerate with `AGT_UPDATE_SNAPSHOTS=1 cargo test -p agt-runtime model_input`.
use super::*;
use std::fmt::Write as _;

/// Records every model call and answers from a script, then with a plain final reply.
struct Recorder {
    replies: std::collections::VecDeque<Value>,
    calls: Vec<(Vec<Value>, Vec<Value>)>,
}
impl Recorder {
    fn new(replies: Vec<Value>) -> Self {
        Self {
            replies: replies.into(),
            calls: Vec::new(),
        }
    }
}
impl ModelClient for Recorder {
    fn complete(
        &mut self,
        _: &ResolvedAgent,
        messages: &[Value],
        tools: &[Value],
    ) -> crate::Result<Value> {
        self.calls.push((messages.to_vec(), tools.to_vec()));
        Ok(self
            .replies
            .pop_front()
            .unwrap_or_else(|| json!({"role":"assistant","content":"done"})))
    }
}

/// Replace generated IDs and wall-clock times with stable placeholders. The same ID
/// keeps the same placeholder within one snapshot, so references stay readable.
#[derive(Default)]
struct Normalizer {
    ids: Vec<String>,
    home: String,
}
impl Normalizer {
    fn new(home: &Path) -> Self {
        Self {
            ids: Vec::new(),
            home: home.to_string_lossy().into_owned(),
        }
    }

    fn text(&mut self, text: &str) -> String {
        let text = if self.home.is_empty() {
            text.to_owned()
        } else {
            text.replace(&self.home, "<home>")
        };
        let bytes = text.as_bytes();
        let mut out = String::with_capacity(text.len());
        let mut i = 0;
        while i < bytes.len() {
            if let Some(len) = uuid_at(bytes, i).or_else(|| short_id_at(bytes, i)) {
                let id = &text[i..i + len];
                let n = match self.ids.iter().position(|known| known == id) {
                    Some(n) => n,
                    None => {
                        self.ids.push(id.to_owned());
                        self.ids.len() - 1
                    }
                };
                write!(out, "<id{}>", n + 1).unwrap();
                i += len;
            } else if let Some(len) = time_at(bytes, i) {
                out.push_str("<time>");
                i += len;
            } else {
                let c = text[i..].chars().next().unwrap();
                out.push(c);
                i += c.len_utf8();
            }
        }
        out
    }
}

fn uuid_at(b: &[u8], i: usize) -> Option<usize> {
    let s = b.get(i..i + 36)?;
    let ok = s.iter().enumerate().all(|(k, c)| match k {
        8 | 13 | 18 | 23 => *c == b'-',
        _ => c.is_ascii_hexdigit(),
    });
    let bounded = i == 0 || !b[i - 1].is_ascii_alphanumeric();
    (ok && bounded).then_some(36)
}

/// A generated id such as `c-7k2m9qx4tb3n`: a 1 to 3 letter prefix, a hyphen and 12
/// base32 characters, not followed by more of them.
fn short_id_at(b: &[u8], i: usize) -> Option<usize> {
    if i > 0 && b[i - 1].is_ascii_alphanumeric() {
        return None;
    }
    let prefix = b[i..]
        .iter()
        .take(4)
        .take_while(|c| c.is_ascii_lowercase())
        .count();
    if !(1..=3).contains(&prefix) || b.get(i + prefix) != Some(&b'-') {
        return None;
    }
    let start = i + prefix + 1;
    let tail = b.get(start..start + 12)?;
    let base32 = |c: &u8| c.is_ascii_digit() || (c.is_ascii_lowercase() && !b"ilou".contains(c));
    let ends = b.get(start + 12).is_none_or(|c| !c.is_ascii_alphanumeric());
    (tail.iter().all(base32) && ends).then_some(prefix + 13)
}

/// `2026-11-22T13:42:00+08:00` as written by `clock::local`, or the
/// `2026-11-22 13:42` that models are shown.
fn time_at(b: &[u8], i: usize) -> Option<usize> {
    let matches = |pattern: &[u8]| {
        b.get(i..i + pattern.len()).is_some_and(|s| {
            s.iter().zip(pattern).all(|(c, p)| match p {
                b'd' => c.is_ascii_digit(),
                b'+' => *c == b'+' || *c == b'-',
                p => c == p,
            })
        })
    };
    [&b"dddd-dd-ddTdd:dd:dd+dd:dd"[..], &b"dddd-dd-dd dd:dd"[..]]
        .into_iter()
        .find(|p| matches(p))
        .map(<[u8]>::len)
}

/// Indent JSON text without reordering its keys: the field order is part of what the
/// model sees and of what provider prompt caches reuse.
fn indent_json(text: &str) -> Option<String> {
    serde_json::from_str::<Value>(text).ok()?;
    let mut out = String::new();
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    let newline = |out: &mut String, depth: usize| {
        out.push('\n');
        out.push_str(&"  ".repeat(depth));
    };
    let chars: Vec<char> = text.chars().collect();
    for (k, &c) in chars.iter().enumerate() {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        match c {
            '"' => {
                in_string = true;
                out.push(c);
            }
            '{' | '[' => {
                out.push(c);
                let empty = matches!(chars.get(k + 1), Some('}' | ']'));
                depth += 1;
                if !empty {
                    newline(&mut out, depth);
                }
            }
            '}' | ']' => {
                depth -= 1;
                if !matches!(chars.get(k.wrapping_sub(1)), Some('{' | '[')) {
                    newline(&mut out, depth);
                }
                out.push(c);
            }
            ',' => {
                out.push(c);
                newline(&mut out, depth);
            }
            ':' => out.push_str(": "),
            c if c.is_whitespace() => {}
            c => out.push(c),
        }
    }
    Some(out)
}

fn tokens(value: &Value) -> usize {
    crate::context::estimate(&value.to_string())
}

/// One readable record per model call: the message list in order, then the tool
/// names with the estimated size of each schema.
fn render_call(n: usize, messages: &[Value], tools: &[Value], norm: &mut Normalizer) -> String {
    let mut out = String::new();
    let message_tokens: usize = messages.iter().map(tokens).sum();
    let tool_tokens: usize = tools.iter().map(tokens).sum();
    writeln!(
        out,
        "## call {n}: {} messages ~{message_tokens} tokens, {} tools ~{tool_tokens} tokens, request ~{} tokens",
        messages.len(),
        tools.len(),
        crate::context::size(messages, tools)
    )
    .unwrap();
    for message in messages {
        let role = message["role"].as_str().unwrap_or("?");
        writeln!(out, "\n### {role} (~{} tokens)", tokens(message)).unwrap();
        if let Some(content) = message["content"].as_str() {
            let body = indent_json(content).unwrap_or_else(|| content.to_owned());
            writeln!(out, "{}", norm.text(&body)).unwrap();
        }
        if let Some(calls) = message["tool_calls"].as_array() {
            for call in calls {
                writeln!(
                    out,
                    "-> {}({})",
                    call["function"]["name"].as_str().unwrap_or("?"),
                    norm.text(call["function"]["arguments"].as_str().unwrap_or(""))
                )
                .unwrap();
            }
        }
    }
    if !tools.is_empty() {
        writeln!(out, "\n### tools").unwrap();
        for tool in tools {
            writeln!(
                out,
                "- {} (~{} tokens)",
                tool["function"]["name"].as_str().unwrap_or("?"),
                tokens(tool)
            )
            .unwrap();
        }
    }
    out
}

fn snapshot(home: &Path, name: &str, calls: &[(Vec<Value>, Vec<Value>)]) {
    let mut norm = Normalizer::new(home);
    let mut text = format!("# {name}\n");
    for (n, (messages, tools)) in calls.iter().enumerate() {
        text.push('\n');
        text.push_str(&render_call(n + 1, messages, tools, &mut norm));
    }
    compare(name, &text);
}

fn compare(name: &str, actual: &str) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/scheduler/tests/snapshots")
        .join(format!("{name}.txt"));
    if std::env::var_os("AGT_UPDATE_SNAPSHOTS").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, actual).unwrap();
        return;
    }
    let expected = std::fs::read_to_string(&path).unwrap_or_else(|_| {
        panic!(
            "missing snapshot {}; run with AGT_UPDATE_SNAPSHOTS=1 and review it",
            path.display()
        )
    });
    // Compare line by line so a checkout with CRLF endings still matches.
    if expected.lines().ne(actual.lines()) {
        let first = expected
            .lines()
            .zip(actual.lines())
            .position(|(e, a)| e != a)
            .unwrap_or_else(|| expected.lines().count().min(actual.lines().count()));
        panic!(
            "model input snapshot {name} changed at line {}; run with AGT_UPDATE_SNAPSHOTS=1 and review the diff\n--- actual ---\n{actual}",
            first + 1
        );
    }
}

/// Fix the zone models see, so snapshots do not depend on the machine running them.
fn fixed_zone(home: &Path) {
    let mut config = agt_config::RuntimeConfig::load(home).unwrap();
    config.scheduler.timezone = Some("Asia/Shanghai".into());
    config.save(home).unwrap();
}

fn speaker(home: &Path, principal: &str) -> ToolService {
    ToolService::open(
        home,
        Actor {
            principal: PrincipalId::new(principal),
            role: Role::Participant,
            automated_depth: None,
        },
    )
    .unwrap()
}

#[test]
fn model_input_direct_message() {
    let (home, user, _) = fixture();
    fixed_zone(home.path());
    let chat = user
        .call("direct_create", json!({"principal":"a"}))
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut scheduler = begin(home.path(), &user, &chat);
    let task = claim(&mut scheduler, "a");
    let mut model = Recorder::new(vec![]);
    execute(home.path(), task, &mut model, &CancellationToken::new()).unwrap();
    snapshot(home.path(), "native_direct_message", &model.calls);
}

#[test]
fn a_later_request_says_it_is_not_a_fresh_start() {
    let (home, user, group) = fixture();
    let chat = user
        .call("direct_create", json!({"principal":"a"}))
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut scheduler = begin(home.path(), &user, &chat);
    let task = claim(&mut scheduler, "a");
    let mut model = Recorder::new(vec![]);
    execute(home.path(), task, &mut model, &CancellationToken::new()).unwrap();
    let first = model.calls[0].0[1]["content"].as_str().unwrap().to_owned();
    assert!(
        first.contains("This is your first request as this identity."),
        "{first}"
    );
    // A second request in the same chat, and a third in the group.
    for (conversation, key) in [(chat.as_str(), "again"), (group.as_str(), "group")] {
        let sent = user
            .call("message_send", json!({"conversation":conversation,"body":"@a next","mentions":["a"],"request_key":key}))
            .unwrap();
        start_discussion(
            home.path(),
            conversation,
            Some(sent["message"]["id"].as_str().unwrap()),
        )
        .unwrap();
        scheduler.scan().unwrap();
        let task = claim(&mut scheduler, "a");
        execute(home.path(), task, &mut model, &CancellationToken::new()).unwrap();
    }
    let input = |n: usize| model.calls[n].0[1]["content"].as_str().unwrap().to_owned();
    assert!(
        input(1).contains(
            "You have handled 1 earlier requests as this identity, 1 of them in this conversation"
        ),
        "{}",
        input(1)
    );
    assert!(
        input(2).contains(
            "You have handled 2 earlier requests as this identity, 0 of them in this conversation"
        ),
        "{}",
        input(2)
    );
}

#[test]
fn model_input_group_with_history() {
    let (home, user, chat) = fixture();
    fixed_zone(home.path());
    // Messages before the discussion are history, not triggers.
    user.call(
        "message_send",
        json!({"conversation":chat,"body":"The login page needs a redesign.","request_key":"h1"}),
    )
    .unwrap();
    speaker(home.path(), "b")
        .call(
            "message_send",
            json!({"conversation":chat,"body":"I suggest a simpler layout.\nFewer fields.","request_key":"h2"}),
        )
        .unwrap();
    let mut scheduler = begin(home.path(), &user, &chat);
    let task = claim(&mut scheduler, "a");
    let mut model = Recorder::new(vec![]);
    execute(home.path(), task, &mut model, &CancellationToken::new()).unwrap();
    snapshot(home.path(), "native_group_with_history", &model.calls);
}

#[test]
fn model_input_long_group_history() {
    let (home, user, chat) = fixture();
    fixed_zone(home.path());
    let peer = speaker(home.path(), "b");
    for n in 0..20 {
        let (who, body) = if n % 2 == 0 {
            (
                &user,
                format!("Step {n}: please check the order service logs for errors."),
            )
        } else {
            (
                &peer,
                format!("Step {n}: checked, no errors in the last hour."),
            )
        };
        who.call(
            "message_send",
            json!({"conversation":chat,"body":body,"request_key":format!("h{n}")}),
        )
        .unwrap();
    }
    let mut scheduler = begin(home.path(), &user, &chat);
    let task = claim(&mut scheduler, "a");
    let mut model = Recorder::new(vec![]);
    execute(home.path(), task, &mut model, &CancellationToken::new()).unwrap();
    snapshot(home.path(), "native_long_group_history", &model.calls);
}

#[test]
fn model_input_peer_participation_then_reply() {
    let (home, user, chat) = fixture();
    fixed_zone(home.path());
    let (mut scheduler, task) = peer_task(home.path(), &user, &chat);
    let mut model = Recorder::new(vec![decision(
        json!({"action":"participate","reason_code":"relevant_expertise"}),
    )]);
    execute(home.path(), task, &mut model, &CancellationToken::new()).unwrap();
    let reply = claim(&mut scheduler, "b");
    execute(home.path(), reply, &mut model, &CancellationToken::new()).unwrap();
    assert_eq!(model.calls.len(), 2, "one decision, one execution");
    snapshot(home.path(), "native_peer_participation", &model.calls);
}

#[test]
fn model_input_explicit_work_item() {
    let (home, mut scheduler, _, parent) = super::wait_tests::setup();
    fixed_zone(home.path());
    let task = super::wait_tests::claim_work(&mut scheduler, &parent);
    let mut model = Recorder::new(vec![]);
    execute(home.path(), task, &mut model, &CancellationToken::new()).unwrap();
    snapshot(home.path(), "native_explicit_work", &model.calls);
}

#[test]
fn model_input_harness_group_transcript() {
    let (home, user, chat) = fixture();
    let path = home.path();
    let mut scheduler = begin(path, &user, &chat);
    speaker(path, "b")
        .call(
            "message_send",
            json!({"conversation":chat,"body":"API changes are ready\nPlease review.","request_key":"peer"}),
        )
        .unwrap();
    user.call(
        "message_send",
        json!({"conversation":chat,"body":"@a please coordinate","mentions":["a"],"request_key":"user"}),
    )
    .unwrap();
    let mut task = claim(&mut scheduler, "a");
    let im = im(path).unwrap();
    task.through_seq = im
        .get_conversation(&ConversationId::new(&chat))
        .unwrap()
        .last_message_seq;
    let history =
        crate::conversation_context::visible_history(&im, &task, 0, &jiff::tz::TimeZone::UTC)
            .unwrap();
    // The first message is background; the two after it are new.
    task.triggers = history[1..]
        .iter()
        .map(|m| m["message_id"].as_str().unwrap().to_owned())
        .collect();
    let store = crate::RunStore::open(path).unwrap();
    let instructions = crate::harness_input::instructions(&im, &task).unwrap();
    let input = crate::harness_input::render(&im, &store, &task, &history, 0, None).unwrap();
    let mut norm = Normalizer::new(path);
    let text = format!(
        "# harness_group_transcript\n\n## appended instructions (~{} tokens)\n{}\n\n## turn input (~{} tokens)\n{}\n",
        crate::context::estimate(&instructions),
        norm.text(instructions.trim_start()),
        crate::context::estimate(&input),
        norm.text(&input)
    );
    compare("harness_group_transcript", &text);
}

#[test]
fn snapshot_normalizer_is_stable() {
    let mut norm = Normalizer::default();
    let a = "0f8fad5b-d9cb-469f-a165-70867728950e";
    let b = "7c9e6679-7425-40de-944b-e07fc1f90ae7";
    assert_eq!(
        norm.text(&format!(
            "{a} {b} {a} at 2026-11-22T13:42:00+08:00 or 2026-11-22 13:42"
        )),
        "<id1> <id2> <id1> at <time> or <time>"
    );
    assert_eq!(
        norm.text(
            "send to c-7k2m9qx4tb3n, reply m-0a1b2c3d4e5f; not re-design or abc-defghjkmnpqrs"
        ),
        "send to <id3>, reply <id4>; not re-design or abc-defghjkmnpqrs"
    );
    assert_eq!(
        indent_json(r#"{"z":1,"a":{"k":"x,y:{}"},"e":[]}"#).unwrap(),
        "{\n  \"z\": 1,\n  \"a\": {\n    \"k\": \"x,y:{}\"\n  },\n  \"e\": []\n}"
    );
}
