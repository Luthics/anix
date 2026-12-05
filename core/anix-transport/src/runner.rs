//! Shared `#![no_std]` synchronous kernel runner for constrained and freestanding ports.
//!
//! Instead of every port (Linux 0.01–2.4 `i386`, ESP32-C3, future RTOS targets) re-implementing
//! the `AgentKernel` effect loop, serial wire handshake, WAL resume/replay, live delta streaming,
//! in-band compaction, and mailbox replies, ports implement only the thin [`SerialPortHost`] HAL
//! and share this single verified driver.

use alloc::{
    collections::BTreeMap,
    format,
    string::{String, ToString},
    vec,
    vec::Vec,
};

use anix_kernel::{
    AgentKernel, DeltaKind, EntryMeta, KernelConfig, KernelEffect, KernelEvent, KernelFailure,
    ProviderTurn, SessionState,
};
use anix_proto::IR_VERSION;
use anix_proto::ir::{
    HeaderTag, IrHeader, IrMessage, IrMeta, OutputMode, StderrMode, ToolCall, ToolDef,
};
use anix_proto::maildir::{MaildirEnvelope, MaildirHeaders};
use anix_proto::provider::{
    ProviderEvent, ProviderRequestRef, RequestHeaderRef, RequestTag, TokenUsage,
};
use anix_proto::wal::{WalConfigSnapshot, WalEvent, ir_message_to_wal_event};

use crate::codec::jsonl;
use crate::codec::serial_wire::{self, SerialFrame};
use crate::ports::ToolInvocationResult;

/// Maximum single serial/UART line length accepted during inference and mailbox loops.
pub const MAX_WIRE_LINE_BYTES: usize = 8192;

/// Declarative session bootstrap specification supplied by a port.
#[derive(Debug, Clone)]
pub struct SessionSpec {
    pub session_id: String,
    pub req_prefix: String,
    pub model: Option<String>,
    pub system_prompt: String,
    pub tools: Vec<ToolDef>,
    pub max_turns: u32,
    pub max_output_tokens: Option<u32>,
    pub wal_config: WalConfigSnapshot,
    pub compact_threshold_tokens: Option<u64>,
    pub context_limit_tokens: Option<u32>,
}

/// Stateful `#![no_std]` driver binding an [`AgentKernel`] with request metadata (`req_prefix`,
/// optional `model` override) so ports never repeat effect-loop orchestration.
#[derive(Debug)]
pub struct KernelRunner {
    pub kernel: AgentKernel,
    req_prefix: String,
    model: Option<String>,
}

impl SessionSpec {
    pub fn into_header_and_config(
        self,
    ) -> (String, String, IrHeader, WalConfigSnapshot, KernelConfig) {
        let header = IrHeader {
            ir_version: IR_VERSION,
            record_type: HeaderTag::Header,
            tools: self.tools,
            max_output_tokens: self.max_output_tokens,
            params: BTreeMap::new(),
            meta: IrMeta {
                stderr_mode: self.wal_config.stderr.unwrap_or(StderrMode::Auto),
                output_mode: Some(self.wal_config.output.unwrap_or(OutputMode::Reply)),
                cwd: "/".into(),
                turn_budget: Some(self.max_turns),
                extra: BTreeMap::new(),
            },
            extra: BTreeMap::new(),
        };
        let config = KernelConfig {
            max_turns: self.max_turns,
            max_tokens: self.context_limit_tokens,
            compact_threshold: self.compact_threshold_tokens,
            ..Default::default()
        };
        (
            self.session_id,
            self.system_prompt,
            header,
            self.wal_config,
            config,
        )
    }
}

/// Minimal hardware/OS abstraction layer implemented by each freestanding `#![no_std]` port.
///
/// A port provides ONLY its native clock, line-oriented link (COM1, UART0, TCP, mock),
/// WAL sink, tool executor, and optional terminal output hooks. All Anix protocol and kernel
/// orchestration lives once in this module.
pub trait SerialPortHost {
    /// Monotonic milliseconds for kernel timers and hold leases.
    fn now_ms(&self) -> u64;

    /// ISO-8601 UTC timestamp string for WAL records.
    fn timestamp(&self) -> String;

