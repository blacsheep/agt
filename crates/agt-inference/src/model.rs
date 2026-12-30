use std::io::Read;
use std::time::Duration;

use agt_core::CancellationToken;
use serde_json::{Value, json};

use crate::{ResolvedAgent, Result, RuntimeError};

/// Public text deltas and operational phases; never raw private reasoning.
pub enum ModelEvent<'a> {
    Attempt(u32),
    Retrying,
    Text(&'a str),
    Reasoning,
    Tool,
}

/// Returns one complete assistant message (content and/or function tool_calls).
/// Implementations must report truncated/refused responses as errors.
pub trait ModelClient {
    fn complete_stream(
        &mut self,
        agent: &ResolvedAgent,
        messages: &[Value],
        tools: &[Value],
        _progress: &mut dyn FnMut(ModelEvent<'_>) -> Result<()>,
    ) -> Result<Value> {
        self.complete(agent, messages, tools)
    }

    /// Retry waits must observe hosted cancellation as well as the caller token.
    fn check_canceled(&self) -> Result<()> {
        Ok(())
    }
    fn complete(
        &mut self,
        agent: &ResolvedAgent,
        messages: &[Value],
        tools: &[Value],
    ) -> Result<Value>;
}

/// Retries one logical model step, never tools or the whole Run.
pub fn complete_with_retry(
    model: &mut dyn ModelClient,
    agent: &ResolvedAgent,
    messages: &[Value],
    tools: &[Value],
    cancellation: &CancellationToken,
    attempts: &mut u32,
) -> Result<Value> {
    complete_with_progress(
        model,
        agent,
        messages,
        tools,
        cancellation,
        attempts,
        &mut |_| Ok(()),
    )
}

pub fn complete_with_progress(
    model: &mut dyn ModelClient,
    agent: &ResolvedAgent,
    messages: &[Value],
    tools: &[Value],
    cancellation: &CancellationToken,
    attempts: &mut u32,
    progress: &mut dyn FnMut(ModelEvent<'_>) -> Result<()>,
) -> Result<Value> {
    const MAX_ATTEMPTS: u32 = 10;
    for attempt in 1..=MAX_ATTEMPTS {
        check_retry_canceled(model, cancellation)?;
        *attempts = attempt;
        progress(ModelEvent::Attempt(attempt))?;
        let result = model
            .complete_stream(agent, messages, tools, progress)
            .and_then(|message| {
                if message["content"]
                    .as_str()
                    .is_none_or(|s| s.trim().is_empty())
                    && message["tool_calls"].as_array().is_none_or(Vec::is_empty)
                {
                    Err(RuntimeError::ModelTransient("empty model response".into()))
                } else {
                    Ok(message)
                }
            });
        check_retry_canceled(model, cancellation)?;
        match result {
            Ok(message) => return Ok(message),
            Err(error) if retryable(&error) => {
                if attempt == MAX_ATTEMPTS {
                    return Err(RuntimeError::ModelRetriesExhausted {
                        attempts: attempt,
                        last: Box::new(error),
                    });
                }
                progress(ModelEvent::Retrying)?;
                let until = std::time::Instant::now() + retry_delay(&error, attempt);
                while let Some(remaining) = until.checked_duration_since(std::time::Instant::now())
                {
                    check_retry_canceled(model, cancellation)?;
                    std::thread::sleep(remaining.min(Duration::from_millis(50)));
                }
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!()
}
fn check_retry_canceled(model: &dyn ModelClient, token: &CancellationToken) -> Result<()> {
    if token.is_canceled() {
        return Err(RuntimeError::Canceled);
    }
    model.check_canceled()
}
/// Only explicit provider codes trigger compaction; HTTP 413 alone is not token overflow.
pub fn context_rejected(value: &Value) -> bool {
    [&value["error"], &value["response"]["error"], value]
        .iter()
        .any(|error| {
            error["code"] == "context_length_exceeded" || error["type"] == "context_length_exceeded"
        })
}

/// Bounded exponential backoff from 0.25 s. An HTTP status means the provider or a
/// gateway is overloaded or down, so it may wait up to 30 s (about a minute and a half
/// in all); a malformed or empty reply or a dropped connection is retried within 4 s.
fn retry_delay(error: &RuntimeError, attempt: u32) -> Duration {
    let cap = if matches!(error, RuntimeError::HttpStatus(_)) {
        30_000
    } else {
        4_000
    };
    Duration::from_millis((250u64 << (attempt - 1).min(16)).min(cap))
}

/// Timeouts, rate limits and server errors may pass; other client errors, such as
/// a rejected key or an unknown model, fail the same way every time.
fn retryable(error: &RuntimeError) -> bool {
    match error {
        RuntimeError::HttpStatus(status) => matches!(status, 408 | 425 | 429 | 500..=599),
        RuntimeError::ModelTransient(_) => true,
        _ => false,
    }
}

/// Routes HTTP requests by the model's API format; retains its historical name.
#[derive(Default)]
pub struct ChatCompletions;

impl ModelClient for ChatCompletions {
    fn complete(
        &mut self,
        agent: &ResolvedAgent,
        messages: &[Value],
        tools: &[Value],
    ) -> Result<Value> {
        self.complete_stream(agent, messages, tools, &mut |_| Ok(()))
    }
    fn complete_stream(
        &mut self,
        agent: &ResolvedAgent,
        messages: &[Value],
        tools: &[Value],
        progress: &mut dyn FnMut(ModelEvent<'_>) -> Result<()>,
    ) -> Result<Value> {
        let base = reqwest::Url::parse(&agent.provider.base_url).map_err(|e| {
            RuntimeError::Configuration(crate::Reason::because("invalid provider URL", e))
        })?;
        if !matches!(base.scheme(), "http" | "https")
            || !base.username().is_empty()
            || base.password().is_some()
            || base.query().is_some()
            || base.fragment().is_some()
        {
            return Err(RuntimeError::Configuration(
                "provider URL must be HTTP(S) without credentials, query or fragment".into(),
            ));
        }
        let protocol = crate::protocol::select(&agent.model.api_format);
        let request = protocol.request(&base, agent, messages, tools)?;
        let params = &agent.model.params;
        let mut client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(u64::from(params.timeout)))
            .redirect(reqwest::redirect::Policy::none());
        if agt_provider::should_bypass_proxy(&base) {
            client = client.no_proxy();
        }
        let client = client.build().map_err(|e| {
            RuntimeError::Model(crate::Reason::because("cannot create HTTP client", e))
        })?;
        let mut builder = client.post(request.url).json(&request.body);
        for (name, value) in &request.headers {
            builder = builder.header(*name, value);
        }
        let response = builder.send().map_err(|e| {
            RuntimeError::ModelTransient(crate::Reason::because(
                "HTTP request failed or timed out",
                e,
            ))
        })?;
        if !response.status().is_success() {
            let status = response.status().as_u16();
            // Inspect a bounded structured error, never persist provider bodies or credentials.
            let mut bytes = Vec::new();
            if response.take(65537).read_to_end(&mut bytes).is_ok()
                && bytes.len() <= 65536
                && let Ok(body) = serde_json::from_slice::<Value>(&bytes)
                && protocol.context_rejected(&body)
            {
                return Err(RuntimeError::ContextWindowRejected);
            }
            return Err(RuntimeError::HttpStatus(status));
        }
        if response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| {
                v.split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .eq_ignore_ascii_case("text/event-stream")
            })
        {
            return crate::model_stream::read_with(
                response,
                protocol.decoder(),
                Duration::from_secs(u64::from(params.timeout)),
                progress,
            );
        }
        // Compatible providers may ignore stream=true and return a single JSON response.
        const MAX_RESPONSE_BYTES: u64 = 4 * 1024 * 1024;
        let mut bytes = Vec::new();
        response
            .take(MAX_RESPONSE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| {
                RuntimeError::ModelTransient(crate::Reason::because("cannot read HTTP response", e))
            })?;
        if bytes.len() as u64 > MAX_RESPONSE_BYTES {
            return Err(RuntimeError::Model("response exceeds 4 MiB".into()));
        }
        let response: Value = serde_json::from_slice(&bytes).map_err(|e| {
            RuntimeError::ModelTransient(crate::Reason::because("invalid JSON response", e))
        })?;
        if protocol.context_rejected(&response) {
            return Err(RuntimeError::ContextWindowRejected);
        }
        if !response["error"].is_null() {
            return Err(RuntimeError::ModelTransient(
                "model returned an error".into(),
            ));
        }
        if response.is_null() || response.as_object().is_some_and(serde_json::Map::is_empty) {
            return Err(RuntimeError::ModelTransient("empty model response".into()));
        }
        protocol.message(&response)
    }
}

thread_local! {
    static LAST_ERROR_USAGE: std::cell::RefCell<Option<agt_core::TokenUsage>> =
        const { std::cell::RefCell::new(None) };
}

/// Clear any stale usage attached to a previous failed request on this thread.
pub fn clear_error_usage() {
    LAST_ERROR_USAGE.with(|slot| *slot.borrow_mut() = None);
}

/// Save usage observed during a failed or incomplete request on this thread.
/// Never lets a partial/missing snapshot overwrite an already-recorded total.
pub fn set_error_usage(usage: Option<agt_core::TokenUsage>) {
    if let Some(u) = usage
        && !u.is_empty()
    {
        LAST_ERROR_USAGE.with(|slot| {
            let mut current = slot.borrow_mut();
            let incoming_has_total = u.total.is_some();
            let existing_has_total = current.as_ref().is_some_and(|e| e.total.is_some());
            if incoming_has_total || !existing_has_total {
                *current = Some(u);
            }
        });
    }
}

/// Take usage observed during the most recent failed request on this thread.
pub fn take_error_usage() -> Option<agt_core::TokenUsage> {
    LAST_ERROR_USAGE.with(|slot| slot.borrow_mut().take())
}

/// Strip host-only accounting keys that must never be trusted from an upstream provider response.
pub fn strip_reserved_usage(message: &mut Value) {
    if let Some(obj) = message.as_object_mut() {
        obj.remove("_agt_usage");
        obj.remove("_agt_total_tokens");
    }
}

pub(crate) fn parse_openai_usage(usage: &Value, responses: bool) -> Option<agt_core::TokenUsage> {
    if usage.is_null() || !usage.is_object() {
        return None;
    }
    let (input_key, output_key, cached_container, reasoning_container) = if responses {
        (
            "input_tokens",
            "output_tokens",
            "input_tokens_details",
            "output_tokens_details",
        )
    } else {
        (
            "prompt_tokens",
            "completion_tokens",
            "prompt_tokens_details",
            "completion_tokens_details",
        )
    };
    let input = usage[input_key].as_u64();
    let output = usage[output_key].as_u64();
    let cached = usage[cached_container]["cached_tokens"].as_u64();
    let reasoning = usage[reasoning_container]["reasoning_tokens"].as_u64();
    let (total, quality) = if let Some(reported) = usage["total_tokens"].as_u64().filter(|n| *n > 0)
    {
        (Some(reported), Some(agt_core::UsageQuality::Exact))
    } else if let (Some(i), Some(o)) = (input, output) {
        match i.checked_add(o).filter(|n| *n > 0) {
            Some(sum) => (Some(sum), Some(agt_core::UsageQuality::Derived)),
            None => (None, Some(agt_core::UsageQuality::Missing)),
        }
    } else {
        (None, Some(agt_core::UsageQuality::Missing))
    };
    let parsed = agt_core::TokenUsage {
        input,
        output,
        cached,
        cache_write: None,
        reasoning,
        total,
        quality,
    };
    (!parsed.is_empty()).then_some(parsed)
}

// Host-only accounting. Runtime consumes/removes these before appending to history.
pub fn attach_usage(mut message: Value, usage: &Value, responses: bool) -> Value {
    // Always discard any upstream fields sharing our reserved internal names first.
    strip_reserved_usage(&mut message);
    let Some(parsed) = parse_openai_usage(usage, responses) else {
        return message;
    };
    let total = parsed.total.unwrap_or(0);
    let message = set_usage(message, &parsed);
    set_total_tokens(message, total)
}

/// Attach normalized token usage metadata for host-side accounting only.
pub fn set_usage(mut message: Value, usage: &agt_core::TokenUsage) -> Value {
    if !usage.is_empty()
        && let Ok(encoded) = serde_json::to_value(usage)
    {
        message["_agt_usage"] = encoded;
    }
    message
}

/// Extract and remove host-only usage metadata so it never leaks into model history.
pub fn take_usage(message: &mut Value) -> (Option<u64>, Option<agt_core::TokenUsage>) {
    let total = message
        .as_object_mut()
        .and_then(|m| m.remove("_agt_total_tokens"))
        .and_then(|v| v.as_u64());
    let usage = message
        .as_object_mut()
        .and_then(|m| m.remove("_agt_usage"))
        .and_then(|v| serde_json::from_value::<agt_core::TokenUsage>(v).ok())
        .or_else(|| {
            total
                .filter(|n| *n > 0)
                .map(agt_core::TokenUsage::from_total)
        });
    (
        total.or_else(|| usage.as_ref().and_then(|u| u.total)),
        usage,
    )
}

/// Record the provider's token count for this step; zero means unknown.
pub fn set_total_tokens(mut message: Value, total: u64) -> Value {
    if total > 0 {
        message["_agt_total_tokens"] = json!(total);
    }
    message
}

#[cfg(test)]
mod retry_tests {
    use super::*;
    #[test]
    fn only_transient_failures_retry_with_a_bounded_backoff() {
        for status in [408, 425, 429, 500, 502, 503, 504] {
            assert!(retryable(&RuntimeError::HttpStatus(status)), "{status}");
        }
        for status in [400, 401, 403, 404, 422] {
            assert!(!retryable(&RuntimeError::HttpStatus(status)), "{status}");
        }
        assert!(retryable(&RuntimeError::ModelTransient("empty".into())));
        let outage = RuntimeError::HttpStatus(503);
        assert_eq!(retry_delay(&outage, 1), Duration::from_millis(250));
        assert_eq!(retry_delay(&outage, 8), Duration::from_secs(30));
        let total: Duration = (1..10).map(|n| retry_delay(&outage, n)).sum();
        assert!(total > Duration::from_secs(60) && total < Duration::from_secs(120));
        let glitch = RuntimeError::ModelTransient("empty".into());
        assert_eq!(retry_delay(&glitch, 8), Duration::from_secs(4));
    }
}

#[cfg(test)]
mod usage_tests {
    use super::*;
    #[test]
    fn protocol_usage_counts_cached_input_once_and_omissions_fall_back() {
        let message = json!({"role":"assistant","content":"ok"});
        assert_eq!(
            attach_usage(
                message.clone(),
                &json!({"total_tokens":101,"prompt_tokens":100,"completion_tokens":1,"prompt_tokens_details":{"cached_tokens":80}}),
                false
            )["_agt_total_tokens"],
            101
        );
        assert_eq!(
            attach_usage(
                message.clone(),
                &json!({"input_tokens":100,"output_tokens":2,"input_tokens_details":{"cached_tokens":80}}),
                true
            )["_agt_total_tokens"],
            102
        );
        for missing in [
            Value::Null,
            json!({}),
            json!({"total_tokens":0}),
            json!({"total_tokens":-1}),
        ] {
            assert!(
                attach_usage(message.clone(), &missing, false)
                    .get("_agt_total_tokens")
                    .is_none()
            );
        }
    }

    #[test]
    fn partial_error_usage_never_overwrites_recorded_total() {
        clear_error_usage();
        set_error_usage(Some(agt_core::TokenUsage {
            input: Some(1000),
            output: Some(500),
            total: Some(1500),
            quality: Some(agt_core::UsageQuality::Derived),
            ..Default::default()
        }));
        set_error_usage(Some(agt_core::TokenUsage {
            input: Some(1000),
            output: Some(1),
            total: None,
            quality: Some(agt_core::UsageQuality::Missing),
            ..Default::default()
        }));
        let saved = take_error_usage().expect("recorded total kept");
        assert_eq!(saved.total, Some(1500));
        assert_eq!(saved.quality, Some(agt_core::UsageQuality::Derived));

        clear_error_usage();
        let err = crate::protocol::select(&agt_model::ModelApiFormat::Gemini)
            .message(&json!({
                "candidates": [{"finishReason": "MAX_TOKENS", "content": {"parts": [{"text": "cut"}]}}],
                "usageMetadata": {"promptTokenCount": 100, "candidatesTokenCount": 50, "totalTokenCount": 150}
            }))
            .unwrap_err();
        assert!(matches!(err, RuntimeError::Model(_)));
        let gem = take_error_usage().expect("Gemini MAX_TOKENS total kept");
        assert_eq!(gem.total, Some(150));
        assert_eq!(gem.quality, Some(agt_core::UsageQuality::Exact));
    }
}

#[cfg(test)]
mod provider_errors;
