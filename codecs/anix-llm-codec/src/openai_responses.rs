//! OpenAI Responses API (`/v1/responses`) Sans-I/O dialect codec (Sections 9.1 & 9.2).

use alloc::{
    borrow::ToOwned,
    collections::{BTreeMap, BTreeSet},
    format,
    string::String,
    vec,
    vec::Vec,
};

use anix_proto::ir::{IrMessage, MediaAttachment};
use anix_proto::provider::{ProviderEvent, RequestHeaderRef};
use serde_json::{Map, Value, json};

use crate::common::{
    CodecError, ResolvedMedia, find_header_ci, parse_optional_cost, parse_tool_arguments,
    resolve_session_header,
};
use crate::{Auth, EncodeOptions};

/// HTTP header round-tripped via `ProviderEvent::Opaque` (`responses_turn_state`).
pub const TURN_STATE_HEADER: &str = "x-codex-turn-state";

/// Resolve the Responses API endpoint URL from `base_url`.
pub fn endpoint_url(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.ends_with("/responses") {
        trimmed.to_owned()
    } else {
        format!("{trimmed}/responses")
    }
}

/// Extract the latest `responses_turn_state` opaque token from assistant history.
pub fn latest_turn_state(messages: &[IrMessage]) -> Option<String> {
    messages.iter().rev().find_map(|msg| match msg {
        IrMessage::Assistant {
            provider_opaque: Some(opaque),
            ..
        } => opaque
            .get("responses_turn_state")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
        _ => None,
    })
}

/// Build the upstream HTTP headers for an OpenAI Responses request.
pub fn build_headers(
    header: &RequestHeaderRef<'_>,
    messages: &[IrMessage],
    auth: Auth<'_>,
    session_id: Option<&str>,
    opts: &EncodeOptions<'_>,
    warnings: &mut Vec<String>,
) -> Vec<(String, String)> {
    let mut headers = vec![
        ("Content-Type".to_owned(), "application/json".to_owned()),
        ("Accept".to_owned(), "text/event-stream".to_owned()),
    ];
    if let Some((k, v)) = auth.into_header() {
        headers.push((k, v));
    }
    if let Some(h) = resolve_session_header(header.params, session_id, warnings) {
        headers.push(h);
    }
    if let Some(turn_state) = latest_turn_state(messages) {
        headers.push((TURN_STATE_HEADER.to_owned(), turn_state));
    }
    for (k, v) in &opts.extra_headers {
        headers.push((k.clone(), v.clone()));
    }
    headers
}