    /// Transmit one `\n`-free wire line over the host link (implementation appends `\n`).
    fn send_line(&mut self, line: &str) -> Result<(), String>;

    /// Receive one trimmed wire line (without trailing `\r`/`\n`) from the host link.
    /// Returns `Ok(None)` on clean EOF.
    fn recv_line(&mut self, max_bytes: usize) -> Result<Option<String>, String>;

    /// Persist a single WAL event (e.g. append to `/anix.wal`, write to flash, or emit `ANIX WAL`).
    fn persist_wal(&mut self, event: &WalEvent) -> Result<(), String>;

    /// Execute one validated [`ToolCall`] on the guest OS or device.
    fn invoke_tool(&mut self, assistant_turn: u64, call: &ToolCall) -> ToolInvocationResult;

    /// Optional: receive live streamed text or reasoning deltas as inference progresses.
    fn on_delta(&mut self, _kind: DeltaKind, _text: &str) {}

    /// Optional: handle the final reply when a cycle succeeds.
    /// `streamed_text` is `true` if at least one non-empty [`DeltaKind::Text`] was already delivered
    /// via [`Self::on_delta`].
    fn on_reply(&mut self, _reply: &str, _streamed_text: bool) -> Result<(), String> {
        Ok(())
    }

    /// Optional: receive cycle completion token usage summary (`ctx_tokens`, `run_usage`, `session_usage`).
    fn on_usage(&mut self, _ctx_tokens: u64, _run_usage: &TokenUsage, _session_usage: &TokenUsage) {
    }
}

/// Format a [`TokenUsage`] summary matching `host/anix-core`'s `[usage]` line.
pub fn format_usage_summary(u: &TokenUsage) -> String {
    let mut extras = Vec::new();
    if u.cached() > 0 {
        extras.push(format!("cached={}", u.cached()));
    }
    if u.cache_write() > 0 {
        extras.push(format!("write={}", u.cache_write()));
    }
    if u.reasoning() > 0 {
        extras.push(format!("reasoning={}", u.reasoning()));
    }
    if extras.is_empty() {
        format!("in={} out={}", u.input_tokens, u.output_tokens)
    } else {
        format!(
            "in={} out={} ({})",
            u.input_tokens,
            u.output_tokens,
            extras.join(" ")
        )
    }
}

/// Encode and transmit a single [`SerialFrame`] over the host link.
pub fn send_frame<H: SerialPortHost>(host: &mut H, frame: &SerialFrame) -> Result<(), String> {
    let encoded = serial_wire::encode(frame).map_err(|e| format!("serial encode: {e}"))?;
    host.send_line(&encoded)
}

/// Perform the canonical `ANIX START` -> `ANIX HELLO <peer_id>` handshake.
pub fn handshake<H: SerialPortHost>(host: &mut H, peer_id: &str) -> Result<(), String> {
    loop {
        let Some(line) = host.recv_line(64)? else {
            return Err("serial closed before handshake".into());
        };
        if line == serial_wire::PREFIX_START {
            break;
        }
    }
    send_frame(host, &SerialFrame::Hello(peer_id.into()))
}

impl KernelRunner {
    /// Open either a fresh session or resume an existing session by replaying linear WAL JSONL lines.
    ///
    /// When `existing_wal_lines` contains at least one valid WAL event, [`SessionState::replay_events`]
    /// reconstructs the active window (honoring `Checkpoint` resets, `Fold` segments, and pruning
    /// unclosed trailing tool calls after crashes) without duplicating `SessionInit`.
    pub fn open<H: SerialPortHost>(
        host: &mut H,
        spec: SessionSpec,
        existing_wal_lines: &[String],
    ) -> Result<Self, String> {
        let req_prefix = spec.req_prefix.clone();
        let model = spec.model.clone();
        let (session_id, system_prompt, header, wal_config, config) = spec.into_header_and_config();

        let mut replayed_events = Vec::new();
        for raw in existing_wal_lines {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let ev = jsonl::decode_wal_event(trimmed)
                .map_err(|e| format!("invalid WAL event during resume: {e}"))?;
            replayed_events.push(ev);
        }

        let session = if !replayed_events.is_empty() {
            SessionState::replay_events(header, replayed_events, session_id)
        } else {
            let ts = host.timestamp();
            let (fresh, init_wal) = SessionState::start_fresh(
                session_id,
                header,
                vec![IrMessage::system(0, system_prompt)],
                wal_config,
                true,
                &ts,
            );
            for ev in &init_wal {
                host.persist_wal(ev)?;
            }
            fresh
        };

        Ok(Self {
            kernel: AgentKernel::new(config, session, host.now_ms()),
            req_prefix,
            model,
        })
    }

