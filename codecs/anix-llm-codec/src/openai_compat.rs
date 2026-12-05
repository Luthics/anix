//! OpenAI-compatible Chat Completions API (`/v1/chat/completions`) Sans-I/O dialect codec (Sections 9.1 & 9.2).

use alloc::{
    borrow::ToOwned,
    collections::{BTreeMap, BTreeSet},
    format,
    string::{String, ToString},
    vec,
    vec::Vec,
};

use anix_proto::ir::{IrMessage, MediaAttachment};
use anix_proto::provider::{ProviderEvent, RequestHeaderRef, TokenUsage};
use serde_json::{Map, Value, json};

use crate::common::{
    CodecError, ResolvedMedia, parse_optional_cost, parse_tool_arguments, resolve_session_header,
};
use crate::{Auth, EncodeOptions};

/// Namespace key stored inside `ProviderEvent::Opaque.data` / `IrMessage::Assistant.provider_opaque`.
pub const OPAQUE_NAMESPACE: &str = "openai_compat";

/// Resolve the Chat Completions endpoint URL from `base_url`.
pub fn endpoint_url(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.ends_with("/chat/completions") {
        trimmed.to_owned()
    } else {
        format!("{trimmed}/chat/completions")
    }
}

/// Build the upstream HTTP headers for an OpenAI-compatible Chat Completions request.
pub fn build_headers(
    header: &RequestHeaderRef<'_>,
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
    for (k, v) in &opts.extra_headers {
        headers.push((k.clone(), v.clone()));
    }
    headers
}

