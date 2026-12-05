//! Append-Only Tree WAL JSONL schema for `-c <file>` / `--leaf <id>` / `anix fork` (Section 5.2).

use alloc::{string::String, vec::Vec};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ir::{IrMessage, MediaAttachment, OutputMode, StderrMode, ToolCall};
use crate::provider::TokenUsage;

/// Contract-level configuration recorded in `session_init`, `branch_base`, `checkpoint`, and
/// `runtime_update`. Intentionally ignores legacy unknown fields (e.g. pre-v0.4 `approval`/`vision`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WalConfigSnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr: Option<StderrMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<OutputMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
}

/// Message role stored in WAL `"type": "message"` entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WalRole {
    System,
    User,
    Assistant,
    Tool,
}

/// Single line in an Append-Only Tree WAL JSONL context file (v0.4.0).
///
/// Tree node fields (`id`, `parent_id`, `pruned_usage`, `message_ids`) are optional on
/// deserialization so legacy pre-v0.3 linear WAL files remain readable and resumable in place.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WalEvent {
    SessionInit {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<u64>,
        ir_version: u32,
        ts: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        config: WalConfigSnapshot,
    },
    /// Cross-file read-only branch root created by `anix fork <src> --leaf <id> -o <dst>` (v0.4.0).
    BranchBase {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<u64>,
        ir_version: u32,
        /// Parent WAL reference formatted as `<abs_path>#<leaf_id>`.
        base: String,
        ts: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        config: WalConfigSnapshot,
    },
    Message {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_id: Option<u64>,
        turn_id: u64,
        role: WalRole,
        ts: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tool_calls: Vec<ToolCall>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_call_id: Option<String>,
        #[serde(default, skip_serializing_if = "is_false")]
        is_error: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        media: Vec<MediaAttachment>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_opaque: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<TokenUsage>,
        /// Maildir message IDs committed by this user turn (crash-recovery deduplication, v0.4.0).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        message_ids: Vec<String>,
    },
    RuntimeUpdate {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_id: Option<u64>,
        turn_id: u64,
        ts: String,
        content: String,
        config: WalConfigSnapshot,
    },
    Fold {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_id: Option<u64>,
        ts: String,
        from_turn: u64,
        to_turn: u64,
        summary: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fold_usage: Option<TokenUsage>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pruned_usage: Option<TokenUsage>,
    },
    Checkpoint {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_id: Option<u64>,
        ir_version: u32,
        turn_id: u64,
        ts: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        config: WalConfigSnapshot,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        compact_usage: Option<TokenUsage>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cumulative_usage: Option<TokenUsage>,
    },
}

impl WalEvent {
    /// Return the monotonic tree node ID if present (tree WAL v0.3.0+).
    pub fn id(&self) -> Option<u64> {
        match self {
            Self::SessionInit { id, .. }
            | Self::BranchBase { id, .. }
            | Self::Message { id, .. }
            | Self::RuntimeUpdate { id, .. }
            | Self::Fold { id, .. }
            | Self::Checkpoint { id, .. } => *id,
        }
    }

    /// Return the parent tree node ID if present (`SessionInit` and `BranchBase` are file roots -> `None`).
    pub fn parent_id(&self) -> Option<u64> {
        match self {
            Self::SessionInit { .. } | Self::BranchBase { .. } => None,
            Self::Message { parent_id, .. }
            | Self::RuntimeUpdate { parent_id, .. }
            | Self::Fold { parent_id, .. }
            | Self::Checkpoint { parent_id, .. } => *parent_id,
        }
    }
}

/// Convert an [`IrMessage`] into its corresponding [`WalEvent::Message`].
pub fn ir_message_to_wal_event(
    id: Option<u64>,
    parent_id: Option<u64>,
    msg: &IrMessage,
    ts: String,
    usage: Option<TokenUsage>,
    message_ids: Vec<String>,
) -> WalEvent {
    match msg {
        IrMessage::System { turn_id, text, .. } => WalEvent::Message {
            id,
            parent_id,
            turn_id: *turn_id,
            role: WalRole::System,
            ts,
            text: Some(text.clone()),
            reasoning: None,
            tool_calls: Vec::new(),
            tool_call_id: None,
            is_error: false,
            media: Vec::new(),
            provider_opaque: None,
            usage: None,
            message_ids: Vec::new(),
        },
        IrMessage::User {
            turn_id,
            text,
            media,
            ..
        } => WalEvent::Message {
            id,
            parent_id,
            turn_id: *turn_id,
            role: WalRole::User,
            ts,
            text: Some(text.clone()),
            reasoning: None,
            tool_calls: Vec::new(),
            tool_call_id: None,
            is_error: false,
            media: media.clone(),
            provider_opaque: None,
            usage: None,
            message_ids,
        },
        IrMessage::Assistant {
            turn_id,
            text,
            reasoning,
            tool_calls,
            provider_opaque,
            ..
        } => WalEvent::Message {
            id,
            parent_id,
            turn_id: *turn_id,
            role: WalRole::Assistant,
            ts,
            text: text.clone(),
            reasoning: reasoning.clone(),
            tool_calls: tool_calls.clone(),
            tool_call_id: None,
            is_error: false,
            media: Vec::new(),
            provider_opaque: provider_opaque.clone(),
            usage,
            message_ids: Vec::new(),
        },
        IrMessage::Tool {
            turn_id,
            tool_call_id,
            is_error,
            text,
            media,
            ..
        } => WalEvent::Message {
            id,
            parent_id,
            turn_id: *turn_id,
            role: WalRole::Tool,
            ts,
            text: Some(text.clone()),
            reasoning: None,
            tool_calls: Vec::new(),
            tool_call_id: Some(tool_call_id.clone()),
            is_error: *is_error,
            media: media.clone(),
            provider_opaque: None,
            usage: None,
            message_ids: Vec::new(),
        },
    }
}

fn is_false(b: &bool) -> bool {
    !*b
}