    /// Submit a single user prompt and drive [`AgentKernel`] to completion.
    pub fn submit_prompt<H: SerialPortHost>(
        &mut self,
        host: &mut H,
        prompt: impl Into<String>,
    ) -> Result<(), String> {
        let pending = self.kernel.step(
            KernelEvent::SubmitPrompt {
                text: prompt.into(),
                media: Vec::new(),
                ts: host.timestamp(),
            },
            host.now_ms(),
        );
        self.drive_effects(host, pending)
    }

    /// Stay alive after initial work, driving follow-up `ANIX MSG <envelope_json>` frames
    /// until EOF on the serial/UART link.
    pub fn run_envelope_loop<H: SerialPortHost>(&mut self, host: &mut H) -> Result<(), String> {
        while let Some(raw) = host.recv_line(MAX_WIRE_LINE_BYTES)? {
            if raw.is_empty() || raw == serial_wire::PREFIX_START {
                continue;
            }
            if let Ok(SerialFrame::Envelope(envelope)) = serial_wire::decode(&raw) {
                let pending = self.kernel.step(
                    KernelEvent::ReceiveEnvelope {
                        envelope,
                        ts: host.timestamp(),
                    },
                    host.now_ms(),
                );
                self.drive_effects(host, pending)?;
                send_frame(host, &SerialFrame::Complete)?;
            }
        }
        Ok(())
    }

