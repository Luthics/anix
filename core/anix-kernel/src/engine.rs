//! Pure `#![no_std]` Sans-I/O Agent Loop state machine (`AgentKernel`).
//!
//! All state transitions happen inside [`AgentKernel::step`], which consumes a
//! [`KernelEvent`] plus monotonic host time (`now_ms: u64`) and returns an ordered
//! `Vec<KernelEffect>`. No OS calls, no async runtime, no blocking I/O, no callback traits.

use alloc::collections::VecDeque;
use alloc::{format, string::String, vec::Vec};

use anix_proto::ctl::{CtlFrame, PlanStep, SubagentStatus};
use anix_proto::exit_code::ExitCode;
use anix_proto::ir::{ALLOWED_MEDIA_MIMES, IrError, IrMessage, MediaAttachment, ToolCall};
use anix_proto::maildir::MaildirEnvelope;
use anix_proto::provider::{ProviderEvent, ProviderRequestRef, TokenUsage};
use anix_proto::wal::WalEvent;
use serde::{Deserialize, Serialize};

use crate::mailbox::{ActiveHold, HoldReleaseReason, MailboxState, format_expired_holds_notice};
use crate::session::{
    EntryMeta, ProviderTurn, SessionState, align_fold_from_turn, format_tool_message,
};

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

/// Current execution phase of [`AgentKernel`].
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

#[derive(Debug)]
enum InternalPhase {
    Idle,
    WaitingCompact,
    Inferring {
        turn: u32,
        acc: ProviderTurn,
    },
    ExecutingTools {
        assistant_turn: u64,
        active: ToolCall,
        remaining: VecDeque<ToolCall>,
    },
    WaitingFoldSummary {
        tool_turn_id: u64,
        aligned_from: u64,
        remaining: VecDeque<ToolCall>,
    },
}

/// Events fed into [`AgentKernel::step`] by the host adapter.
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

/// Semantic side-effects returned by [`AgentKernel::step`] for the host to execute.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum KernelEffect {
    /// Persist a single WAL record (JSONL file, Flash, IndexedDB, UART export, etc.).
    PersistWal(WalEvent),
    /// Begin model inference using [`AgentKernel::request_view`] (zero clone).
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

/// Pure `#![no_std]` Sans-I/O Agent Loop & Communication Kernel.
#[derive(Debug)]
pub struct AgentKernel {
    pub config: KernelConfig,
    pub session: SessionState,
    pub mailbox: MailboxState,
    phase: InternalPhase,
    pending_compact: bool,
    cycle_turns: u32,
    total_turns: u32,
    cycle_reply_targets: Vec<(String, String)>,
    idle_since_ms: Option<u64>,
}

impl AgentKernel {
    /// Create a new [`AgentKernel`] wrapping an initialized [`SessionState`].
    pub fn new(config: KernelConfig, session: SessionState, now_ms: u64) -> Self {
        Self {
            config,
            session,
            mailbox: MailboxState::new(),
            phase: InternalPhase::Idle,
            pending_compact: false,
            cycle_turns: 0,
            total_turns: 0,
            cycle_reply_targets: Vec::new(),
            idle_since_ms: Some(now_ms),
        }
    }

    /// Inspect the current high-level phase.
    pub fn phase(&self) -> KernelPhase {
        match &self.phase {
            InternalPhase::Idle => KernelPhase::Idle,
            InternalPhase::WaitingCompact => KernelPhase::WaitingCompact,
            InternalPhase::Inferring { turn, .. } => KernelPhase::Inferring { turn: *turn },
            InternalPhase::ExecutingTools {
                assistant_turn,
                active,
                remaining,
            } => KernelPhase::ExecutingTools {
                assistant_turn: *assistant_turn,
                active_call_id: active.id.clone(),
                remaining: remaining.len(),
            },
            InternalPhase::WaitingFoldSummary {
                aligned_from,
                tool_turn_id,
                ..
            } => KernelPhase::WaitingFoldSummary {
                from_turn: *aligned_from,
                to_turn: *tool_turn_id,
            },
        }
    }

    pub fn is_idle(&self) -> bool {
        matches!(self.phase, InternalPhase::Idle)
    }

    pub fn total_turns(&self) -> u32 {
        self.total_turns
    }

    pub fn cycle_turns(&self) -> u32 {
        self.cycle_turns
    }

