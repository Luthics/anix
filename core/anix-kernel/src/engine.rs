//! Pure `#![no_std]` Sans-I/O Agent Loop state machine (`AgentKernel`).
//!
//! All state transitions happen inside [`AgentKernel::step`], which consumes a
//! [`KernelEvent`] plus monotonic host time (`now_ms: u64`) and returns an ordered
//! `Vec<KernelEffect>`. No OS calls, no async runtime, no blocking I/O, no callback traits.

use alloc::collections::VecDeque;
use alloc::{format, string::String, vec::Vec};

use anix_proto::ctl::CtlFrame;
use anix_proto::exit_code::ExitCode;
use anix_proto::ir::{ALLOWED_MEDIA_MIMES, IrError, IrMessage, MediaAttachment, ToolCall};
use anix_proto::maildir::MaildirEnvelope;
use anix_proto::provider::{ProviderEvent, ProviderRequestRef, TokenUsage};

use crate::mailbox::{ActiveHold, HoldReleaseReason, MailboxState, format_expired_holds_notice};
use crate::protocol::{
    CompactReason, DeltaKind, KernelConfig, KernelEffect, KernelEvent, KernelFailure, KernelPhase,
};
use crate::session::SessionState;
use crate::turn::{ProviderTurn, format_tool_message};
use crate::wal_ops::align_fold_from_turn;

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
