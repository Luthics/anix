//! Public Sans-I/O protocol types for [`crate::AgentKernel`]: configuration, phases,
//! failure taxonomy, inbound [`KernelEvent`]s, and outbound [`KernelEffect`]s.

use alloc::{string::String, vec::Vec};

use anix_proto::ctl::{CtlFrame, PlanStep, SubagentStatus};
use anix_proto::exit_code::ExitCode;
use anix_proto::ir::{IrMessage, MediaAttachment, ToolCall};
use anix_proto::maildir::MaildirEnvelope;
use anix_proto::provider::{ProviderEvent, TokenUsage};
use anix_proto::wal::WalEvent;
use serde::{Deserialize, Serialize};

use crate::mailbox::HoldReleaseReason;
use crate::session::EntryMeta;

/// Configuration parameters governing the kernel loop and budgets.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KernelConfig {
    #[serde(default = "default_max_turns")]
    pub max_turns: u32,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub compact_threshold: Option<u64>,
    #[serde(default)]
    pub idle_timeout_ms: Option<u64>,
    /// When `true`, tool calls whose name is absent from `session.header.tools` are rejected
    /// directly by the kernel with `exit_code = 2` without dispatching `InvokeTool`.
    #[serde(default = "default_true")]
    pub validate_tool_names: bool,
}

const fn default_max_turns() -> u32 {
    32
}

const fn default_true() -> bool {
    true
}

impl Default for KernelConfig {
    fn default() -> Self {
        Self {
            max_turns: 32,
            max_tokens: None,
            compact_threshold: None,
            idle_timeout_ms: None,
            validate_tool_names: true,
        }
    }
}

/// Kind of streaming delta emitted by the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeltaKind {
    Text,
    Reasoning,
}

/// Reason a full compaction checkpoint was requested.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactReason {
    Requested,
    AutoThreshold,
}

impl CompactReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Requested => "compact-request",
            Self::AutoThreshold => "auto-threshold",
        }
    }
}

/// Structured cycle failure reasons.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "detail", rename_all = "snake_case")]
pub enum KernelFailure {
    MaxTurns,
    MaxTokens {
        estimated: u64,
        limit: u32,
    },
    InvalidRequest(String),
    Provider {
        code: String,
        message: String,
        retryable: bool,
    },
    EmptyProviderResponse,
    GateBlocked(String),
    Cancelled,
    HostError(String),
}

impl KernelFailure {
    pub fn exit_code(&self) -> ExitCode {
        match self {
            Self::MaxTurns | Self::MaxTokens { .. } => ExitCode::TimeoutOrBudget,
            Self::GateBlocked(_) => ExitCode::TempFail,
            Self::Cancelled => ExitCode::SigInt,
            Self::InvalidRequest(_)
            | Self::Provider { .. }
            | Self::EmptyProviderResponse
            | Self::HostError(_) => ExitCode::RuntimeError,
        }
    }
}

impl core::fmt::Display for KernelFailure {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::MaxTurns => f.write_str("maximum turns exhausted"),
            Self::MaxTokens { estimated, limit } => {
                write!(f, "context tokens ({estimated}) exceed limit ({limit})")
            }
            Self::InvalidRequest(reason) => write!(f, "IR: {reason}"),
            Self::Provider { code, message, .. } => write!(f, "Provider {code}: {message}"),
            Self::EmptyProviderResponse => {
                f.write_str("Provider returned neither text nor tool calls")
            }
            Self::GateBlocked(reason) | Self::HostError(reason) => f.write_str(reason),
            Self::Cancelled => f.write_str("cancelled"),
        }
    }
}

/// Current execution phase of [`crate::AgentKernel`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum KernelPhase {
    Idle,
    WaitingCompact,
    Inferring {
        turn: u32,
    },
    ExecutingTools {
        assistant_turn: u64,
        active_call_id: String,
        remaining: usize,
    },
    WaitingFoldSummary {
        from_turn: u64,
        to_turn: u64,
    },
}