/// Build an OpenAI-compatible `/v1/chat/completions` JSON request payload with optional
/// session routing affinity ID (v1.1.1 §9.2).
///
/// To avoid HTTP 400 errors on strict OpenAI-compatible endpoints, `session_id` is NOT
/// written into the JSON body by default; it is injected only when opted in via
/// `params.prompt_cache_key = true` or `params.session_id = true` (or explicit strings).
pub fn build_request_body(
    header: &RequestHeaderRef<'_>,
    messages_in: &[IrMessage],
    model: &str,
    session_id: Option<&str>,
    media: &ResolvedMedia,
) -> Result<(Value, Vec<String>), CodecError> {
    let mut warnings = Vec::new();
    let mut messages: Vec<Value> = Vec::new();
    let mut saw_first_system = false;
    let mut pending_tool_media: Vec<(String, MediaAttachment)> = Vec::new();

    let flush_tool_media = |pending: &mut Vec<(String, MediaAttachment)>,
                            msgs: &mut Vec<Value>|
     -> Result<(), CodecError> {
        if pending.is_empty() {
            return Ok(());
        }
        let call_ids: Vec<String> = pending.iter().map(|(id, _)| id.clone()).collect();
        let mut content = vec![json!({
            "type": "text",
            "text": format!("[attached visual media from tool call(s): {}]", call_ids.join(", "))
        })];
        for (_, m) in pending.drain(..) {
            content.push(encode_media_part(&m, media)?);
        }
        msgs.push(json!({
            "role": "user",
            "content": content
        }));
        Ok(())
    };

    for msg in messages_in {
        if !matches!(msg, IrMessage::Tool { .. }) {
            flush_tool_media(&mut pending_tool_media, &mut messages)?;
        }
        match msg {
            IrMessage::System { text, .. } => {
                if !saw_first_system {
                    messages.push(json!({
                        "role": "system",
                        "content": text
                    }));
                    saw_first_system = true;
                } else {
                    messages.push(json!({
                        "role": "user",
                        "content": text
                    }));
                }
            }
            IrMessage::User {
                text,
                media: attachments,
                ..
            } => {
                if attachments.is_empty() {
                    messages.push(json!({
                        "role": "user",
                        "content": text
                    }));
                } else {
                    let mut content = vec![json!({ "type": "text", "text": text })];
                    for m in attachments {
                        content.push(encode_media_part(m, media)?);
                    }
                    messages.push(json!({
                        "role": "user",
                        "content": content
                    }));
                }
            }
            IrMessage::Assistant {
                text,
                reasoning,
                tool_calls,
                provider_opaque,
                ..
            } => {
                let mut obj = Map::new();
                obj.insert("role".into(), Value::String("assistant".into()));

                match text.as_deref() {
                    Some(t) if !t.is_empty() => {
                        obj.insert("content".into(), Value::String(t.to_owned()));
                    }
                    _ => {
                        obj.insert("content".into(), Value::Null);
                    }
                }

                let compat_opaque = provider_opaque
                    .as_ref()
                    .and_then(|o| o.get(OPAQUE_NAMESPACE))
                    .and_then(Value::as_object);

                if let Some(opaque) = compat_opaque {
                    if let Some(field) = opaque.get("reasoning_field").and_then(Value::as_str)
                        && matches!(field, "reasoning_content" | "reasoning")
                    {
                        if let Some(r) = reasoning.as_deref()
                            && !r.is_empty()
                        {
                            obj.insert(field.into(), Value::String(r.to_owned()));
                        } else if !tool_calls.is_empty() {
                            obj.insert(field.into(), Value::String(String::new()));
                        }
                    }
                    if let Some(details) = opaque.get("reasoning_details") {
                        obj.insert("reasoning_details".into(), details.clone());
                    }
                }

                if !tool_calls.is_empty() {
                    let tc_extras = compat_opaque
                        .and_then(|o| o.get("tool_call_extra_content"))
                        .and_then(Value::as_object);
                    let calls: Vec<Value> = tool_calls
                        .iter()
                        .map(|tc| {
                            let args_str = serde_json::to_string(&tc.arguments)
                                .unwrap_or_else(|_| "{}".to_owned());
                            let mut tc_obj = Map::new();
                            tc_obj.insert("id".into(), Value::String(tc.id.clone()));
                            tc_obj.insert("type".into(), Value::String("function".into()));
                            tc_obj.insert(
                                "function".into(),
                                json!({
                                    "name": tc.name,
                                    "arguments": args_str
                                }),
                            );
                            if let Some(extra) = tc_extras.and_then(|m| m.get(&tc.id)) {
                                tc_obj.insert("extra_content".into(), extra.clone());
                            }
                            Value::Object(tc_obj)
                        })
                        .collect();
                    obj.insert("tool_calls".into(), Value::Array(calls));
                }

                messages.push(Value::Object(obj));
            }
            IrMessage::Tool {
                tool_call_id,
                text,
                media: attachments,
                ..
            } => {
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": tool_call_id,
                    "content": text
                }));
                for m in attachments {
                    pending_tool_media.push((tool_call_id.clone(), m.clone()));
                }
            }
        }
    }
    flush_tool_media(&mut pending_tool_media, &mut messages)?;

    let mut body = Map::new();
    body.insert("model".into(), Value::String(model.to_owned()));
    body.insert("messages".into(), Value::Array(messages));
    body.insert("stream".into(), Value::Bool(true));
    body.insert("stream_options".into(), json!({ "include_usage": true }));

    if !header.tools.is_empty() {
        let tools: Vec<Value> = header
            .tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.parameters
                    }
                })
            })
            .collect();
        body.insert("tools".into(), Value::Array(tools));
    }

    if let Some(max_out) = header.max_output_tokens
        && max_out >= 1
    {
        body.insert("max_tokens".into(), Value::from(max_out));
    }

    let trimmed_sid = session_id.map(str::trim).filter(|s| !s.is_empty());

    for (key, val) in header.params {
        match key.as_str() {
            "session_header" => {}
            "prompt_cache_key" | "session_id" => match val {
                Value::Bool(true) => {
                    if let Some(sid) = trimmed_sid {
                        body.insert(key.clone(), Value::String(sid.to_owned()));
                    }
                }
                Value::Bool(false) | Value::Null => {
                    body.remove(key);
                }
                Value::String(s) if !s.trim().is_empty() => {
                    body.insert(key.clone(), Value::String(s.clone()));
                }
                _ => {
                    warnings.push(format!("ignoring invalid `{key}` param"));
                }
            },
            "stream_options" => {
                if val.is_null() || *val == Value::Bool(false) {
                    body.remove("stream_options");
                } else if val.is_object() {
                    body.insert("stream_options".into(), val.clone());
                } else {
                    warnings.push("ignoring invalid `stream_options` param".to_owned());
                }
            }
            "max_completion_tokens" => {
                body.remove("max_tokens");
                body.insert("max_completion_tokens".into(), val.clone());
            }
            "extra_body" => {
                if let Some(extra_map) = val.as_object() {
                    for (ek, ev) in extra_map {
                        if matches!(ek.as_str(), "model" | "messages" | "stream" | "tools") {
                            warnings.push(format!("ignoring protected `extra_body.{ek}`"));
                            continue;
                        }
                        body.insert(ek.clone(), ev.clone());
                    }
                } else {
                    warnings.push("ignoring non-object `extra_body` param".to_owned());
                }
            }
            "reasoning_effort"
            | "temperature"
            | "top_p"
            | "frequency_penalty"
            | "presence_penalty"
            | "stop"
            | "seed"
            | "logit_bias"
            | "logprobs"
            | "top_logprobs"
            | "response_format"
            | "tool_choice"
            | "parallel_tool_calls"
            | "service_tier"
            | "store"
            | "metadata"
            | "user"
            | "thinking"
            | "enable_thinking"
            | "reasoning"
            | "chat_template_kwargs"
            | "top_k"
            | "min_p"
            | "repetition_penalty" => {
                body.insert(key.clone(), val.clone());
            }
            other => {
                warnings.push(format!("ignoring unsupported param `{other}`"));
            }
        }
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
        "type": "image_url",
        "image_url": {
            "url": data_uri
        }
    }))
}

