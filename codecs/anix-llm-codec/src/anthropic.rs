//! Anthropic Messages API (`/v1/messages`) Sans-I/O dialect codec (Sections 9.1 & 9.2).
//!
//! Key protocol guarantees:
//! - Preserves the frozen leading `system` prefix with ephemeral prompt-caching breakpoints
//!   (can be disabled via `params.prompt_caching = false`).
//! - Enforces Anthropic's strict `user` / `assistant` alternation by merging adjacent
//!   same-role blocks (including contiguous `tool_result` batches and degraded `runtime_update`s).
//! - Preserves native multimodal `image` blocks inside `tool_result.content` and `is_error`.
//! - Persists and replays signed `thinking` and `redacted_thinking` blocks via `provider_opaque`.
//! - Normalizes Anthropic's non-inclusive `input_tokens` to RFC Section 9.2 inclusive totals:
//!   `input_tokens_inclusive = input_tokens + cache_read_input_tokens + cache_creation_input_tokens`.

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
    ANTHROPIC_BROWSER_DIRECT_HEADER, CodecError, ResolvedMedia, parse_optional_cost,
    parse_tool_arguments, resolve_session_header,
};
use crate::{Auth, EncodeOptions};

/// Default `anthropic-version` header when not overridden via `params.anthropic_version`.
pub const DEFAULT_ANTHROPIC_VERSION: &str = "2023-06-01";

/// Default `max_tokens` required by Anthropic `/v1/messages` when `max_output_tokens` is omitted.
const DEFAULT_MAX_TOKENS: u32 = 8192;

/// Namespace key stored inside `ProviderEvent::Opaque.data` / `IrMessage::Assistant.provider_opaque`.
pub const OPAQUE_NAMESPACE: &str = "anthropic";

/// Resolve the Anthropic Messages endpoint URL from `base_url`.
pub fn endpoint_url(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.ends_with("/messages") {
        trimmed.to_owned()
    } else if trimmed.ends_with("/v1") {
        format!("{trimmed}/messages")
    } else {
        format!("{trimmed}/v1/messages")
    }
}

/// Build the upstream HTTP headers for an Anthropic Messages request.
pub fn build_headers(
    header: &RequestHeaderRef<'_>,
    auth: Auth<'_>,
    session_id: Option<&str>,
    opts: &EncodeOptions<'_>,
    warnings: &mut Vec<String>,
) -> Vec<(String, String)> {
    let anthropic_version = header
        .params
        .get("anthropic_version")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(DEFAULT_ANTHROPIC_VERSION)
        .to_owned();

    let mut headers = vec![
        ("Content-Type".to_owned(), "application/json".to_owned()),
        ("Accept".to_owned(), "text/event-stream".to_owned()),
        ("anthropic-version".to_owned(), anthropic_version),
    ];
    if let Some((k, v)) = auth.into_header() {
        headers.push((k, v));
    }
    if opts.browser_direct {
        headers.push((
            ANTHROPIC_BROWSER_DIRECT_HEADER.to_owned(),
            "true".to_owned(),
        ));
    }
    if let Some(h) = resolve_session_header(header.params, session_id, warnings) {
        headers.push(h);
    }
    if let Some(beta_val) = header.params.get("anthropic_beta") {
        let beta = match beta_val {
            Value::String(s) if !s.trim().is_empty() => Some(s.clone()),
            Value::Array(arr) => {
                let joined: Vec<&str> = arr
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .collect();
                if joined.is_empty() {
                    None
                } else {
                    Some(joined.join(","))
                }
            }
            _ => None,
        };
        if let Some(b) = beta {
            headers.push(("anthropic-beta".to_owned(), b));
        }
    }
    for (k, v) in &opts.extra_headers {
        headers.push((k.clone(), v.clone()));
    }
    headers
}