    /// Execute all queued [`KernelEffect`]s until the current cycle settles.
    pub fn drive_effects<H: SerialPortHost>(
        &mut self,
        host: &mut H,
        mut pending: Vec<KernelEffect>,
    ) -> Result<(), String> {
        let mut streamed_text = false;
        while !pending.is_empty() {
            let batch = core::mem::take(&mut pending);
            for effect in batch {
                match effect {
                    KernelEffect::PersistWal(ev) => {
                        host.persist_wal(&ev)?;
                    }
                    KernelEffect::EmitDelta { kind, text } => {
                        if kind == DeltaKind::Text && !text.is_empty() {
                            streamed_text = true;
                        }
                        host.on_delta(kind, &text);
                    }
                    KernelEffect::StartInference { turn } => {
                        streamed_text = false;
                        let req_id = format!("{}-{turn}", self.req_prefix);
                        // Zero-copy borrowed request serialization (no IrStream::clone on tiny heaps).
                        let view = self.kernel.request_view(
                            Some(&req_id),
                            self.model.as_deref(),
                            Some(80),
                        );
                        let req_json = jsonl::encode_request(&view)
                            .map_err(|e| format!("Provider request: {e}"))?;
                        host.send_line(&req_json)?;

                        let mut terminated = false;
                        while let Some(raw) = host.recv_line(MAX_WIRE_LINE_BYTES)? {
                            if raw.is_empty() || raw == serial_wire::PREFIX_START {
                                continue;
                            }
                            match serial_wire::decode(&raw) {
                                Ok(SerialFrame::Start) => continue,
                                Ok(SerialFrame::Envelope(envelope)) => {
                                    let next = self.kernel.step(
                                        KernelEvent::ReceiveEnvelope {
                                            envelope,
                                            ts: host.timestamp(),
                                        },
                                        host.now_ms(),
                                    );
                                    pending.extend(next);
                                }
                                Ok(SerialFrame::ProviderEvent(event)) => {
                                    let is_terminal = matches!(
                                        event,
                                        ProviderEvent::Done { .. } | ProviderEvent::Error { .. }
                                    );
                                    let next = self.kernel.step(
                                        KernelEvent::ProviderFrame {
                                            event,
                                            ts: host.timestamp(),
                                        },
                                        host.now_ms(),
                                    );
                                    pending.extend(next);
                                    if is_terminal {
                                        terminated = true;
                                        break;
                                    }
                                }
                                Ok(_) => {}
                                Err(e) => return Err(format!("invalid Provider event: {e}")),
                            }
                        }
                        if !terminated {
                            return Err("Provider connection closed".into());
                        }
                    }
                    KernelEffect::InvokeTool {
                        assistant_turn,
                        call,
                    } => {
                        let res = host.invoke_tool(assistant_turn, &call);
                        let next = self.kernel.step(
                            KernelEvent::ToolFinished {
                                call_id: call.id,
                                exit_code: res.exit_code,
                                is_error: res.is_error,
                                output: res.output,
                                media: res.media,
                                ctl_frames: res.ctl_frames,
                                ts: host.timestamp(),
                            },
                            host.now_ms(),
                        );
                        pending.extend(next);
                    }
                    KernelEffect::NeedCompact { .. } => {
                        let event = run_in_band_compaction(
                            host,
                            &self.kernel,
                            &self.req_prefix,
                            self.model.as_deref(),
                        )?;
                        let next = self.kernel.step(event, host.now_ms());
                        pending.extend(next);
                    }
                    KernelEffect::SendReply {
                        reply_to,
                        in_reply_to,
                        body,
                        exit_code,
                    } => {
                        let reply_env = MaildirEnvelope {
                            headers: MaildirHeaders {
                                from: Some(self.kernel.session.session_id.clone()),
                                reply_to: Some(reply_to),
                                in_reply_to: Some(in_reply_to),
                                exit_code: Some(exit_code),
                                ..Default::default()
                            },
                            body,
                        };
                        send_frame(host, &SerialFrame::Envelope(reply_env))?;
                    }
                    KernelEffect::CycleCompleted { reply, .. } => {
                        host.on_reply(&reply, streamed_text)?;
                        host.on_usage(
                            self.kernel.session.current_context_tokens(),
                            &self.kernel.session.run_usage,
                            &self.kernel.session.session_usage,
                        );
                        streamed_text = false;
                    }
                    KernelEffect::CycleFailed { reason, .. } => {
                        return Err(reason.to_string());
                    }
                    KernelEffect::IdleTimeout => {
                        return Err("idle timeout".into());
                    }
                    KernelEffect::NeedFoldSummary { .. }
                    | KernelEffect::FoldCommitted { .. }
                    | KernelEffect::AckEnvelopes { .. }
                    | KernelEffect::HoldStarted { .. }
                    | KernelEffect::HoldReleased { .. }
                    | KernelEffect::HoldExpired { .. }
                    | KernelEffect::PlanUpdated { .. }
                    | KernelEffect::SubagentUpdated { .. }
                    | KernelEffect::Warning(_) => {}
                }
            }
        }
        Ok(())
    }
}