#[derive(Debug, Default)]
struct PendingToolCall {
    id: String,
    name: String,
    arguments: String,
    extra_content: Option<Value>,
}

/// Sans-I/O SSE/JSON decoder state for OpenAI-compatible Chat Completions responses.
#[derive(Debug, Default)]
pub struct CompatStreamState {
    pending_calls: BTreeMap<usize, PendingToolCall>,
    emitted_call_ids: BTreeSet<String>,
    next_fallback_index: usize,
    reasoning_field: Option<&'static str>,
    reasoning_details: Vec<Value>,
    tool_call_extra_content: Map<String, Value>,
    last_usage: Option<TokenUsage>,
    finish_reason: Option<String>,
    saw_tool_call: bool,
    terminated: bool,
    had_error: bool,
}

impl CompatStreamState {
    pub fn is_terminated(&self) -> bool {
        self.terminated
    }

    pub fn had_error(&self) -> bool {
        self.had_error
    }

    /// Process a single SSE frame into zero or more [`ProviderEvent`]s.
    pub fn dispatch_sse_frame(&mut self, data: &str, out: &mut Vec<ProviderEvent>) {
        if self.terminated {
            return;
        }
        if data.trim() == "[DONE]" {
            self.finalize_stream(out);
            return;
        }

        let Ok(payload) = serde_json::from_str::<Value>(data) else {
            return;
        };

        if maybe_handle_inline_error(&payload, out) {
            self.terminated = true;
            self.had_error = true;
            return;
        }

        if let Some(usage) = payload.get("usage").and_then(parse_usage) {
            self.last_usage = Some(usage);
        }

        if let Some(choice) = payload
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
        {
            if let Some(delta) = choice.get("delta") {
                apply_message_or_delta(delta, self, out);
            } else if let Some(msg) = choice.get("message") {
                apply_message_or_delta(msg, self, out);
            }

            if let Some(fr) = choice.get("finish_reason").and_then(Value::as_str)
                && !fr.is_empty()
            {
                self.finish_reason = Some(fr.to_owned());
            }
        }
    }