/// Build an Anthropic `/v1/messages` JSON request payload from Canonical IR v1 components.
pub fn build_request_body(
    header: &RequestHeaderRef<'_>,
    messages_in: &[IrMessage],
    model: &str,
    media: &ResolvedMedia,
) -> Result<(Value, Vec<String>), CodecError> {
    let mut warnings = Vec::new();
    let prompt_caching = header
        .params
        .get("prompt_caching")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let mut system_text: Option<String> = None;
    let mut messages: Vec<Value> = Vec::new();

    for msg in messages_in {
        match msg {
            IrMessage::System { text, .. } => {
                if system_text.is_none() {
                    system_text = Some(text.clone());
                } else {
                    push_role_blocks(&mut messages, "user", vec![text_block(text)]);
                }
            }
            IrMessage::User {
                text,
                media: attachments,
                ..
            } => {
                let mut blocks = Vec::new();
                if !text.is_empty() || attachments.is_empty() {
                    blocks.push(text_block(text));
                }
                for m in attachments {
                    blocks.push(encode_media_block(m, media)?);
                }
                push_role_blocks(&mut messages, "user", blocks);
            }
            IrMessage::Assistant {
                text,
                tool_calls,
                provider_opaque,
                ..
            } => {
                let mut blocks = Vec::new();

                if let Some(opaque) = provider_opaque
                    .as_ref()
                    .and_then(|o| o.get(OPAQUE_NAMESPACE))
                    .and_then(|a| a.get("thinking_blocks"))
                    .and_then(Value::as_array)
                {
                    for item in opaque {
                        blocks.push(item.clone());
                    }
                }

                if let Some(t) = text
                    && !t.is_empty()
                {
                    blocks.push(text_block(t));
                }

                for tc in tool_calls {
                    let input = match &tc.arguments {
                        Value::Object(_) => tc.arguments.clone(),
                        Value::Null => json!({}),
                        other => json!({ "raw": other }),
                    };
                    blocks.push(json!({
                        "type": "tool_use",
                        "id": tc.id,
                        "name": tc.name,
                        "input": input
                    }));
                }

                if !blocks.is_empty() {
                    push_role_blocks(&mut messages, "assistant", blocks);
                }
            }
            IrMessage::Tool {
                tool_call_id,
                is_error,
                text,
                media: attachments,
                ..
            } => {
                let mut tr = Map::new();
                tr.insert("type".into(), Value::String("tool_result".into()));
                tr.insert("tool_use_id".into(), Value::String(tool_call_id.clone()));
                if *is_error {
                    tr.insert("is_error".into(), Value::Bool(true));
                }
                if attachments.is_empty() {
                    tr.insert("content".into(), Value::String(text.clone()));
                } else {
                    let mut content_blocks = vec![text_block(text)];
                    for m in attachments {
                        content_blocks.push(encode_media_block(m, media)?);
                    }
                    tr.insert("content".into(), Value::Array(content_blocks));
                }
                push_role_blocks(&mut messages, "user", vec![Value::Object(tr)]);
            }
        }
    }

    if prompt_caching
        && let Some(last_msg) = messages.last_mut()
        && last_msg.get("role").and_then(Value::as_str) == Some("user")
        && let Some(content) = last_msg.get_mut("content").and_then(Value::as_array_mut)
        && let Some(last_block) = content.last_mut().and_then(Value::as_object_mut)
    {
        last_block.insert("cache_control".into(), json!({ "type": "ephemeral" }));
    }

    let mut body = Map::new();
    body.insert("model".into(), Value::String(model.to_owned()));
    body.insert("stream".into(), Value::Bool(true));

    let explicit_max_tokens = header.max_output_tokens.filter(|&v| v >= 1);
    let mut max_tokens = explicit_max_tokens.unwrap_or(DEFAULT_MAX_TOKENS);
    body.insert("max_tokens".into(), Value::from(max_tokens));

    if let Some(sys) = system_text {
        let mut sys_block = Map::new();
        sys_block.insert("type".into(), Value::String("text".into()));
        sys_block.insert("text".into(), Value::String(sys));
        if prompt_caching {
            sys_block.insert("cache_control".into(), json!({ "type": "ephemeral" }));
        }
        body.insert(
            "system".into(),
            Value::Array(vec![Value::Object(sys_block)]),
        );
    }

    body.insert("messages".into(), Value::Array(messages));

    if !header.tools.is_empty() {
        let mut tools: Vec<Value> = header
            .tools
            .iter()
            .map(|t| {
                json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": t.parameters
                })
            })
            .collect();
        if prompt_caching && let Some(last_tool) = tools.last_mut().and_then(Value::as_object_mut) {
            last_tool.insert("cache_control".into(), json!({ "type": "ephemeral" }));
        }
        body.insert("tools".into(), Value::Array(tools));
    }

    let has_explicit_thinking = header.params.contains_key("thinking");

    for (key, val) in header.params {
        match key.as_str() {
            "prompt_caching" | "anthropic_version" | "anthropic_beta" | "session_header" => {}
            "reasoning_effort" => {
                if !has_explicit_thinking && let Some(effort) = val.as_str() {
                    match effort.to_ascii_lowercase().as_str() {
                        "none" | "off" | "disabled" => {
                            body.insert("thinking".into(), json!({ "type": "disabled" }));
                        }
                        "low" | "medium" | "high" | "xhigh" | "max" => {
                            let target_budget: u32 = match effort.to_ascii_lowercase().as_str() {
                                "low" => 2048,
                                "medium" => 8192,
                                "high" => 16384,
                                _ => 32768,
                            };
                            let budget = if explicit_max_tokens.is_none() {
                                if max_tokens <= target_budget {
                                    max_tokens = target_budget.saturating_add(4096);
                                    body.insert("max_tokens".into(), Value::from(max_tokens));
                                }
                                target_budget
                            } else if max_tokens > 1024 {
                                target_budget.min(max_tokens - 1024).max(1024)
                            } else {
                                warnings.push(format!(
                                    "max_output_tokens ({max_tokens}) too small for extended thinking (need > 1024); omitting `thinking`"
                                ));
                                continue;
                            };
                            body.insert(
                                "thinking".into(),
                                json!({ "type": "enabled", "budget_tokens": budget }),
                            );
                        }
                        other => {
                            warnings.push(format!(
                                "ignoring unknown `reasoning_effort` value `{other}`"
                            ));
                        }
                    }
                }
            }
            "stop" => match val {
                Value::String(s) => {
                    body.insert(
                        "stop_sequences".into(),
                        Value::Array(vec![Value::String(s.clone())]),
                    );
                }
                Value::Array(_) => {
                    body.insert("stop_sequences".into(), val.clone());
                }
                _ => {
                    warnings.push("ignoring invalid `stop` param".to_owned());
                }
            },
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
            "temperature" | "top_p" | "top_k" | "stop_sequences" | "tool_choice" | "metadata"
            | "service_tier" | "thinking" | "output_config" => {
                body.insert(key.clone(), val.clone());
            }
            other => {
                warnings.push(format!("ignoring unsupported param `{other}`"));
            }
        }
    }

    Ok((Value::Object(body), warnings))
}

