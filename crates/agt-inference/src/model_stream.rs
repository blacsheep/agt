//! Protocol assembly only. Partial tools never reach the execution loop.
use crate::{ModelEvent, Result, RuntimeError};
use serde_json::Value;
use std::cell::Cell;
use std::io::{BufRead, BufReader, Read};
use std::time::{Duration, Instant};

/// Chat Completions (`responses == false`) or Responses stream.
#[cfg(test)]
pub fn read(
    input: impl Read,
    responses: bool,
    stall: Duration,
    progress: &mut dyn FnMut(ModelEvent<'_>) -> Result<()>,
) -> Result<Value> {
    read_with(input, crate::protocol::decoder(responses), stall, progress)
}

/// The raw event stream may be many times larger than the message it carries: every
/// small delta comes wrapped in its own event, and some protocols repeat the whole
/// response object. This only stops a runaway stream.
const STREAM_LIMIT: u64 = 64 * 1024 * 1024;
/// The assembled message, which is what the run keeps.
pub(crate) const MESSAGE_LIMIT: usize = 4 * 1024 * 1024;

/// Read server-sent events and let the protocol's decoder assemble the message.
/// `stall` bounds the silence between output deltas. Reasoning may be silent for
/// minutes, but once text or a tool call is streaming, heartbeats or empty events
/// alone must not keep a dead stream open.
pub(crate) fn read_with(
    input: impl Read,
    decoder: Box<dyn crate::protocol::StreamDecoder>,
    stall: Duration,
    progress: &mut dyn FnMut(ModelEvent<'_>) -> Result<()>,
) -> Result<Value> {
    let message = read_events(input, decoder, stall, progress)?;
    if serde_json::to_vec(&message).map_or(0, |bytes| bytes.len()) > MESSAGE_LIMIT {
        return Err(RuntimeError::Model("model message exceeds 4 MiB".into()));
    }
    Ok(message)
}

fn read_events(
    input: impl Read,
    mut decoder: Box<dyn crate::protocol::StreamDecoder>,
    stall: Duration,
    progress: &mut dyn FnMut(ModelEvent<'_>) -> Result<()>,
) -> Result<Value> {
    let result = read_events_inner(input, decoder.as_mut(), stall, progress);
    if result.is_err() {
        crate::model::set_error_usage(decoder.partial_usage());
    }
    result
}

fn read_events_inner(
    input: impl Read,
    decoder: &mut dyn crate::protocol::StreamDecoder,
    stall: Duration,
    progress: &mut dyn FnMut(ModelEvent<'_>) -> Result<()>,
) -> Result<Value> {
    let last_output = Cell::new(None::<Instant>);
    let progress = &mut |event: ModelEvent<'_>| {
        match event {
            ModelEvent::Text(_) | ModelEvent::Tool => last_output.set(Some(Instant::now())),
            ModelEvent::Reasoning => last_output.set(None),
            _ => {}
        }
        progress(event)
    };
    let mut reader = BufReader::new(input.take(STREAM_LIMIT + 1));
    let mut line = String::new();
    let mut data = String::new();
    let mut total = 0;
    loop {
        line.clear();
        let n = reader.read_line(&mut line).map_err(|e| {
            RuntimeError::ModelTransient(crate::Reason::because("cannot read HTTP response", e))
        })?;
        total += n as u64;
        if total > STREAM_LIMIT {
            return Err(RuntimeError::Model(
                "model event stream exceeds 64 MiB".into(),
            ));
        }
        if n == 0 {
            // A last event may end at EOF without its blank line.
            if !data.is_empty() {
                let event = std::mem::take(&mut data);
                if let Some(message) = handle(&event, decoder, progress)? {
                    return Ok(message);
                }
            }
            return decoder.finish(false);
        }
        if last_output.get().is_some_and(|at| at.elapsed() > stall) {
            return Err(RuntimeError::ModelTransient(
                "event stream stalled after output began".into(),
            ));
        }
        let field = line.trim_end_matches(['\r', '\n']);
        if !field.is_empty() {
            if let Some(value) = field.strip_prefix("data:") {
                if !data.is_empty() {
                    data.push('\n');
                }
                data.push_str(value.strip_prefix(' ').unwrap_or(value));
            }
            continue;
        }
        if data.is_empty() {
            continue;
        }
        let event = std::mem::take(&mut data);
        if event == "[DONE]" {
            return decoder.finish(true);
        }
        if let Some(message) = handle(&event, decoder, progress)? {
            return Ok(message);
        }
    }
}

fn handle(
    event: &str,
    decoder: &mut dyn crate::protocol::StreamDecoder,
    progress: &mut dyn FnMut(ModelEvent<'_>) -> Result<()>,
) -> Result<Option<Value>> {
    let value: Value = serde_json::from_str(event).map_err(|e| {
        RuntimeError::ModelTransient(crate::Reason::because("invalid JSON response", e))
    })?;
    if decoder.context_rejected(&value) {
        return Err(RuntimeError::ContextWindowRejected);
    }
    if !value["error"].is_null() || value["type"] == "error" {
        return Err(RuntimeError::ModelTransient(
            "model returned an error".into(),
        ));
    }
    decoder.event(&value, progress)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    const SECS_60: Duration = Duration::from_secs(60);
    fn frame(v: Value) -> String {
        format!("data: {v}\r\n\r\n")
    }
    struct Bytes<'a>(&'a [u8]);
    impl Read for Bytes<'_> {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            if self.0.is_empty() || out.is_empty() {
                return Ok(0);
            }
            out[0] = self.0[0];
            self.0 = &self.0[1..];
            Ok(1)
        }
    }
    #[test]
    fn many_small_tool_deltas_may_exceed_the_message_limit_on_the_wire() {
        // Dozens of parallel tool calls stream their arguments a few bytes at a time;
        // the wrapping makes the stream far larger than the message it assembles.
        let mut input = String::new();
        for call in 0..30 {
            input += &frame(
                json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":call,"id":format!("call-{call}"),"function":{"name":"agent_create","arguments":""}}]}}]}),
            );
            for _ in 0..1800 {
                input += &frame(
                    json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":call,"function":{"arguments":"ab"}}]}}]}),
                );
            }
        }
        input += &frame(json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}));
        input += "data: [DONE]\n\n";
        assert!(input.len() > MESSAGE_LIMIT, "{}", input.len());
        let message = read(input.as_bytes(), false, SECS_60, &mut |_| Ok(())).unwrap();
        assert_eq!(message["tool_calls"].as_array().unwrap().len(), 30);
    }

    #[test]
    fn an_assembled_message_over_the_limit_is_refused() {
        let text = "x".repeat(MESSAGE_LIMIT + 1);
        let input =
            frame(json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":"stop"}]}))
                + "data: [DONE]\n\n";
        let error = read(input.as_bytes(), false, SECS_60, &mut |_| Ok(())).unwrap_err();
        assert!(error.to_string().contains("exceeds 4 MiB"), "{error}");
    }

    #[test]
    fn split_utf8_tools_usage_and_private_reasoning() {
        let mut input = ": heartbeat\n\ndata: {\ndata: \"choices\": []}\n\n".to_owned();
        for delta in [
            json!({"reasoning_content":"PRIVATE"}),
            json!({"content":"你好"}),
            json!({"tool_calls":[{"index":0,"id":"call","function":{"name":"search","arguments":"{\"q\":"}}]}),
            json!({"tool_calls":[{"index":0,"function":{"arguments":"\"中文\"}"}}]}),
        ] {
            input += &frame(json!({"choices":[{"index":0,"delta":delta}]}));
        }
        input += &frame(json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}));
        input += &frame(json!({"choices":[],"usage":{"total_tokens":52}}));
        input += "data: [DONE]\n\n";
        let mut preview = String::new();
        let value = read(Bytes(input.as_bytes()), false, SECS_60, &mut |event| {
            if let ModelEvent::Text(text) = event {
                preview.push_str(text);
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(preview, "你好");
        assert_eq!(
            value["tool_calls"][0]["function"]["arguments"],
            "{\"q\":\"中文\"}"
        );
        assert_eq!(value["_agt_total_tokens"], 52);
        assert!(!value.to_string().contains("PRIVATE"));
    }
    #[test]
    fn responses_complete_items_are_authoritative_and_private_items_only_in_transcript() {
        let output = json!([{"type":"reasoning","encrypted_content":"opaque"},{"type":"message","role":"assistant","content":[{"type":"output_text","text":"完成"}]},{"type":"function_call","call_id":"c","name":"tool","arguments":"{}"}]);
        let input = frame(json!({"type":"response.output_text.delta","delta":"完成"}))
            + &frame(
                json!({"type":"response.completed","response":{"status":"completed","output":output,"usage":{"input_tokens":5,"output_tokens":2}}}),
            );
        let mut preview = String::new();
        let value = read(input.as_bytes(), true, SECS_60, &mut |event| {
            if let ModelEvent::Text(text) = event {
                preview.push_str(text);
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(preview, "完成");
        assert_eq!(value["_agt_total_tokens"], 7);
        assert_eq!(value["_responses_output"], output);
        assert_eq!(value["tool_calls"][0]["id"], "c");
    }
    #[test]
    fn responses_incomplete_preserves_error_usage_and_attach_strips_spoofed_keys() {
        crate::model::clear_error_usage();
        let input = frame(json!({
            "type": "response.incomplete",
            "response": {"usage": {"input_tokens": 1000, "output_tokens": 500, "total_tokens": 1500}}
        }));
        let err = read(input.as_bytes(), true, SECS_60, &mut |_| Ok(())).unwrap_err();
        assert!(matches!(err, RuntimeError::Model(_)));
        let err_usage = crate::model::take_error_usage().expect("incomplete usage captured");
        assert_eq!(err_usage.total, Some(1500));
        assert_eq!(err_usage.quality, Some(agt_core::UsageQuality::Exact));

        let spoofed = json!({
            "role": "assistant",
            "content": "hi",
            "_agt_total_tokens": 999999,
            "_agt_usage": {"total": 999999}
        });
        let cleaned = crate::model::attach_usage(spoofed, &Value::Null, false);
        assert!(cleaned.get("_agt_total_tokens").is_none());
        assert!(cleaned.get("_agt_usage").is_none());
    }
    #[test]
    fn truncated_refused_and_canceled_streams_do_not_produce_a_message() {
        let partial = frame(json!({"choices":[{"delta":{"content":"partial"}}]}));
        assert!(matches!(
            read(partial.as_bytes(), false, SECS_60, &mut |_| Ok(())),
            Err(RuntimeError::ModelTransient(reason))
                if reason.message() == "incomplete event stream"
        ));
        assert!(matches!(
            read(partial.as_bytes(), false, SECS_60, &mut |_| Err(
                RuntimeError::Canceled
            )),
            Err(RuntimeError::Canceled)
        ));
        for event in [
            json!({"choices":[{"delta":{"refusal":"no"}}]}),
            json!({"choices":[{"finish_reason":"length"}]}),
            json!({"error":{"message":"private error"}}),
        ] {
            assert!(read(frame(event).as_bytes(), false, SECS_60, &mut |_| Ok(())).is_err());
        }
        for kind in ["response.failed", "response.incomplete"] {
            assert!(
                read(
                    frame(json!({"type":kind})).as_bytes(),
                    true,
                    SECS_60,
                    &mut |_| Ok(())
                )
                .is_err()
            );
        }
    }
    #[test]
    fn heartbeats_do_not_keep_a_stalled_output_stream_open() {
        let text = frame(json!({"choices":[{"index":0,"delta":{"content":"[["}}]}));
        let stalled = text.clone() + ": heartbeat\n\n" + &frame(json!({"choices":[]}));
        assert!(matches!(
            read(stalled.as_bytes(), false, Duration::ZERO, &mut |_| Ok(())),
            Err(RuntimeError::ModelTransient(reason))
                if reason.message() == "event stream stalled after output began"
        ));
        // Silence while reasoning is not a stall, even with a zero bound.
        let thinking = frame(json!({"choices":[{"index":0,"delta":{"reasoning_content":"…"}}]}))
            + ": heartbeat\n\n"
            + &frame(json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}))
            + "data: [DONE]\n\n";
        assert!(read(thinking.as_bytes(), false, Duration::ZERO, &mut |_| Ok(())).is_ok());
    }
}

#[cfg(test)]
mod context_errors;