/// Perform lightweight `#![no_std]` in-band compaction over the same serial/UART inference link.
fn run_in_band_compaction<H: SerialPortHost>(
    host: &mut H,
    kernel: &AgentKernel,
    req_prefix: &str,
    model: Option<&str>,
) -> Result<KernelEvent, String> {
    let session = &kernel.session;
    let system_prompt = session
        .messages()
        .iter()
        .find_map(|m| match m {
            IrMessage::System { text, .. } => Some(text.clone()),
            _ => None,
        })
        .unwrap_or_default();

    let mut compact_messages = Vec::with_capacity(session.messages().len() + 1);
    compact_messages.extend(session.messages().iter().cloned());
    compact_messages.push(IrMessage::user(
        session.next_turn_id,
        "Summarize the prior conversation concisely, preserving key facts, decisions, file paths, and pending tasks so we can continue cleanly in a fresh context window.",
    ));

    let empty_tools: [ToolDef; 0] = [];
    let empty_params = BTreeMap::new();
    let empty_extra = BTreeMap::new();
    let compact_meta = IrMeta {
        stderr_mode: StderrMode::Auto,
        output_mode: Some(OutputMode::Reply),
        cwd: session.header.meta.cwd.clone(),
        turn_budget: Some(1),
        extra: BTreeMap::new(),
    };
    let req_id = format!("{req_prefix}-compact-{}", session.next_turn_id);
    let compact_req = ProviderRequestRef {
        ir_version: IR_VERSION,
        record_type: RequestTag::Request,
        request_id: Some(&req_id),
        session_id: Some(session.session_id.as_str()),
        model,
        timeout_sec: Some(80),
        header: RequestHeaderRef {
            tools: &empty_tools,
            max_output_tokens: Some(512),
            params: &empty_params,
            meta: &compact_meta,
            extra: &empty_extra,
        },
        messages: &compact_messages,
    };
    let req_json =
        jsonl::encode_request(&compact_req).map_err(|e| format!("Compact request: {e}"))?;
    host.send_line(&req_json)?;

    let mut turn = ProviderTurn::default();
    let mut terminated = false;
    while let Some(raw) = host.recv_line(MAX_WIRE_LINE_BYTES)? {
        if raw.is_empty() || raw == serial_wire::PREFIX_START {
            continue;
        }
        if let Ok(SerialFrame::ProviderEvent(event)) = serial_wire::decode(&raw)
            && turn.ingest(event)
        {
            terminated = true;
            break;
        }
    }
    if !terminated {
        return Ok(KernelEvent::CompactFailed {
            failure: KernelFailure::HostError("Provider closed during compaction".into()),
        });
    }

    if let Some((code, message, retryable)) = turn.last_error.take() {
        return Ok(KernelEvent::CompactFailed {
            failure: KernelFailure::Provider {
                code,
                message,
                retryable,
            },
        });
    }
    let result = turn.into_result();
    if result.text.trim().is_empty() {
        return Ok(KernelEvent::CompactFailed {
            failure: KernelFailure::EmptyProviderResponse,
        });
    }

    let ts = host.timestamp();
    let checkpoint_turn_id = session.next_turn_id;
    let mut next_node_id = session.next_node_id;
    let mut alloc_node = |tree_mode: bool| -> Option<u64> {
        if !tree_mode {
            return None;
        }
        let id = next_node_id;
        next_node_id += 1;
        Some(id)
    };

    let mut cumulative_usage = session.session_usage;
    if let Some(ref cu) = result.usage {
        cumulative_usage.add_assign(cu);
    }

    let cp_node_id = alloc_node(session.tree_mode);
    let checkpoint_ev = WalEvent::Checkpoint {
        id: cp_node_id,
        parent_id: session.head_id,
        ir_version: IR_VERSION,
        turn_id: checkpoint_turn_id,
        ts: ts.clone(),
        session_id: Some(session.session_id.clone()),
        config: WalConfigSnapshot {
            stderr: Some(session.header.meta.stderr_mode),
            output: session.header.meta.output_mode,
            shell: None,
            tool_name: None,
        },
        compact_usage: result.usage,
        cumulative_usage: Some(cumulative_usage),
    };
    host.persist_wal(&checkpoint_ev)?;

    let mut new_entries = Vec::new();
    let mut parent = cp_node_id;
    let mut next_turn = checkpoint_turn_id + 1;

    if !system_prompt.is_empty() {
        let sys_msg = IrMessage::system(next_turn, system_prompt);
        next_turn += 1;
        let nid = alloc_node(session.tree_mode);
        let ev = ir_message_to_wal_event(nid, parent, &sys_msg, ts.clone(), None, Vec::new());
        host.persist_wal(&ev)?;
        new_entries.push((
            sys_msg,
            EntryMeta {
                node_id: nid,
                entry_usage: Default::default(),
            },
        ));
        parent = nid;
    }

    let summary_msg = IrMessage::user(
        next_turn,
        format!("[Compacted conversation summary]\n{}", result.text.trim()),
    );
    next_turn += 1;
    let sum_nid = alloc_node(session.tree_mode);
    let sum_ev = ir_message_to_wal_event(
        sum_nid,
        parent,
        &summary_msg,
        ts.clone(),
        result.usage,
        Vec::new(),
    );
    host.persist_wal(&sum_ev)?;
    new_entries.push((
        summary_msg,
        EntryMeta {
            node_id: sum_nid,
            entry_usage: result.usage.unwrap_or_default(),
        },
    ));

    Ok(KernelEvent::CompactCompleted {
        new_entries,
        checkpoint_turn_id,
        next_turn_id: next_turn,
        head_id: sum_nid,
        next_node_id,
        compact_usage: result.usage,
        cumulative_usage,
        ts,
    })
}