fn text_block(text: &str) -> Value {
    json!({ "type": "text", "text": text })
}

fn encode_media_block(
    media: &MediaAttachment,
    resolved: &ResolvedMedia,
) -> Result<Value, CodecError> {
    let b64 = resolved.resolve_base64(media)?;
    Ok(json!({
        "type": "image",
        "source": {
            "type": "base64",
            "media_type": media.mime,
            "data": b64
        }
    }))
}

fn push_role_blocks(messages: &mut Vec<Value>, role: &str, mut blocks: Vec<Value>) {
    if let Some(last) = messages.last_mut()
        && last.get("role").and_then(Value::as_str) == Some(role)
        && let Some(arr) = last.get_mut("content").and_then(Value::as_array_mut)
    {
        arr.append(&mut blocks);
        return;
    }
    messages.push(json!({
        "role": role,
        "content": blocks
    }));
}

#[derive(Debug, Default)]
struct PendingToolUse {
    id: String,
    name: String,
    arguments: String,
    initial_input: Option<Value>,
}

#[derive(Debug, Default)]
struct PendingThinking {
    thinking: String,
    signature: String,
}

#[derive(Debug, Default)]
struct RawAnthropicUsage {
    saw_any: bool,
    uncached_input_tokens: u64,
    cache_read_input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    output_tokens: u64,
    cost: Option<f64>,
}