    /// Parse a non-streaming `application/json` Chat Completion (or 200-wrapped error) body.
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

        if maybe_handle_inline_error(&payload, out) {
            self.terminated = true;
            self.had_error = true;
            return;
        }

        if let Some(usage) = payload.get("usage").and_then(parse_usage) {
            self.last_usage = Some(usage);
        }

        if let Some(choice) = payload
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
        {
            if let Some(msg) = choice.get("message") {
                apply_message_or_delta(msg, self, out);
            }
            if let Some(fr) = choice.get("finish_reason").and_then(Value::as_str)
                && !fr.is_empty()
            {
                self.finish_reason = Some(fr.to_owned());
            }
        }

        self.finalize_stream(out);
    }

    /// Finalize on clean SSE EOF; emits `Done` if `finish_reason` was observed, else `stream_truncated`.
    pub fn finish(&mut self, out: &mut Vec<ProviderEvent>) {
        if self.terminated {
            return;
        }
        if self.finish_reason.is_some() {
            self.finalize_stream(out);
        } else {
            out.push(ProviderEvent::Error {
                code: "stream_truncated".into(),
                message: "upstream SSE stream closed without terminal completion event".into(),
                retryable: true,
            });
            self.terminated = true;
            self.had_error = true;
        }
    }

    fn finalize_stream(&mut self, out: &mut Vec<ProviderEvent>) {
        let pending = core::mem::take(&mut self.pending_calls);
        for (idx, tc) in pending {
            if tc.name.is_empty() {
                continue;
            }
            let call_id = if tc.id.is_empty() {
                format!("call_{idx}")
            } else {
                tc.id
            };
            if self.emitted_call_ids.insert(call_id.clone()) {
                if let Some(extra) = tc.extra_content {
                    self.tool_call_extra_content.insert(call_id.clone(), extra);
                }
                out.push(ProviderEvent::ToolCall {
                    id: call_id,
                    name: tc.name,
                    arguments: parse_tool_arguments(&tc.arguments),
                });
                self.saw_tool_call = true;
            }
        }

        if let Some(u) = self.last_usage.take() {
            out.push(ProviderEvent::Usage {
                input_tokens: u.input_tokens,
                output_tokens: u.output_tokens,
                cached_tokens: u.cached_tokens,
                cache_write_tokens: u.cache_write_tokens,
                reasoning_tokens: u.reasoning_tokens,
                cost: u.cost,
            });
        }

        let mut compat_meta = Map::new();
        if let Some(field) = self.reasoning_field {
            compat_meta.insert("reasoning_field".into(), Value::String(field.into()));
        }
        if !self.reasoning_details.is_empty() {
            let details = core::mem::take(&mut self.reasoning_details);
            compat_meta.insert("reasoning_details".into(), Value::Array(details));
        }
        if !self.tool_call_extra_content.is_empty() {
            let extras = core::mem::take(&mut self.tool_call_extra_content);
            compat_meta.insert("tool_call_extra_content".into(), Value::Object(extras));
        }
        if !compat_meta.is_empty() {
            out.push(ProviderEvent::Opaque {
                data: json!({ OPAQUE_NAMESPACE: Value::Object(compat_meta) }),
            });
        }

        let finish_reason = if self.saw_tool_call {
            "tool_calls".to_owned()
        } else {
            self.finish_reason
                .clone()
                .unwrap_or_else(|| "stop".to_owned())
        };
        out.push(ProviderEvent::Done { finish_reason });
        self.terminated = true;
    }
}