/// Build an OpenAI `/v1/responses` JSON request payload with optional session routing affinity ID
/// (v1.1.1 §9.2). Defaults `prompt_cache_key` to `session_id` unless overridden or disabled via
/// `params.prompt_cache_key = false | null`.
pub fn build_request_body(
    header: &RequestHeaderRef<'_>,
    messages: &[IrMessage],
    model: &str,
    session_id: Option<&str>,
    media: &ResolvedMedia,
) -> Result<(Value, Vec<String>), CodecError> {
    let mut warnings = Vec::new();
    let mut saw_frozen_system = false;
    let mut input_items: Vec<Value> = Vec::new();
    let mut pending_tool_media: Vec<(String, MediaAttachment)> = Vec::new();

    let flush_tool_media = |pending: &mut Vec<(String, MediaAttachment)>,
                            items: &mut Vec<Value>|
     -> Result<(), CodecError> {
        if pending.is_empty() {
            return Ok(());
        }
        let call_ids: Vec<String> = pending.iter().map(|(id, _)| id.clone()).collect();
        let mut content = vec![json!({
            "type": "input_text",
            "text": format!("[attached visual media from tool call(s): {}]", call_ids.join(", "))
        })];
        for (_, m) in pending.drain(..) {
            content.push(encode_media_part(&m, media)?);
        }
        items.push(json!({
            "type": "message",
            "role": "user",
            "content": content
        }));
        Ok(())
    };

    for msg in messages {
        if !matches!(msg, IrMessage::Tool { .. }) {
            flush_tool_media(&mut pending_tool_media, &mut input_items)?;
        }
        match msg {
            IrMessage::System { text, .. } => {
                if !saw_frozen_system {
                    saw_frozen_system = true;
                    input_items.push(json!({
                        "type": "message",
                        "role": "developer",
                        "content": [{ "type": "input_text", "text": text }]
                    }));
                } else {
                    input_items.push(json!({
                        "type": "message",
                        "role": "user",
                        "content": [{ "type": "input_text", "text": text }]
                    }));
                }
            }
            IrMessage::User {
                text,
                media: attachments,
                ..
            } => {
                let mut content = vec![json!({ "type": "input_text", "text": text })];
                for m in attachments {
                    content.push(encode_media_part(m, media)?);
                }
                input_items.push(json!({
                    "type": "message",
                    "role": "user",
                    "content": content
                }));
            }
            IrMessage::Assistant {
                text,
                tool_calls,
                provider_opaque,
                ..
            } => {
                if let Some(opaque) = provider_opaque
                    && let Some(items) = opaque
                        .get("responses_reasoning_items")
                        .and_then(Value::as_array)
                {
                    for item in items {
                        input_items.push(item.clone());
                    }
                }
                if let Some(t) = text
                    && !t.is_empty()
                {
                    input_items.push(json!({
                        "type": "message",
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": t }]
                    }));
                }
                for tc in tool_calls {
                    let args_str =
                        serde_json::to_string(&tc.arguments).unwrap_or_else(|_| "{}".to_owned());
                    input_items.push(json!({
                        "type": "function_call",
                        "call_id": tc.id,
                        "name": tc.name,
                        "arguments": args_str
                    }));
                }
            }
            IrMessage::Tool {
                tool_call_id,
                text,
                media: attachments,
                ..
            } => {
                input_items.push(json!({
                    "type": "function_call_output",
                    "call_id": tool_call_id,
                    "output": text
                }));
                for m in attachments {
                    pending_tool_media.push((tool_call_id.clone(), m.clone()));
                }
            }
        }
    }
    flush_tool_media(&mut pending_tool_media, &mut input_items)?;

    let mut body = Map::new();
    body.insert("model".into(), Value::String(model.to_owned()));
    body.insert("stream".into(), Value::Bool(true));
    body.insert("input".into(), Value::Array(input_items));

    if !header.tools.is_empty() {
        let tools: Vec<Value> = header
            .tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "name": t.name,
                    "description": t.description,
                    "parameters": t.parameters
                })
            })
            .collect();
        body.insert("tools".into(), Value::Array(tools));
    }

    if let Some(max_out) = header.max_output_tokens
        && max_out >= 1
    {
        body.insert("max_output_tokens".into(), Value::from(max_out));
    }

    let trimmed_sid = session_id.map(str::trim).filter(|s| !s.is_empty());
    let mut prompt_cache_key_configured = false;

    for (key, val) in header.params {
        match key.as_str() {
            "session_header" => {}
            "prompt_cache_key" => {
                prompt_cache_key_configured = true;
                match val {
                    Value::Bool(false) | Value::Null => {
                        body.remove("prompt_cache_key");
                    }
                    Value::Bool(true) => {
                        if let Some(sid) = trimmed_sid {
                            body.insert("prompt_cache_key".into(), Value::String(sid.to_owned()));
                        }
                    }
                    Value::String(s) if !s.trim().is_empty() => {
                        body.insert("prompt_cache_key".into(), Value::String(s.clone()));
                    }
                    _ => {
                        warnings.push("ignoring invalid `prompt_cache_key` param".to_owned());
                    }
                }
            }
            "reasoning_effort" => {
                let normalized = match val.as_str() {
                    Some(s) if matches!(s.to_ascii_lowercase().as_str(), "off" | "disabled") => {
                        Value::String("none".into())
                    }
                    _ => val.clone(),
                };
                let reasoning = body
                    .entry("reasoning")
                    .or_insert_with(|| Value::Object(Map::new()));
                if let Some(obj) = reasoning.as_object_mut() {
                    obj.insert("effort".into(), normalized);
                } else {
                    body.insert("reasoning".into(), json!({ "effort": normalized }));
                }
            }
            "temperature"
            | "top_p"
            | "max_tool_calls"
            | "parallel_tool_calls"
            | "truncation"
            | "service_tier"
            | "store"
            | "metadata"
            | "text"
            | "reasoning"
            | "include"
            | "instructions"
            | "prompt_cache_retention"
            | "user" => {
                body.insert(key.clone(), val.clone());
            }
            other => {
                warnings.push(format!("ignoring unsupported param `{other}`"));
            }
        }
    }

    if !prompt_cache_key_configured && let Some(sid) = trimmed_sid {
        body.insert("prompt_cache_key".into(), Value::String(sid.to_owned()));
    }

    Ok((Value::Object(body), warnings))
}