impl RawAnthropicUsage {
    fn merge_from(&mut self, obj: &Value) {
        if !obj.is_object() {
            return;
        }
        self.saw_any = true;
        if let Some(v) = obj.get("input_tokens").and_then(Value::as_u64) {
            self.uncached_input_tokens = v;
        }
        if let Some(v) = obj.get("cache_read_input_tokens").and_then(Value::as_u64) {
            self.cache_read_input_tokens = Some(v);
        }
        if let Some(v) = obj
            .get("cache_creation_input_tokens")
            .and_then(Value::as_u64)
        {
            self.cache_creation_input_tokens = Some(v);
        }
        if let Some(v) = obj.get("output_tokens").and_then(Value::as_u64) {
            self.output_tokens = v;
        }
        if let Some(c) = parse_optional_cost(obj) {
            self.cost = Some(c);
        }
    }

    fn to_inclusive_event(&self) -> ProviderEvent {
        let cached = self.cache_read_input_tokens.unwrap_or(0);
        let cache_write = self.cache_creation_input_tokens.unwrap_or(0);
        let inclusive_input = self
            .uncached_input_tokens
            .saturating_add(cached)
            .saturating_add(cache_write);
        ProviderEvent::Usage {
            input_tokens: inclusive_input,
            output_tokens: self.output_tokens,
            cached_tokens: self.cache_read_input_tokens,
            cache_write_tokens: self.cache_creation_input_tokens,
            reasoning_tokens: None,
            cost: self.cost,
        }
    }
}

/// Sans-I/O SSE/JSON decoder state for Anthropic Messages responses.
#[derive(Debug, Default)]
pub struct AnthropicStreamState {
    pending_tools: BTreeMap<usize, PendingToolUse>,
    pending_thinking: BTreeMap<usize, PendingThinking>,
    emitted_call_ids: BTreeSet<String>,
    opaque_thinking_blocks: Vec<Value>,
    usage: RawAnthropicUsage,
    stop_reason: Option<String>,
    saw_tool_call: bool,
    terminated: bool,
    had_error: bool,
}

impl AnthropicStreamState {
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
        let Ok(payload) = serde_json::from_str::<Value>(data) else {
            return;
        };

        let ev_type = payload
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or(sse_event);