fn apply_message_or_delta(
    obj: &Value,
    state: &mut CompatStreamState,
    out: &mut Vec<ProviderEvent>,
) {
    let mut emitted_reasoning = false;
    if let Some(r) = obj.get("reasoning_content").and_then(Value::as_str) {
        state.reasoning_field = Some("reasoning_content");
        if !r.is_empty() {
            out.push(ProviderEvent::ReasoningDelta { text: r.to_owned() });
            emitted_reasoning = true;
        }
    } else if let Some(r) = obj.get("reasoning").and_then(Value::as_str) {
        if state.reasoning_field.is_none() {
            state.reasoning_field = Some("reasoning");
        }
        if !r.is_empty() {
            out.push(ProviderEvent::ReasoningDelta { text: r.to_owned() });
            emitted_reasoning = true;
        }
    }

    if let Some(details) = obj.get("reasoning_details").and_then(Value::as_array) {
        for item in details {
            push_or_merge_reasoning_detail(&mut state.reasoning_details, item);
            if !emitted_reasoning
                && let Some(text) = item
                    .get("text")
                    .and_then(Value::as_str)
                    .or_else(|| item.get("summary").and_then(Value::as_str))
                && !text.is_empty()
            {
                out.push(ProviderEvent::ReasoningDelta {
                    text: text.to_owned(),
                });
            }
        }
    }

    if let Some(content) = obj.get("content").and_then(Value::as_str)
        && !content.is_empty()
    {
        out.push(ProviderEvent::TextDelta {
            text: content.to_owned(),
        });
    }
    if let Some(refusal) = obj.get("refusal").and_then(Value::as_str)
        && !refusal.is_empty()
    {
        out.push(ProviderEvent::TextDelta {
            text: refusal.to_owned(),
        });
    }

    if let Some(tool_calls) = obj.get("tool_calls").and_then(Value::as_array) {
        for tc in tool_calls {
            accumulate_tool_call_delta(tc, state);
        }
    }
}

fn accumulate_tool_call_delta(tc: &Value, state: &mut CompatStreamState) {
    let chunk_id = tc
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());

    let idx = if let Some(explicit_idx) = tc.get("index").and_then(Value::as_u64) {
        let explicit_idx = explicit_idx as usize;
        if let Some(new_id) = chunk_id
            && let Some(existing) = state.pending_calls.get(&explicit_idx)
            && !existing.id.is_empty()
            && existing.id != new_id
        {
            let next = state
                .pending_calls
                .keys()
                .next_back()
                .map_or(0, |k| k + 1)
                .max(state.next_fallback_index);
            state.next_fallback_index = next + 1;
            next
        } else {
            state.next_fallback_index = state.next_fallback_index.max(explicit_idx + 1);
            explicit_idx
        }
    } else if let Some(new_id) = chunk_id {
        if let Some((&existing_idx, _)) = state.pending_calls.iter().find(|(_, p)| p.id == new_id) {
            existing_idx
        } else {
            let next = state.next_fallback_index;
            state.next_fallback_index = next + 1;
            next
        }
    } else if let Some((&last_idx, _)) = state.pending_calls.iter().next_back() {
        last_idx
    } else {
        let next = state.next_fallback_index;
        state.next_fallback_index = next + 1;
        next
    };

    let entry = state.pending_calls.entry(idx).or_default();
    if let Some(id) = chunk_id {
        entry.id = id.to_owned();
    }
    if let Some(func) = tc.get("function") {
        if let Some(name) = func.get("name").and_then(Value::as_str)
            && !name.is_empty()
            && entry.name.is_empty()
        {
            entry.name = name.to_owned();
        }
        if let Some(args_val) = func.get("arguments") {
            match args_val {
                Value::String(s) => entry.arguments.push_str(s),
                Value::Object(_) => {
                    if let Ok(serialized) = serde_json::to_string(args_val) {
                        entry.arguments = serialized;
                    }
                }
                _ => {}
            }
        }
    }
    if let Some(extra) = tc.get("extra_content")
        && !extra.is_null()
    {
        entry.extra_content = Some(extra.clone());
    }
}