fn encode_media_part(
    media: &MediaAttachment,
    resolved: &ResolvedMedia,
) -> Result<Value, CodecError> {
    let b64 = resolved.resolve_base64(media)?;
    let data_uri = format!("data:{};base64,{b64}", media.mime);
    Ok(json!({
        "type": "input_image",
        "image_url": data_uri
    }))
}

#[derive(Debug, Default)]
struct PendingFunctionCall {
    call_id: String,
    name: String,
    arguments: String,
}

/// Sans-I/O SSE/JSON decoder state for OpenAI Responses responses.
#[derive(Debug, Default)]
pub struct ResponsesStreamState {
    pending_calls: BTreeMap<String, PendingFunctionCall>,
    emitted_call_ids: BTreeSet<String>,
    opaque_items: Vec<Value>,
    turn_state: Option<String>,
    saw_tool_call: bool,
    terminated: bool,
    had_error: bool,
}

impl ResponsesStreamState {
    pub fn set_turn_state(&mut self, turn_state: Option<String>) {
        self.turn_state = turn_state
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
    }

    pub fn ingest_response_headers(&mut self, headers: &[(&str, &str)]) {
        if let Some(val) = find_header_ci(headers, TURN_STATE_HEADER) {
            self.set_turn_state(Some(val.to_owned()));
        }
    }

    pub fn is_terminated(&self) -> bool {
        self.terminated
    }

    pub fn had_error(&self) -> bool {
        self.had_error
    }