        match ev_type {
            "ping" => {}
            "message_start" => {
                if let Some(usage) = payload.get("message").and_then(|m| m.get("usage")) {
                    self.usage.merge_from(usage);
                }
            }
            "content_block_start" => {
                let idx = payload.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                if let Some(block) = payload.get("content_block") {
                    match block.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            if let Some(t) = block.get("text").and_then(Value::as_str)
                                && !t.is_empty()
                            {
                                out.push(ProviderEvent::TextDelta { text: t.to_owned() });
                            }
                        }
                        Some("thinking") => {
                            let thinking = block
                                .get("thinking")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned();
                            let signature = block
                                .get("signature")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned();
                            if !thinking.is_empty() {
                                out.push(ProviderEvent::ReasoningDelta {
                                    text: thinking.clone(),
                                });
                            }
                            self.pending_thinking.insert(
                                idx,
                                PendingThinking {
                                    thinking,
                                    signature,
                                },
                            );
                        }
                        Some("redacted_thinking") => {
                            self.opaque_thinking_blocks.push(block.clone());
                        }
                        Some("tool_use") => {
                            let id = block
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned();
                            let name = block
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned();
                            let initial_input = block
                                .get("input")
                                .filter(|v| v.as_object().is_some_and(|m| !m.is_empty()))
                                .cloned();
                            self.pending_tools.insert(
                                idx,
                                PendingToolUse {
                                    id,
                                    name,
                                    arguments: String::new(),
                                    initial_input,
                                },
                            );
                        }
                        _ => {}
                    }
                }
            }
            "content_block_delta" => {
                let idx = payload.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                if let Some(delta) = payload.get("delta") {
                    match delta.get("type").and_then(Value::as_str) {
                        Some("text_delta") => {
                            if let Some(t) = delta.get("text").and_then(Value::as_str)
                                && !t.is_empty()
                            {
                                out.push(ProviderEvent::TextDelta { text: t.to_owned() });
                            }
                        }
                        Some("thinking_delta") => {
                            if let Some(t) = delta.get("thinking").and_then(Value::as_str)
                                && !t.is_empty()
                            {
                                let entry = self.pending_thinking.entry(idx).or_default();
                                entry.thinking.push_str(t);
                                out.push(ProviderEvent::ReasoningDelta { text: t.to_owned() });
                            }
                        }
                        Some("signature_delta") => {
                            if let Some(sig) = delta.get("signature").and_then(Value::as_str) {
                                let entry = self.pending_thinking.entry(idx).or_default();
                                entry.signature.push_str(sig);
                            }
                        }
                        Some("input_json_delta") => {
                            if let Some(partial) = delta.get("partial_json").and_then(Value::as_str)
                                && let Some(entry) = self.pending_tools.get_mut(&idx)
                            {
                                entry.arguments.push_str(partial);
                            }
                        }
                        _ => {}
                    }
                }
            }
            "content_block_stop" => {
                let idx = payload.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                if let Some(thinking) = self.pending_thinking.remove(&idx)
                    && !thinking.signature.is_empty()
                {
                    self.opaque_thinking_blocks.push(json!({
                        "type": "thinking",
                        "thinking": thinking.thinking,
                        "signature": thinking.signature
                    }));
                }
                if let Some(tc) = self.pending_tools.remove(&idx) {
                    emit_pending_tool(idx, tc, self, out);
                }
            }
            "message_delta" => {
                if let Some(sr) = payload
                    .get("delta")
                    .and_then(|d| d.get("stop_reason"))
                    .and_then(Value::as_str)
                    && !sr.is_empty()
                {
                    self.stop_reason = Some(sr.to_owned());
                }
                if let Some(usage) = payload.get("usage") {
                    self.usage.merge_from(usage);
                }
            }
            "message_stop" => {
                self.finalize_stream(out);
            }
            "error" => {
                emit_anthropic_error(&payload, out);
                self.terminated = true;
                self.had_error = true;
            }
            _ => {}
        }
    }

    /// Parse a non-streaming `application/json` Anthropic Messages response (or 200-wrapped error).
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

        if payload.get("type").and_then(Value::as_str) == Some("error")
            || payload.get("error").is_some_and(|v| !v.is_null())
        {
            emit_anthropic_error(&payload, out);
            self.terminated = true;
            self.had_error = true;
            return;
        }

        if let Some(usage) = payload.get("usage") {
            self.usage.merge_from(usage);
        }
        if let Some(sr) = payload.get("stop_reason").and_then(Value::as_str) {
            self.stop_reason = Some(sr.to_owned());
        }

        if let Some(blocks) = payload.get("content").and_then(Value::as_array) {
            for block in blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(t) = block.get("text").and_then(Value::as_str)
                            && !t.is_empty()
                        {
                            out.push(ProviderEvent::TextDelta { text: t.to_owned() });
                        }
                    }
                    Some("thinking") => {
                        if let Some(t) = block.get("thinking").and_then(Value::as_str)
                            && !t.is_empty()
                        {
                            out.push(ProviderEvent::ReasoningDelta { text: t.to_owned() });
                        }
                        if block
                            .get("signature")
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.is_empty())
                        {
                            self.opaque_thinking_blocks.push(block.clone());
                        }
                    }
                    Some("redacted_thinking") => {
                        self.opaque_thinking_blocks.push(block.clone());
                    }
                    Some("tool_use") => {
                        let id = block
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let name = block
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        let input = block.get("input").cloned().unwrap_or_else(|| json!({}));
                        if !id.is_empty()
                            && !name.is_empty()
                            && self.emitted_call_ids.insert(id.clone())
                        {
                            out.push(ProviderEvent::ToolCall {
                                id,
                                name,
                                arguments: input,
                            });
                            self.saw_tool_call = true;
                        }
                    }
                    _ => {}
                }
            }
        }

        self.finalize_stream(out);
    }

    /// Finalize on clean SSE EOF; emits `Done` if `stop_reason` was observed, else `stream_truncated`.
    pub fn finish(&mut self, out: &mut Vec<ProviderEvent>) {
        if self.terminated {
            return;
        }
        if self.stop_reason.is_some() {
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
        let remaining_thinking = core::mem::take(&mut self.pending_thinking);
        for (_, thinking) in remaining_thinking {
            if !thinking.signature.is_empty() {
                self.opaque_thinking_blocks.push(json!({
                    "type": "thinking",
                    "thinking": thinking.thinking,
                    "signature": thinking.signature
                }));
            }
        }

        let remaining_tools = core::mem::take(&mut self.pending_tools);
        for (idx, tc) in remaining_tools {
            emit_pending_tool(idx, tc, self, out);
        }

        if self.usage.saw_any {
            out.push(self.usage.to_inclusive_event());
        }

        if !self.opaque_thinking_blocks.is_empty() {
            let blocks = core::mem::take(&mut self.opaque_thinking_blocks);
            out.push(ProviderEvent::Opaque {
                data: json!({
                    OPAQUE_NAMESPACE: {
                        "thinking_blocks": blocks
                    }
                }),
            });
        }

        let finish_reason = if self.saw_tool_call {
            "tool_calls".to_owned()
        } else {
            match self.stop_reason.as_deref() {
                Some("tool_use") => "tool_calls".to_owned(),
                Some("end_turn" | "stop_sequence") | None => "stop".to_owned(),
                Some("max_tokens") => "length".to_owned(),
                Some(other) => other.to_owned(),
            }
        };
        out.push(ProviderEvent::Done { finish_reason });
        self.terminated = true;
    }
}