fn maybe_handle_inline_error(payload: &Value, out: &mut Vec<ProviderEvent>) -> bool {
    let Some(err_obj) = payload.get("error").filter(|v| !v.is_null()) else {
        return false;
    };
    let code = err_obj
        .get("code")
        .and_then(|v| {
            v.as_str()
                .map(ToOwned::to_owned)
                .or_else(|| v.as_u64().map(|n| n.to_string()))
        })
        .or_else(|| {
            err_obj
                .get("type")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        })
        .unwrap_or_else(|| "provider_error".into());
    let message = err_obj
        .get("message")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .or_else(|| err_obj.as_str().map(ToOwned::to_owned))
        .unwrap_or_else(|| "upstream error event".into());
    let numeric_code = err_obj
        .get("code")
        .and_then(Value::as_u64)
        .or_else(|| code.parse::<u64>().ok());
    let retryable = matches!(
        code.as_str(),
        "rate_limit_exceeded"
            | "rate_limit"
            | "server_error"
            | "overloaded"
            | "overloaded_error"
            | "upstream_error"
            | "timeout"
    ) || numeric_code.is_some_and(|n| n == 429 || n == 408 || n >= 500);

    out.push(ProviderEvent::Error {
        code,
        message,
        retryable,
    });
    true
}

fn parse_usage(usage: &Value) -> Option<TokenUsage> {
    if !usage.is_object() {
        return None;
    }
    let input_tokens = usage
        .get("prompt_tokens")
        .and_then(Value::as_u64)
        .or_else(|| usage.get("input_tokens").and_then(Value::as_u64))?;
    let output_tokens = usage
        .get("completion_tokens")
        .and_then(Value::as_u64)
        .or_else(|| usage.get("output_tokens").and_then(Value::as_u64))
        .unwrap_or(0);

    let cached_tokens = usage
        .get("prompt_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_u64)
        .or_else(|| usage.get("prompt_cache_hit_tokens").and_then(Value::as_u64))
        .or_else(|| {
            usage
                .get("input_tokens_details")
                .and_then(|d| d.get("cached_tokens"))
                .and_then(Value::as_u64)
        })
        .or_else(|| usage.get("cache_read_input_tokens").and_then(Value::as_u64));

    let cache_write_tokens = usage
        .get("prompt_tokens_details")
        .and_then(|d| {
            d.get("cache_write_tokens")
                .or_else(|| d.get("cache_creation_tokens"))
        })
        .and_then(Value::as_u64)
        .or_else(|| {
            usage
                .get("cache_creation_input_tokens")
                .and_then(Value::as_u64)
        })
        .or_else(|| {
            usage
                .get("input_tokens_details")
                .and_then(|d| d.get("cache_write_tokens"))
                .and_then(Value::as_u64)
        });

    let reasoning_tokens = usage
        .get("completion_tokens_details")
        .and_then(|d| d.get("reasoning_tokens"))
        .and_then(Value::as_u64)
        .or_else(|| {
            usage
                .get("output_tokens_details")
                .and_then(|d| d.get("reasoning_tokens"))
                .and_then(Value::as_u64)
        });

    let cost = parse_optional_cost(usage);

    Some(TokenUsage {
        input_tokens,
        output_tokens,
        cached_tokens,
        cache_write_tokens,
        reasoning_tokens,
        cost,
    })
}

fn push_or_merge_reasoning_detail(acc: &mut Vec<Value>, item: &Value) {
    if let Some(item_obj) = item.as_object()
        && item_obj.get("data").is_none()
        && item_obj.get("signature").is_none()
        && let Some(last) = acc.last_mut().and_then(Value::as_object_mut)
        && last.get("type") == item_obj.get("type")
        && last.get("index") == item_obj.get("index")
        && last.get("id") == item_obj.get("id")
        && last.get("data").is_none()
        && last.get("signature").is_none()
    {
        if let Some(delta) = item_obj.get("text").and_then(Value::as_str)
            && let Some(Value::String(existing)) = last.get_mut("text")
        {
            existing.push_str(delta);
            return;
        }
        if let Some(delta) = item_obj.get("summary").and_then(Value::as_str)
            && let Some(Value::String(existing)) = last.get_mut("summary")
        {
            existing.push_str(delta);
            return;
        }
    }
    acc.push(item.clone());
}