/// Events fed into [`crate::AgentKernel::step`] by the host adapter.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum KernelEvent {
    /// Submit a direct user prompt (one-shot, interactive turn, or browser send).
    SubmitPrompt {
        text: String,
        #[serde(default)]
        media: Vec<MediaAttachment>,
        #[serde(default)]
        ts: String,
    },
    /// Deliver an inbound message envelope from any transport (Maildir, Serial, WebSocket, etc.).
    ReceiveEnvelope {
        envelope: MaildirEnvelope,
        #[serde(default)]
        ts: String,
    },
    /// Feed one streaming [`ProviderEvent`] frame during `Inferring`.
    ProviderFrame {
        event: ProviderEvent,
        #[serde(default)]
        ts: String,
    },
    /// Report a transport-level Provider failure (e.g., network/timeout/process exit).
    ProviderTransportError {
        code: String,
        message: String,
        #[serde(default)]
        retryable: bool,
        #[serde(default)]
        usage: Option<TokenUsage>,
    },
    /// Report completion of the currently dispatched [`KernelEffect::InvokeTool`].
    ToolFinished {
        call_id: String,
        exit_code: i32,
        #[serde(default)]
        is_error: bool,
        output: String,
        #[serde(default)]
        media: Vec<MediaAttachment>,
        #[serde(default)]
        ctl_frames: Vec<CtlFrame>,
        #[serde(default)]
        ts: String,
    },
    /// Provide the summary produced for [`KernelEffect::NeedFoldSummary`].
    FoldSummaryReady {
        summary: String,
        #[serde(default)]
        usage: Option<TokenUsage>,
        #[serde(default)]
        ts: String,
    },
    /// Report that auto-fold summarization failed; the kernel continues without folding.
    FoldSummaryFailed {
        error: String,
        #[serde(default)]
        usage: Option<TokenUsage>,
        #[serde(default)]
        ts: String,
    },
    /// Provide the completed checkpoint entries for [`KernelEffect::NeedCompact`].
    CompactCompleted {
        new_entries: Vec<(IrMessage, EntryMeta)>,
        checkpoint_turn_id: u64,
        next_turn_id: u64,
        #[serde(default)]
        head_id: Option<u64>,
        next_node_id: u64,
        #[serde(default)]
        compact_usage: Option<TokenUsage>,
        cumulative_usage: TokenUsage,
        #[serde(default)]
        ts: String,
    },
    /// Report that full compaction failed.
    CompactFailed { failure: KernelFailure },
    /// Request compaction before the next inference turn (e.g., `SIGUSR1`).
    RequestCompact,
    /// Abort the active cycle (e.g., `SIGINT` / `SIGTERM` / user stop).
    Cancel,
    /// Notify the kernel that host clock reached `now_ms` (checks hold expirations & idle exit).
    Tick {
        #[serde(default)]
        ts: String,
    },
}

/// Semantic side-effects returned by [`crate::AgentKernel::step`] for the host to execute.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum KernelEffect {
    /// Persist a single WAL record (JSONL file, Flash, IndexedDB, UART export, etc.).
    PersistWal(WalEvent),
    /// Begin model inference using [`crate::AgentKernel::request_view`] (zero clone).
    StartInference { turn: u32 },
    /// Stream a single model text/reasoning delta to the host UI or trace sink.
    EmitDelta { kind: DeltaKind, text: String },
    /// Execute a validated tool call and return [`KernelEvent::ToolFinished`].
    InvokeTool { assistant_turn: u64, call: ToolCall },
    /// Request host-driven full compaction before the next turn.
    NeedCompact { reason: CompactReason },
    /// Request host-driven summarization for `aclr -t` tail folding over `from_turn..=to_turn`.
    NeedFoldSummary { from_turn: u64, to_turn: u64 },
    /// Acknowledge committed inbound envelope IDs on the mailbox transport.
    AckEnvelopes { message_ids: Vec<String> },
    /// Deliver a correlated reply back to an envelope's `reply_to` endpoint.
    SendReply {
        reply_to: String,
        in_reply_to: String,
        body: String,
        exit_code: i32,
    },
    /// Inform observability/trace layer that a hold lease started.
    HoldStarted {
        id: String,
        deadline_sec: u64,
        label: Option<String>,
    },
    /// Inform observability/trace layer that a hold lease was released.
    HoldReleased {
        id: String,
        label: Option<String>,
        reason: HoldReleaseReason,
    },
    /// Inform observability/trace layer that a hold lease expired.
    HoldExpired { id: String, label: Option<String> },
    /// Inform observability/trace layer of a committed tail fold.
    FoldCommitted {
        from_turn: u64,
        to_turn: u64,
        summary: String,
        node_id: Option<u64>,
        parent_id: Option<u64>,
        fold_usage: Option<TokenUsage>,
    },
    /// Ephemeral live checklist broadcast (`CtlFrame::Plan`, never persisted to WAL).
    PlanUpdated { steps: Vec<PlanStep> },
    /// Ephemeral live sub-agent lifecycle event (`CtlFrame::Subagent`).
    SubagentUpdated {
        id: String,
        status: SubagentStatus,
        pid: Option<u32>,
        agent: Option<String>,
        model: Option<String>,
        task: Option<String>,
        is_async: bool,
        exit_code: Option<i32>,
    },
    /// Non-fatal runtime warning.
    Warning(String),
    /// Current inference cycle finished cleanly with final reply text.
    CycleCompleted { turns: u32, reply: String },
    /// Current inference cycle aborted or failed (unclosed tail already rolled back).
    CycleFailed { reason: KernelFailure, turns: u32 },
    /// Idle timeout elapsed with no pending messages and no active holds.
    IdleTimeout,
}