fn emit_pending_tool(
    idx: usize,
    tc: PendingToolUse,
    state: &mut AnthropicStreamState,
    out: &mut Vec<ProviderEvent>,
) {
    if tc.name.is_empty() {
        return;
    }
    let id = if tc.id.is_empty() {
        format!("toolu_{idx}")
    } else {
        tc.id
    };
    if state.emitted_call_ids.insert(id.clone()) {
        let arguments = if !tc.arguments.trim().is_empty() {
            parse_tool_arguments(&tc.arguments)
        } else {
            tc.initial_input.unwrap_or_else(|| json!({}))
        };
        out.push(ProviderEvent::ToolCall {
            id,
            name: tc.name,
            arguments,
        });
        state.saw_tool_call = true;
    }
}

fn emit_anthropic_error(payload: &Value, out: &mut Vec<ProviderEvent>) {
    let err_obj = payload.get("error").unwrap_or(payload);
    let code = err_obj
        .get("type")
        .and_then(Value::as_str)
        .or_else(|| err_obj.get("code").and_then(Value::as_str))
        .unwrap_or("provider_error")
        .to_owned();
    let message = err_obj
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("upstream error event")
        .to_owned();
    let retryable = matches!(
        code.as_str(),
        "overloaded_error" | "rate_limit_error" | "api_error" | "timeout_error"
    );
    out.push(ProviderEvent::Error {
        code,
        message,
        retryable,
    });
}