    /// Process a single SSE frame into zero or more [`ProviderEvent`]s.
    pub fn dispatch_sse_frame(
        &mut self,
        sse_event: &str,
        data: &str,
        out: &mut Vec<ProviderEvent>,
    ) {
        if self.terminated {
            return;
        }
        if data.trim() == "[DONE]" {
            flush_opaque(&mut self.opaque_items, &mut self.turn_state, out);
            let finish_reason = if self.saw_tool_call {
                "tool_calls"
            } else {
                "stop"
            };
            out.push(ProviderEvent::Done {
                finish_reason: finish_reason.into(),
            });
            self.terminated = true;
            return;
        }

        let Ok(payload) = serde_json::from_str::<Value>(data) else {
            return;
        };

        let ev_type = payload
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or(sse_event);

        match ev_type {
            "response.output_text.delta" => {
                if let Some(delta) = payload.get("delta").and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    out.push(ProviderEvent::TextDelta {
                        text: delta.to_owned(),
                    });
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(delta) = payload.get("delta").and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    out.push(ProviderEvent::ReasoningDelta {
                        text: delta.to_owned(),
                    });
                }
            }
            "response.output_item.added" => {
                if let Some(item) = payload.get("item")
                    && item.get("type").and_then(Value::as_str) == Some("function_call")
                {
                    let item_id = item
                        .get("id")
                        .and_then(Value::as_str)
                        .or_else(|| item.get("call_id").and_then(Value::as_str))
                        .unwrap_or_default()
                        .to_owned();
                    let call_id = item
                        .get("call_id")
                        .and_then(Value::as_str)
                        .unwrap_or(&item_id)
                        .to_owned();
                    let name = item
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let arguments = item
                        .get("arguments")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    if !item_id.is_empty() {
                        self.pending_calls.insert(
                            item_id,
                            PendingFunctionCall {
                                call_id,
                                name,
                                arguments,
                            },
                        );
                    }
                }
            }
            "response.function_call_arguments.delta" => {
                if let Some(item_id) = payload.get("item_id").and_then(Value::as_str)
                    && let Some(delta) = payload.get("delta").and_then(Value::as_str)
                    && let Some(entry) = self.pending_calls.get_mut(item_id)
                {
                    entry.arguments.push_str(delta);
                }
            }
            "response.function_call_arguments.done" => {
                if let Some(item_id) = payload.get("item_id").and_then(Value::as_str)
                    && let Some(entry) = self.pending_calls.get_mut(item_id)
                {
                    if let Some(args) = payload.get("arguments").and_then(Value::as_str) {
                        entry.arguments = args.to_owned();
                    }
                    if !entry.call_id.is_empty()
                        && !entry.name.is_empty()
                        && self.emitted_call_ids.insert(entry.call_id.clone())
                    {
                        out.push(ProviderEvent::ToolCall {
                            id: entry.call_id.clone(),
                            name: entry.name.clone(),
                            arguments: parse_tool_arguments(&entry.arguments),
                        });
                        self.saw_tool_call = true;
                    }
                }
            }
            "response.output_item.done" => {
                if let Some(item) = payload.get("item") {
                    match item.get("type").and_then(Value::as_str) {
                        Some("function_call") => {
                            emit_function_call_item(item, self, out);
                        }
                        Some("reasoning") if item.get("encrypted_content").is_some() => {
                            self.opaque_items.push(item.clone());
                        }
                        _ => {}
                    }
                }
            }
            "response.completed" | "response.incomplete" => {
                if let Some(resp) = payload.get("response") {
                    emit_response_object_tail(resp, self, out);
                }

                flush_opaque(&mut self.opaque_items, &mut self.turn_state, out);

                let finish_reason = if self.saw_tool_call {
                    "tool_calls"
                } else if ev_type == "response.incomplete" {
                    "length"
                } else {
                    "stop"
                };
                out.push(ProviderEvent::Done {
                    finish_reason: finish_reason.into(),
                });
                self.terminated = true;
            }
            "response.failed" | "error" => {
                emit_responses_error(&payload, out);
                self.terminated = true;
                self.had_error = true;
            }
            _ => {}
        }
    }

    /// Decode a non-streaming `application/json` Responses body (or 200-wrapped error).
    pub fn decode_json_body(&mut self, raw: &str, out: &mut Vec<ProviderEvent>) {
        if self.terminated {
            return;
        }
        let payload: Value = match serde_json::from_str(raw) {
            Ok(v) => v,
            Err(err) => {
                out.push(ProviderEvent::Error {
                    code: "invalid_response".into(),
                    message: format!("invalid JSON response body: {err}"),
                    retryable: false,
                });
                self.terminated = true;
                self.had_error = true;
                return;
            }
        };

        if payload.get("error").is_some_and(|v| !v.is_null())
            || payload.get("status").and_then(Value::as_str) == Some("failed")
        {
            emit_responses_error(&payload, out);
            self.terminated = true;
            self.had_error = true;
            return;
        }

        if let Some(outputs) = payload.get("output").and_then(Value::as_array) {
            for item in outputs {
                match item.get("type").and_then(Value::as_str) {
                    Some("message") => {
                        if let Some(content) = item.get("content").and_then(Value::as_array) {
                            for part in content {
                                if let Some(text) = part.get("text").and_then(Value::as_str)
                                    && !text.is_empty()
                                {
                                    out.push(ProviderEvent::TextDelta {
                                        text: text.to_owned(),
                                    });
                                }
                            }
                        }
                    }
                    Some("reasoning") => {
                        if let Some(summary) = item.get("summary").and_then(Value::as_array) {
                            for part in summary {
                                if let Some(text) = part.get("text").and_then(Value::as_str)
                                    && !text.is_empty()
                                {
                                    out.push(ProviderEvent::ReasoningDelta {
                                        text: text.to_owned(),
                                    });
                                }
                            }
                        }
                        if item.get("encrypted_content").is_some() {
                            self.opaque_items.push(item.clone());
                        }
                    }
                    Some("function_call") => {
                        emit_function_call_item(item, self, out);
                    }
                    _ => {}
                }
            }
        }
        emit_response_usage(&payload, out);
        flush_opaque(&mut self.opaque_items, &mut self.turn_state, out);

        let status = payload.get("status").and_then(Value::as_str);
        let finish_reason = if self.saw_tool_call {
            "tool_calls"
        } else if status == Some("incomplete") {
            "length"
        } else {
            "stop"
        };
        out.push(ProviderEvent::Done {
            finish_reason: finish_reason.into(),
        });
        self.terminated = true;
    }

    /// Finalize on clean SSE EOF; emits `stream_truncated` error if no completion frame arrived.
    pub fn finish(&mut self, out: &mut Vec<ProviderEvent>) {
        if self.terminated {
            return;
        }
        out.push(ProviderEvent::Error {
            code: "stream_truncated".into(),
            message: "upstream SSE stream closed without terminal completion event".into(),
            retryable: true,
        });
        self.terminated = true;
        self.had_error = true;
    }
}