    /// Borrow a zero-copy [`ProviderRequestRef`] for the active inference request.
    pub fn request_view<'a>(
        &'a self,
        request_id: Option<&'a str>,
        model: Option<&'a str>,
        timeout_sec: Option<u64>,
    ) -> ProviderRequestRef<'a> {
        self.session.request_ref(request_id, model, timeout_sec)
    }

    /// Return the earliest monotonic millisecond deadline at which the host should invoke
    /// [`KernelEvent::Tick`]. Returns `None` if no timer is active.
    pub fn next_deadline_ms(&self) -> Option<u64> {
        let hold_deadline = self.mailbox.earliest_hold_deadline_ms();
        let idle_deadline = if self.is_idle() && !self.mailbox.has_active_holds() {
            self.config.idle_timeout_ms.and_then(|timeout| {
                self.idle_since_ms
                    .map(|since| since.saturating_add(timeout))
            })
        } else {
            None
        };
        match (hold_deadline, idle_deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    /// Process one [`KernelEvent`] at monotonic timestamp `now_ms` and emit resulting effects.
    pub fn step(&mut self, event: KernelEvent, now_ms: u64) -> Vec<KernelEffect> {
        let mut effects = Vec::new();
        match event {
            KernelEvent::RequestCompact => {
                self.pending_compact = true;
            }
            KernelEvent::Cancel => {
                if !self.is_idle() {
                    self.fail_cycle(KernelFailure::Cancelled, now_ms, &mut effects);
                }
            }
            KernelEvent::SubmitPrompt { text, media, ts } => {
                if !self.is_idle() {
                    effects.push(KernelEffect::Warning(
                        "prompt submitted while cycle active; queued as inbox envelope".into(),
                    ));
                    let env = MaildirEnvelope {
                        headers: anix_proto::maildir::MaildirHeaders {
                            media,
                            ..Default::default()
                        },
                        body: text,
                    };
                    self.handle_envelope(env, &ts, now_ms, &mut effects);
                } else {
                    self.begin_cycle(now_ms);
                    let wal = self.session.push_user_message(text, media, Vec::new(), &ts);
                    effects.push(KernelEffect::PersistWal(wal));
                    self.start_next_turn(&ts, now_ms, &mut effects);
                }
            }
            KernelEvent::ReceiveEnvelope { envelope, ts } => {
                self.handle_envelope(envelope, &ts, now_ms, &mut effects);
            }
            KernelEvent::Tick { ts } => {
                self.handle_tick(&ts, now_ms, &mut effects);
            }
            KernelEvent::ProviderFrame { event, ts } => {
                self.handle_provider_frame(event, &ts, now_ms, &mut effects);
            }
            KernelEvent::ProviderTransportError {
                code,
                message,
                retryable,
                usage,
            } => {
                if let Some(u) = usage {
                    self.session.run_usage.add_assign(&u);
                    self.session.session_usage.add_assign(&u);
                }
                if !self.is_idle() {
                    self.fail_cycle(
                        KernelFailure::Provider {
                            code,
                            message,
                            retryable,
                        },
                        now_ms,
                        &mut effects,
                    );
                }
            }
            KernelEvent::ToolFinished {
                call_id,
                exit_code,
                is_error,
                output,
                media,
                ctl_frames,
                ts,
            } => {
                self.handle_tool_finished(
                    call_id,
                    exit_code,
                    is_error,
                    output,
                    media,
                    ctl_frames,
                    &ts,
                    now_ms,
                    &mut effects,
                );
            }
            KernelEvent::FoldSummaryReady { summary, usage, ts } => {
                self.handle_fold_summary_ready(summary, usage, &ts, now_ms, &mut effects);
            }
            KernelEvent::FoldSummaryFailed { error, usage, ts } => {
                self.handle_fold_summary_failed(error, usage, &ts, now_ms, &mut effects);
            }
            KernelEvent::CompactCompleted {
                new_entries,
                checkpoint_turn_id,
                next_turn_id,
                head_id,
                next_node_id,
                compact_usage,
                cumulative_usage,
                ts,
            } => {
                if matches!(self.phase, InternalPhase::WaitingCompact) {
                    self.session.apply_compaction(
                        new_entries,
                        checkpoint_turn_id,
                        next_turn_id,
                        head_id,
                        next_node_id,
                        compact_usage,
                        cumulative_usage,
                    );
                    self.pending_compact = false;
                    self.dispatch_inference_after_compact(&ts, now_ms, &mut effects);
                }
            }
            KernelEvent::CompactFailed { failure } => {
                if matches!(self.phase, InternalPhase::WaitingCompact) {
                    self.fail_cycle(failure, now_ms, &mut effects);
                }
            }
        }
        effects
    }

    fn begin_cycle(&mut self, _now_ms: u64) {
        self.cycle_turns = 0;
        self.cycle_reply_targets.clear();
        self.idle_since_ms = None;
    }

    fn handle_envelope(
        &mut self,
        envelope: MaildirEnvelope,
        ts: &str,
        now_ms: u64,
        effects: &mut Vec<KernelEffect>,
    ) {
        let outcome = self
            .mailbox
            .enqueue(envelope, &self.session.committed_message_ids);
        if outcome.duplicate {
            return;
        }
        if let Some(released) = outcome.released_hold {
            effects.push(KernelEffect::HoldReleased {
                id: released.id,
                label: released.label,
                reason: released.reason,
            });
        }
        if outcome.compact_requested {
            self.pending_compact = true;
        }
        if self.is_idle() {
            self.drain_mailbox_and_start_cycle(ts, now_ms, effects);
        }
    }

    fn handle_tick(&mut self, ts: &str, now_ms: u64, effects: &mut Vec<KernelEffect>) {
        let expired: Vec<ActiveHold> = self.mailbox.expire_holds(now_ms);
        if !expired.is_empty() {
            for h in &expired {
                effects.push(KernelEffect::HoldExpired {
                    id: h.id.clone(),
                    label: h.label.clone(),
                });
            }
            let notice = format_expired_holds_notice(&expired);
            if self.is_idle() {
                self.begin_cycle(now_ms);
                let wal = self
                    .session
                    .push_user_message(notice, Vec::new(), Vec::new(), ts);
                effects.push(KernelEffect::PersistWal(wal));
                self.start_next_turn(ts, now_ms, effects);
            } else {
                let env = MaildirEnvelope {
                    headers: anix_proto::maildir::MaildirHeaders::default(),
                    body: notice,
                };
                self.mailbox
                    .enqueue(env, &self.session.committed_message_ids);
            }
            return;
        }

        if self.is_idle() && self.mailbox.has_pending() {
            self.drain_mailbox_and_start_cycle(ts, now_ms, effects);
            return;
        }

        if self.is_idle()
            && !self.mailbox.has_active_holds()
            && let Some(timeout_ms) = self.config.idle_timeout_ms
            && let Some(since) = self.idle_since_ms
            && now_ms.saturating_sub(since) >= timeout_ms
        {
            effects.push(KernelEffect::IdleTimeout);
        }
    }

    fn drain_mailbox_and_start_cycle(
        &mut self,
        ts: &str,
        now_ms: u64,
        effects: &mut Vec<KernelEffect>,
    ) {
        let Some(batch) = self.mailbox.drain_batch() else {
            return;
        };
        if batch.compact_requested {
            self.pending_compact = true;
        }
        let has_content = !batch.combined_body.is_empty() || !batch.media.is_empty();
        if !has_content {
            if !batch.message_ids.is_empty() {
                effects.push(KernelEffect::AckEnvelopes {
                    message_ids: batch.message_ids,
                });
            }
            for (reply_to, in_reply_to) in batch.reply_targets {
                effects.push(KernelEffect::SendReply {
                    reply_to,
                    in_reply_to,
                    body: String::new(),
                    exit_code: ExitCode::Success.as_i32(),
                });
            }
            if self.pending_compact {
                self.begin_cycle(now_ms);
                self.phase = InternalPhase::WaitingCompact;
                effects.push(KernelEffect::NeedCompact {
                    reason: CompactReason::Requested,
                });
            }
            return;
        }

        self.begin_cycle(now_ms);
        self.cycle_reply_targets.extend(batch.reply_targets);
        let ack_ids = batch.message_ids.clone();
        let wal =
            self.session
                .push_user_message(batch.combined_body, batch.media, batch.message_ids, ts);
        effects.push(KernelEffect::PersistWal(wal));
        if !ack_ids.is_empty() {
            effects.push(KernelEffect::AckEnvelopes {
                message_ids: ack_ids,
            });
        }
        self.start_next_turn(ts, now_ms, effects);
    }

    fn drain_mid_cycle_steering(&mut self, ts: &str, effects: &mut Vec<KernelEffect>) {
        let Some(batch) = self.mailbox.drain_batch() else {
            return;
        };
        if batch.compact_requested {
            self.pending_compact = true;
        }
        self.cycle_reply_targets.extend(batch.reply_targets);
        let ack_ids = batch.message_ids.clone();
        if !batch.combined_body.is_empty() || !batch.media.is_empty() {
            let wal = self.session.push_user_message(
                batch.combined_body,
                batch.media,
                batch.message_ids,
                ts,
            );
            effects.push(KernelEffect::PersistWal(wal));
        }
        if !ack_ids.is_empty() {
            effects.push(KernelEffect::AckEnvelopes {
                message_ids: ack_ids,
            });
        }
    }

    fn start_next_turn(&mut self, ts: &str, now_ms: u64, effects: &mut Vec<KernelEffect>) {
        if self.cycle_turns >= self.config.max_turns {
            self.fail_cycle(KernelFailure::MaxTurns, now_ms, effects);
            return;
        }

        let est_tokens = self.session.current_context_tokens();
        let threshold_hit = self
            .config
            .compact_threshold
            .is_some_and(|th| est_tokens >= th);

        if self.pending_compact || threshold_hit {
            let reason = if self.pending_compact {
                CompactReason::Requested
            } else {
                CompactReason::AutoThreshold
            };
            self.pending_compact = false;
            self.phase = InternalPhase::WaitingCompact;
            effects.push(KernelEffect::NeedCompact { reason });
            return;
        }

        self.dispatch_inference_after_compact(ts, now_ms, effects);
    }

    fn dispatch_inference_after_compact(
        &mut self,
        _ts: &str,
        now_ms: u64,
        effects: &mut Vec<KernelEffect>,
    ) {
        if let Some(limit) = self.config.max_tokens {
            let estimated = self.session.current_context_tokens();
            if estimated > u64::from(limit) {
                self.fail_cycle(
                    KernelFailure::MaxTokens { estimated, limit },
                    now_ms,
                    effects,
                );
                return;
            }
        }

        if let Err(err) = self.session.validate_invariants() {
            self.fail_cycle(
                KernelFailure::InvalidRequest(ir_error_string(&err)),
                now_ms,
                effects,
            );
            return;
        }

        self.cycle_turns = self.cycle_turns.saturating_add(1);
        self.total_turns = self.total_turns.saturating_add(1);
        let turn = self.cycle_turns;
        self.phase = InternalPhase::Inferring {
            turn,
            acc: ProviderTurn::default(),
        };
        effects.push(KernelEffect::StartInference { turn });
    }

    fn handle_provider_frame(
        &mut self,
        event: ProviderEvent,
        ts: &str,
        now_ms: u64,
        effects: &mut Vec<KernelEffect>,
    ) {
        if !matches!(self.phase, InternalPhase::Inferring { .. }) {
            return;
        }

        match &event {
            ProviderEvent::TextDelta { text } => {
                effects.push(KernelEffect::EmitDelta {
                    kind: DeltaKind::Text,
                    text: text.clone(),
                });
            }
            ProviderEvent::ReasoningDelta { text } => {
                effects.push(KernelEffect::EmitDelta {
                    kind: DeltaKind::Reasoning,
                    text: text.clone(),
                });
            }
            _ => {}
        }

        let finished = match &mut self.phase {
            InternalPhase::Inferring { acc, .. } => acc.ingest(event),
            _ => false,
        };
        if !finished {
            return;
        }

        let InternalPhase::Inferring { acc, .. } =
            core::mem::replace(&mut self.phase, InternalPhase::Idle)
        else {
            return;
        };

        if let Some((code, message, retryable)) = acc.last_error {
            if let Some(u) = acc.usage {
                self.session.run_usage.add_assign(&u);
                self.session.session_usage.add_assign(&u);
            }
            self.fail_cycle(
                KernelFailure::Provider {
                    code,
                    message,
                    retryable,
                },
                now_ms,
                effects,
            );
            return;
        }

        if !acc.has_output() {
            if let Some(u) = acc.usage {
                self.session.run_usage.add_assign(&u);
                self.session.session_usage.add_assign(&u);
            }
            self.fail_cycle(KernelFailure::EmptyProviderResponse, now_ms, effects);
            return;
        }

        let result = acc.into_result();
        let assistant_turn = self.session.alloc_turn_id();
        let msg = result.assistant_message(assistant_turn);
        let wal = self.session.push_message(msg, result.usage, Vec::new(), ts);
        effects.push(KernelEffect::PersistWal(wal));

        if result.tool_calls.is_empty() {
            self.complete_cycle(result.text, now_ms, effects);
            return;
        }

        let remaining: VecDeque<ToolCall> = result.tool_calls.into_iter().collect();
        self.dispatch_next_tool(assistant_turn, remaining, ts, now_ms, effects);
    }

    fn dispatch_next_tool(
        &mut self,
        assistant_turn: u64,
        mut remaining: VecDeque<ToolCall>,
        ts: &str,
        now_ms: u64,
        effects: &mut Vec<KernelEffect>,
    ) {
        while let Some(call) = remaining.pop_front() {
            if self.config.validate_tool_names
                && !self
                    .session
                    .header
                    .tools
                    .iter()
                    .any(|t| t.name == call.name)
            {
                let turn_id = self.session.alloc_turn_id();
                let err_msg = format!("Error: unknown tool `{}`", call.name);
                let tool_msg =
                    format_tool_message(turn_id, &call.id, 2, true, &err_msg, Vec::new());
                let wal = self.session.push_message(tool_msg, None, Vec::new(), ts);
                effects.push(KernelEffect::PersistWal(wal));
                continue;
            }

            effects.push(KernelEffect::InvokeTool {
                assistant_turn,
                call: call.clone(),
            });
            self.phase = InternalPhase::ExecutingTools {
                assistant_turn,
                active: call,
                remaining,
            };
            return;
        }

        // All paired tool calls in this turn are closed; apply turn-boundary steering now.
        self.drain_mid_cycle_steering(ts, effects);
        self.start_next_turn(ts, now_ms, effects);
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_tool_finished(
        &mut self,
        call_id: String,
        exit_code: i32,
        mut is_error: bool,
        mut output: String,
        mut media: Vec<MediaAttachment>,
        ctl_frames: Vec<CtlFrame>,
        ts: &str,
        now_ms: u64,
        effects: &mut Vec<KernelEffect>,
    ) {
        let InternalPhase::ExecutingTools {
            assistant_turn,
            active,
            remaining,
        } = core::mem::replace(&mut self.phase, InternalPhase::Idle)
        else {
            return;
        };

        if active.id != call_id {
            effects.push(KernelEffect::Warning(format!(
                "ignored mismatched tool result `{call_id}` (expected `{}`)",
                active.id
            )));
            self.phase = InternalPhase::ExecutingTools {
                assistant_turn,
                active,
                remaining,
            };
            return;
        }

        let tool_turn_id = self.session.alloc_turn_id();
        let mut fold_request: Option<(u64, Option<String>)> = None;

        for frame in ctl_frames {
            match frame {
                CtlFrame::Media { mime, path, .. } => {
                    if ALLOWED_MEDIA_MIMES.contains(&mime.as_str()) {
                        media.push(MediaAttachment { mime, path });
                    } else {
                        effects.push(KernelEffect::Warning(format!(
                            "ignored media attachment with unsupported MIME `{mime}`"
                        )));
                    }
                }
                CtlFrame::Compact => {
                    self.pending_compact = true;
                }
                CtlFrame::Fold { from_turn, summary } => {
                    if from_turn <= self.session.last_checkpoint_turn || from_turn > tool_turn_id {
                        let f_err = format!(
                            "Error: invalid aclr -t turn_id {from_turn} (must satisfy {} < N <= {})",
                            self.session.last_checkpoint_turn, tool_turn_id
                        );
                        if !output.is_empty() && !output.ends_with('\n') {
                            output.push('\n');
                        }
                        output.push_str(&f_err);
                        is_error = true;
                    } else {
                        fold_request = Some((from_turn, summary));
                    }
                }
                CtlFrame::Hold {
                    id,
                    deadline_sec,
                    label,
                } => {
                    effects.push(KernelEffect::HoldStarted {
                        id: id.clone(),
                        deadline_sec,
                        label: label.clone(),
                    });
                    self.mailbox.register_hold(id, deadline_sec, label, now_ms);
                }
                CtlFrame::Release { id } => {
                    if let Some(released) = self
                        .mailbox
                        .release_hold(&id, HoldReleaseReason::CtlRelease)
                    {
                        effects.push(KernelEffect::HoldReleased {
                            id: released.id,
                            label: released.label,
                            reason: released.reason,
                        });
                    }
                }
                CtlFrame::Plan { steps } => {
                    effects.push(KernelEffect::PlanUpdated { steps });
                }
                CtlFrame::Subagent {
                    id,
                    status,
                    pid,
                    agent,
                    model,
                    task,
                    is_async,
                    exit_code,
                } => {
                    effects.push(KernelEffect::SubagentUpdated {
                        id,
                        status,
                        pid,
                        agent,
                        model,
                        task,
                        is_async,
                        exit_code,
                    });
                }
            }
        }

        let tool_msg =
            format_tool_message(tool_turn_id, &call_id, exit_code, is_error, &output, media);
        let wal = self.session.push_message(tool_msg, None, Vec::new(), ts);
        effects.push(KernelEffect::PersistWal(wal));

        if let Some((req_from, opt_summary)) = fold_request {
            let aligned_from =
                align_fold_from_turn(self.session.messages(), req_from).min(assistant_turn);
            match opt_summary {
                Some(explicit_summary) => {
                    self.apply_fold_and_continue(
                        aligned_from,
                        tool_turn_id,
                        explicit_summary,
                        None,
                        ts,
                        now_ms,
                        effects,
                    );
                    return;
                }
                None => {
                    self.phase = InternalPhase::WaitingFoldSummary {
                        tool_turn_id,
                        aligned_from,
                        remaining,
                    };
                    effects.push(KernelEffect::NeedFoldSummary {
                        from_turn: aligned_from,
                        to_turn: tool_turn_id,
                    });
                    return;
                }
            }
        }

        self.dispatch_next_tool(assistant_turn, remaining, ts, now_ms, effects);
    }

    fn handle_fold_summary_ready(
        &mut self,
        summary: String,
        usage: Option<TokenUsage>,
        ts: &str,
        now_ms: u64,
        effects: &mut Vec<KernelEffect>,
    ) {
        let InternalPhase::WaitingFoldSummary {
            tool_turn_id,
            aligned_from,
            ..
        } = core::mem::replace(&mut self.phase, InternalPhase::Idle)
        else {
            return;
        };
        self.apply_fold_and_continue(
            aligned_from,
            tool_turn_id,
            summary,
            usage,
            ts,
            now_ms,
            effects,
        );
    }

    fn handle_fold_summary_failed(
        &mut self,
        error: String,
        usage: Option<TokenUsage>,
        ts: &str,
        now_ms: u64,
        effects: &mut Vec<KernelEffect>,
    ) {
        let InternalPhase::WaitingFoldSummary { remaining, .. } =
            core::mem::replace(&mut self.phase, InternalPhase::Idle)
        else {
            return;
        };
        if let Some(u) = usage {
            self.session.run_usage.add_assign(&u);
            self.session.session_usage.add_assign(&u);
        }
        effects.push(KernelEffect::Warning(format!("auto-fold failed: {error}")));
        let assistant_turn = self
            .session
            .messages()
            .iter()
            .rev()
            .find_map(|m| match m {
                IrMessage::Assistant { turn_id, .. } => Some(*turn_id),
                _ => None,
            })
            .unwrap_or(0);
        self.dispatch_next_tool(assistant_turn, remaining, ts, now_ms, effects);
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_fold_and_continue(
        &mut self,
        aligned_from: u64,
        to_turn: u64,
        summary: String,
        usage: Option<TokenUsage>,
        ts: &str,
        now_ms: u64,
        effects: &mut Vec<KernelEffect>,
    ) {
        let commit = self
            .session
            .commit_fold(aligned_from, to_turn, summary.clone(), usage, ts);
        effects.push(KernelEffect::PersistWal(commit.wal_event));
        effects.push(KernelEffect::FoldCommitted {
            from_turn: commit.from_turn,
            to_turn: commit.to_turn,
            summary,
            node_id: commit.node_id,
            parent_id: commit.parent_id,
            fold_usage: commit.fold_usage,
        });
        // A committed fold shortens the current tool batch cleanly; drain any steering and re-infer.
        self.drain_mid_cycle_steering(ts, effects);
        self.start_next_turn(ts, now_ms, effects);
    }

    fn complete_cycle(&mut self, reply: String, now_ms: u64, effects: &mut Vec<KernelEffect>) {
        self.phase = InternalPhase::Idle;
        self.idle_since_ms = Some(now_ms);
        let turns = self.cycle_turns;
        let reply_targets = core::mem::take(&mut self.cycle_reply_targets);
        for (reply_to, in_reply_to) in reply_targets {
            effects.push(KernelEffect::SendReply {
                reply_to,
                in_reply_to,
                body: reply.clone(),
                exit_code: ExitCode::Success.as_i32(),
            });
        }
        effects.push(KernelEffect::CycleCompleted { turns, reply });
    }

    fn fail_cycle(&mut self, reason: KernelFailure, now_ms: u64, effects: &mut Vec<KernelEffect>) {
        self.phase = InternalPhase::Idle;
        self.idle_since_ms = Some(now_ms);
        self.session.rollback_unclosed_tail();
        let turns = self.cycle_turns;
        let code = reason.exit_code().as_i32();
        let reply_targets = core::mem::take(&mut self.cycle_reply_targets);
        for (reply_to, in_reply_to) in reply_targets {
            effects.push(KernelEffect::SendReply {
                reply_to,
                in_reply_to,
                body: String::new(),
                exit_code: code,
            });
        }
        effects.push(KernelEffect::CycleFailed { reason, turns });
    }
}

fn ir_error_string(err: &IrError) -> String {
    format!("{err}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{collections::BTreeMap, vec};
    use anix_proto::IR_VERSION;
    use anix_proto::ir::{HeaderTag, IrHeader, IrMeta, OutputMode, StderrMode, ToolDef};
    use anix_proto::maildir::MaildirHeaders;
    use anix_proto::wal::WalConfigSnapshot;
    use serde_json::json;

    fn test_header(tools: Vec<ToolDef>) -> IrHeader {
        IrHeader {
            ir_version: IR_VERSION,
            record_type: HeaderTag::Header,
            tools,
            max_output_tokens: Some(512),
            params: BTreeMap::new(),
            meta: IrMeta {
                stderr_mode: StderrMode::Auto,
                output_mode: Some(OutputMode::Reply),
                cwd: "/".into(),
                turn_budget: Some(4),
                extra: BTreeMap::new(),
            },
            extra: BTreeMap::new(),
        }
    }

    fn echo_tool() -> ToolDef {
        ToolDef {
            name: "echo".into(),
            description: "echo text".into(),
            parameters: json!({"type": "object"}),
        }
    }

    fn fresh_kernel(config: KernelConfig, tools: Vec<ToolDef>) -> (AgentKernel, Vec<WalEvent>) {
        let (session, wal) = SessionState::start_fresh(
            "sid-test".into(),
            test_header(tools),
            vec![IrMessage::system(0, "You are a test agent.")],
            WalConfigSnapshot::default(),
            true,
            "2026-01-01T00:00:00Z",
        );
        (AgentKernel::new(config, session, 1000), wal)
    }

    #[test]
    fn full_turn_cycle_with_parallel_tools_and_mid_cycle_steering() {
        let (mut kernel, init_wal) = fresh_kernel(KernelConfig::default(), vec![echo_tool()]);
        assert_eq!(init_wal.len(), 2);

        // 1. Submit initial prompt -> persists user WAL + starts inference turn 1.
        let fx = kernel.step(
            KernelEvent::SubmitPrompt {
                text: "run two tools".into(),
                media: Vec::new(),
                ts: "t1".into(),
            },
            1000,
        );
        assert!(fx.iter().any(|e| matches!(e, KernelEffect::PersistWal(_))));
        assert!(
            fx.iter()
                .any(|e| matches!(e, KernelEffect::StartInference { turn: 1 }))
        );

        // Zero-copy request view validates & serializes cleanly.
        let req_json = serde_json::to_string(&kernel.request_view(Some("r1"), None, Some(30)))
            .expect("serialize zero-copy request");
        assert!(req_json.contains("run two tools"));

        // 2. Provider streams 2 tool calls (with duplicate retry on tc1).
        for ev in [
            ProviderEvent::ToolCall {
                id: "tc1".into(),
                name: "echo".into(),
                arguments: json!({"v": 1}),
            },
            ProviderEvent::ToolCall {
                id: "tc1".into(),
                name: "echo".into(),
                arguments: json!({"v": 1}),
            },
            ProviderEvent::ToolCall {
                id: "tc2".into(),
                name: "echo".into(),
                arguments: json!({"v": 2}),
            },
            ProviderEvent::Done {
                finish_reason: "tool_calls".into(),
            },
        ] {
            let fx = kernel.step(
                KernelEvent::ProviderFrame {
                    event: ev,
                    ts: "t2".into(),
                },
                1100,
            );
            if let Some(KernelEffect::InvokeTool { call, .. }) = fx
                .iter()
                .find(|e| matches!(e, KernelEffect::InvokeTool { .. }))
            {
                assert_eq!(call.id, "tc1");
            }
        }

        // 3. Mid-cycle envelope arrives BEFORE tc2 finishes -> MUST NOT be injected between tools!
        let fx_steer = kernel.step(
            KernelEvent::ReceiveEnvelope {
                envelope: MaildirEnvelope {
                    headers: MaildirHeaders {
                        message_id: Some("msg-steer-1".into()),
                        from: Some("supervisor".into()),
                        reply_to: Some("mem://sup".into()),
                        ..Default::default()
                    },
                    body: "hurry up".into(),
                },
                ts: "t3".into(),
            },
            1150,
        );
        assert!(
            !fx_steer
                .iter()
                .any(|e| matches!(e, KernelEffect::PersistWal(_))),
            "steering envelope must wait for tool group closure"
        );

        // 4. Finish tc1 -> dispatches tc2 (still no steering injection).
        let fx_tc1 = kernel.step(
            KernelEvent::ToolFinished {
                call_id: "tc1".into(),
                exit_code: 0,
                is_error: false,
                output: "one".into(),
                media: Vec::new(),
                ctl_frames: Vec::new(),
                ts: "t4".into(),
            },
            1200,
        );
        assert!(
            fx_tc1
                .iter()
                .any(|e| matches!(e, KernelEffect::InvokeTool { call, .. } if call.id == "tc2"))
        );

        // 5. Finish tc2 -> closes tool group, injects steered user turn, acks msg-steer-1, starts turn 2!
        let fx_tc2 = kernel.step(
            KernelEvent::ToolFinished {
                call_id: "tc2".into(),
                exit_code: 0,
                is_error: false,
                output: "two".into(),
                media: Vec::new(),
                ctl_frames: Vec::new(),
                ts: "t5".into(),
            },
            1300,
        );
        assert!(
            fx_tc2.iter().any(
                |e| matches!(e, KernelEffect::AckEnvelopes { message_ids } if message_ids == &["msg-steer-1"])
            )
        );
        assert!(
            fx_tc2
                .iter()
                .any(|e| matches!(e, KernelEffect::StartInference { turn: 2 }))
        );
        assert!(kernel.session.validate_invariants().is_ok());

        // 6. Final assistant reply -> completes cycle AND emits SendReply to mem://sup!
        let _ = kernel.step(
            KernelEvent::ProviderFrame {
                event: ProviderEvent::TextDelta {
                    text: "all done".into(),
                },
                ts: "t6".into(),
            },
            1400,
        );
        let fx_done = kernel.step(
            KernelEvent::ProviderFrame {
                event: ProviderEvent::Done {
                    finish_reason: "stop".into(),
                },
                ts: "t6".into(),
            },
            1400,
        );
        assert!(fx_done.iter().any(|e| matches!(
            e,
            KernelEffect::SendReply { reply_to, in_reply_to, body, exit_code: 0 }
                if reply_to == "mem://sup" && in_reply_to == "msg-steer-1" && body == "all done"
        )));
        assert!(fx_done.iter().any(|e| matches!(
            e,
            KernelEffect::CycleCompleted { turns: 2, reply } if reply == "all done"
        )));
    }

    #[test]
    fn failure_mid_tool_batch_rolls_back_unclosed_tail_for_next_prompt() {
        let (mut kernel, _) = fresh_kernel(KernelConfig::default(), vec![echo_tool()]);
        let _ = kernel.step(
            KernelEvent::SubmitPrompt {
                text: "first".into(),
                media: Vec::new(),
                ts: "t1".into(),
            },
            1000,
        );
        let _ = kernel.step(
            KernelEvent::ProviderFrame {
                event: ProviderEvent::ToolCall {
                    id: "tc1".into(),
                    name: "echo".into(),
                    arguments: json!({}),
                },
                ts: "t2".into(),
            },
            1100,
        );
        let _ = kernel.step(
            KernelEvent::ProviderFrame {
                event: ProviderEvent::Done {
                    finish_reason: "tool_calls".into(),
                },
                ts: "t2".into(),
            },
            1100,
        );

        // Cancel while tc1 is still unclosed!
        let fx_cancel = kernel.step(KernelEvent::Cancel, 1200);
        assert!(fx_cancel.iter().any(|e| matches!(
            e,
            KernelEffect::CycleFailed {
                reason: KernelFailure::Cancelled,
                ..
            }
        )));
        assert!(kernel.session.validate_invariants().is_ok());

        // Subsequent prompt MUST succeed without IR invariant failure!
        let fx_next = kernel.step(
            KernelEvent::SubmitPrompt {
                text: "second".into(),
                media: Vec::new(),
                ts: "t3".into(),
            },
            1300,
        );
        assert!(
            fx_next
                .iter()
                .any(|e| matches!(e, KernelEffect::StartInference { turn: 1 }))
        );
    }

    #[test]
    fn hold_lease_blocks_idle_timeout_and_expires_deterministically() {
        let cfg = KernelConfig {
            idle_timeout_ms: Some(5_000),
            ..Default::default()
        };
        let (mut kernel, _) = fresh_kernel(cfg, vec![echo_tool()]);
        assert_eq!(kernel.next_deadline_ms(), Some(6_000));

        // Start a turn that registers a 10s hold lease via CtlFrame::Hold.
        let _ = kernel.step(
            KernelEvent::SubmitPrompt {
                text: "launch bg job".into(),
                media: Vec::new(),
                ts: "t1".into(),
            },
            1_000,
        );
        let _ = kernel.step(
            KernelEvent::ProviderFrame {
                event: ProviderEvent::ToolCall {
                    id: "tc1".into(),
                    name: "echo".into(),
                    arguments: json!({}),
                },
                ts: "t2".into(),
            },
            1_000,
        );
        let _ = kernel.step(
            KernelEvent::ProviderFrame {
                event: ProviderEvent::Done {
                    finish_reason: "tool_calls".into(),
                },
                ts: "t2".into(),
            },
            1_000,
        );
        let fx_tool = kernel.step(
            KernelEvent::ToolFinished {
                call_id: "tc1".into(),
                exit_code: 0,
                is_error: false,
                output: "started".into(),
                media: Vec::new(),
                ctl_frames: vec![CtlFrame::Hold {
                    id: "job-1".into(),
                    deadline_sec: 10,
                    label: Some("build".into()),
                }],
                ts: "t3".into(),
            },
            2_000,
        );
        assert!(
            fx_tool
                .iter()
                .any(|e| matches!(e, KernelEffect::HoldStarted { id, .. } if id == "job-1"))
        );

        // Complete cycle at t=2500.
        let _ = kernel.step(
            KernelEvent::ProviderFrame {
                event: ProviderEvent::TextDelta {
                    text: "waiting".into(),
                },
                ts: "t4".into(),
            },
            2_500,
        );
        let _ = kernel.step(
            KernelEvent::ProviderFrame {
                event: ProviderEvent::Done {
                    finish_reason: "stop".into(),
                },
                ts: "t4".into(),
            },
            2_500,
        );

        // Hold expires at 2_000 + 10_000 = 12_000; idle timeout (5s) must NOT fire at t=8_000!
        assert_eq!(kernel.next_deadline_ms(), Some(12_000));
        let fx_mid = kernel.step(KernelEvent::Tick { ts: "t5".into() }, 8_000);
        assert!(fx_mid.is_empty());

        // At t=12_000 hold expires -> synthesizes hold-expired prompt and starts a new cycle!
        let fx_exp = kernel.step(KernelEvent::Tick { ts: "t6".into() }, 12_000);
        assert!(
            fx_exp
                .iter()
                .any(|e| matches!(e, KernelEffect::HoldExpired { id, .. } if id == "job-1"))
        );
        assert!(
            fx_exp
                .iter()
                .any(|e| matches!(e, KernelEffect::StartInference { turn: 1 }))
        );
    }

    #[test]
    fn replay_events_restores_session_and_prunes_unclosed_tool_tail() {
        let (mut kernel, mut wal) = fresh_kernel(KernelConfig::default(), vec![echo_tool()]);
        for fx in kernel.step(
            KernelEvent::SubmitPrompt {
                text: "hello".into(),
                media: Vec::new(),
                ts: "t1".into(),
            },
            100,
        ) {
            if let KernelEffect::PersistWal(ev) = fx {
                wal.push(ev);
            }
        }
        // Simulate crash right after assistant requested a tool call (no Tool message written).
        for ev in [
            ProviderEvent::ToolCall {
                id: "tc-orphan".into(),
                name: "echo".into(),
                arguments: json!({}),
            },
            ProviderEvent::Done {
                finish_reason: "tool_calls".into(),
            },
        ] {
            for fx in kernel.step(
                KernelEvent::ProviderFrame {
                    event: ev,
                    ts: "t2".into(),
                },
                200,
            ) {
                if let KernelEffect::PersistWal(w) = fx {
                    wal.push(w);
                }
            }
        }

        let replayed =
            SessionState::replay_events(test_header(vec![echo_tool()]), wal, "fb".into());
        assert_eq!(replayed.session_id, "sid-test");
        assert!(replayed.validate_invariants().is_ok());
        // System + User survived; dangling Assistant(tool_calls) was pruned!
        assert_eq!(replayed.len(), 2);
    }
}
