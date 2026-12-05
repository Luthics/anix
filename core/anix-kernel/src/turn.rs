//! Provider streaming event accumulator and canonical tool message formatting.

use alloc::collections::BTreeMap;
use alloc::{format, string::String, vec::Vec};

use anix_proto::ir::{IrMessage, MediaAttachment, ToolCall};
use anix_proto::provider::{ProviderEvent, TokenUsage};
use serde_json::Value;

/// Canonical provider events collected during one model inference call.
#[derive(Debug, Default, Clone)]
pub struct ProviderTurn {
    pub text: String,
    pub reasoning: String,
    pub tool_calls: Vec<ToolCall>,
    pub usage: Option<TokenUsage>,
    pub provider_opaque: Option<Value>,
    pub finish_reason: Option<String>,
    pub last_error: Option<(String, String, bool)>,
}

impl ProviderTurn {
    /// Apply one [`ProviderEvent`] and return `true` when it terminates the model call.
    pub fn ingest(&mut self, event: ProviderEvent) -> bool {
        match event {
            ProviderEvent::TextDelta { text } => self.text.push_str(&text),
            ProviderEvent::ReasoningDelta { text } => self.reasoning.push_str(&text),
            ProviderEvent::ToolCall {
                id,
                name,
                arguments,
            } => {
                if !id.is_empty() && !self.tool_calls.iter().any(|call| call.id == id) {
                    self.tool_calls.push(ToolCall {
                        id,
                        name,
                        arguments,
                    });
                }
            }
            ProviderEvent::Usage {
                input_tokens,
                output_tokens,
                cached_tokens,
                cache_write_tokens,
                reasoning_tokens,
                cost,
            } => {
                self.usage = Some(TokenUsage {
                    input_tokens,
                    output_tokens,
                    cached_tokens,
                    cache_write_tokens,
                    reasoning_tokens,
                    cost,
                });
            }
            ProviderEvent::Opaque { data } => self.provider_opaque = Some(data),
            ProviderEvent::Heartbeat => {}
            ProviderEvent::Error {
                code,
                message,
                retryable,
            } => {
                self.last_error = Some((code, message, retryable));
                return true;
            }
            ProviderEvent::Done { finish_reason } => {
                self.finish_reason = Some(finish_reason);
                return true;
            }
        }
        false
    }

    pub fn has_output(&self) -> bool {
        !self.text.is_empty() || !self.tool_calls.is_empty()
    }

    pub fn into_result(self) -> ProviderTurnResult {
        ProviderTurnResult {
            text: self.text,
            reasoning: self.reasoning,
            tool_calls: self.tool_calls,
            usage: self.usage,
            provider_opaque: self.provider_opaque,
            finish_reason: self.finish_reason.unwrap_or_else(|| "stop".into()),
        }
    }
}

/// Aggregated result of a completed Provider inference turn.
#[derive(Debug, Clone)]
pub struct ProviderTurnResult {
    pub text: String,
    pub reasoning: String,
    pub tool_calls: Vec<ToolCall>,
    pub usage: Option<TokenUsage>,
    pub provider_opaque: Option<Value>,
    pub finish_reason: String,
}

impl ProviderTurnResult {
    pub fn assistant_message(&self, turn_id: u64) -> IrMessage {
        IrMessage::Assistant {
            turn_id,
            text: (!self.text.is_empty() || self.tool_calls.is_empty()).then(|| self.text.clone()),
            reasoning: (!self.reasoning.is_empty()).then(|| self.reasoning.clone()),
            tool_calls: self.tool_calls.clone(),
            provider_opaque: self.provider_opaque.clone(),
            extra: BTreeMap::new(),
        }
    }
}

/// Format a completed tool execution into its canonical [`IrMessage::Tool`].
pub fn format_tool_message(
    turn_id: u64,
    tool_call_id: &str,
    exit_code: i32,
    is_error: bool,
    output: &str,
    media: Vec<MediaAttachment>,
) -> IrMessage {
    IrMessage::Tool {
        turn_id,
        tool_call_id: tool_call_id.into(),
        is_error,
        text: format!("[t{turn_id}] exit={exit_code}\n{output}"),
        media,
        extra: BTreeMap::new(),
    }
}