fn emit_response_object_tail(
    resp: &Value,
    state: &mut ResponsesStreamState,
    out: &mut Vec<ProviderEvent>,
) {
    if let Some(outputs) = resp.get("output").and_then(Value::as_array) {
        for item in outputs {
            if item.get("type").and_then(Value::as_str) == Some("function_call") {
                emit_function_call_item(item, state, out);
            }
        }
    }
    emit_response_usage(resp, out);
}

fn emit_response_usage(resp: &Value, out: &mut Vec<ProviderEvent>) {
    if let Some(usage) = resp.get("usage") {
        let input_tokens = usage
            .get("input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let output_tokens = usage
            .get("output_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let cached_tokens = usage
            .get("input_tokens_details")
            .and_then(|d| d.get("cached_tokens"))
            .and_then(Value::as_u64);
        let cache_write_tokens = usage
            .get("input_tokens_details")
            .and_then(|d| d.get("cache_write_tokens"))
            .and_then(Value::as_u64)
            .or_else(|| {
                usage
                    .get("cache_creation_input_tokens")
                    .and_then(Value::as_u64)
            });
        let reasoning_tokens = usage
            .get("output_tokens_details")
            .and_then(|d| d.get("reasoning_tokens"))
            .and_then(Value::as_u64);
        let cost = parse_optional_cost(usage);
        out.push(ProviderEvent::Usage {
            input_tokens,
            output_tokens,
            cached_tokens,
            cache_write_tokens,
            reasoning_tokens,
            cost,
        });
    }
}

fn emit_responses_error(payload: &Value, out: &mut Vec<ProviderEvent>) {
    let err_obj = payload
        .get("response")
        .and_then(|r| r.get("error"))
        .or_else(|| payload.get("error"))
        .unwrap_or(payload);
    let code = err_obj
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or("provider_error")
        .to_owned();
    let message = err_obj
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("upstream error event")
        .to_owned();
    let retryable = matches!(
        code.as_str(),
        "rate_limit_exceeded" | "rate_limit" | "server_error" | "overloaded"
    );
    out.push(ProviderEvent::Error {
        code,
        message,
        retryable,
    });
}

fn emit_function_call_item(
    item: &Value,
    state: &mut ResponsesStreamState,
    out: &mut Vec<ProviderEvent>,
) {
    let call_id = item
        .get("call_id")
        .and_then(Value::as_str)
        .or_else(|| item.get("id").and_then(Value::as_str))
        .unwrap_or_default()
        .to_owned();
    let name = item
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let args_str = item
        .get("arguments")
        .and_then(Value::as_str)
        .unwrap_or("{}");
    if !call_id.is_empty() && !name.is_empty() && state.emitted_call_ids.insert(call_id.clone()) {
        out.push(ProviderEvent::ToolCall {
            id: call_id,
            name,
            arguments: parse_tool_arguments(args_str),
        });
        state.saw_tool_call = true;
    }
}

fn flush_opaque(
    opaque_items: &mut Vec<Value>,
    turn_state: &mut Option<String>,
    out: &mut Vec<ProviderEvent>,
) {
    let mut obj = Map::new();
    if !opaque_items.is_empty() {
        let items = core::mem::take(opaque_items);
        obj.insert("responses_reasoning_items".into(), Value::Array(items));
    }
    if let Some(ts) = turn_state.take() {
        obj.insert("responses_turn_state".into(), Value::String(ts));
    }
    if !obj.is_empty() {
        out.push(ProviderEvent::Opaque {
            data: Value::Object(obj),
        });
    }
}
