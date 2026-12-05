//! Integration tests for [`anix_transport`] codecs and multi-kernel [`InMemoryBus`].

use std::collections::BTreeMap;

use anix_kernel::{AgentKernel, KernelConfig, KernelEffect, KernelEvent, SessionState};
use anix_proto::IR_VERSION;
use anix_proto::ir::{HeaderTag, IrHeader, IrMessage, IrMeta, OutputMode, StderrMode};
use anix_proto::maildir::{MaildirEnvelope, MaildirHeaders};
use anix_proto::provider::ProviderEvent;
use anix_proto::wal::WalConfigSnapshot;
use anix_transport::codec::serial_wire::{self, SerialFrame};
use anix_transport::{Endpoint, InMemoryBus, MailboxTransport};

#[test]
fn serial_wire_round_trips_envelope_and_control_frames() {
    let env = MaildirEnvelope {
        headers: MaildirHeaders {
            message_id: Some("m-1".into()),
            from: Some("uart://0".into()),
            in_reply_to: Some("job-9".into()),
            ..Default::default()
        },
        body: "sensor=42".into(),
    };
    let encoded = serial_wire::encode(&SerialFrame::Envelope(env.clone())).unwrap();
    assert!(encoded.starts_with("ANIX MSG "));
    assert_eq!(
        serial_wire::decode(&encoded).unwrap(),
        SerialFrame::Envelope(env)
    );
}

#[test]
fn two_kernels_exchange_request_and_reply_over_in_memory_bus() {
    let bus = InMemoryBus::new();
    let mut supervisor_box = bus.mailbox("mem://supervisor");
    let mut worker_box = bus.mailbox("mem://worker");

    let header = IrHeader {
        ir_version: IR_VERSION,
        record_type: HeaderTag::Header,
        tools: Vec::new(),
        max_output_tokens: Some(256),
        params: BTreeMap::new(),
        meta: IrMeta {
            stderr_mode: StderrMode::Auto,
            output_mode: Some(OutputMode::Reply),
            cwd: "/".into(),
            turn_budget: Some(4),
            extra: BTreeMap::new(),
        },
        extra: BTreeMap::new(),
    };
    let (session, _) = SessionState::start_fresh(
        "worker-1".into(),
        header,
        vec![IrMessage::system(0, "Worker")],
        WalConfigSnapshot::default(),
        true,
        "t0",
    );
    let mut worker = AgentKernel::new(KernelConfig::default(), session, 100);

    // Supervisor sends task over InMemoryBus requesting reply on mem://supervisor.
    supervisor_box
        .send(
            worker_box.address(),
            &MaildirEnvelope {
                headers: MaildirHeaders {
                    message_id: Some("req-42".into()),
                    from: Some("mem://supervisor".into()),
                    reply_to: Some("mem://supervisor".into()),
                    ..Default::default()
                },
                body: "compute 6*7".into(),
            },
        )
        .unwrap();

    // Worker polls inbound mailbox -> feeds kernel -> gets StartInference -> replies "42".
    let incoming = worker_box.poll_inbound().unwrap();
    assert_eq!(incoming.len(), 1);
    let fx = worker.step(
        KernelEvent::ReceiveEnvelope {
            envelope: incoming.into_iter().next().unwrap(),
            ts: "t1".into(),
        },
        200,
    );
    assert!(
        fx.iter()
            .any(|e| matches!(e, KernelEffect::StartInference { turn: 1 }))
    );

    let _ = worker.step(
        KernelEvent::ProviderFrame {
            event: ProviderEvent::TextDelta { text: "42".into() },
            ts: "t2".into(),
        },
        300,
    );
    let fx_done = worker.step(
        KernelEvent::ProviderFrame {
            event: ProviderEvent::Done {
                finish_reason: "stop".into(),
            },
            ts: "t2".into(),
        },
        300,
    );

    // Dispatch SendReply effect via MailboxTransport back to supervisor.
    for effect in fx_done {
        if let KernelEffect::SendReply {
            reply_to,
            in_reply_to,
            body,
            exit_code,
        } = effect
        {
            worker_box
                .send(
                    &Endpoint::from(reply_to),
                    &MaildirEnvelope {
                        headers: MaildirHeaders {
                            in_reply_to: Some(in_reply_to),
                            from: Some("mem://worker".into()),
                            exit_code: Some(exit_code),
                            ..Default::default()
                        },
                        body,
                    },
                )
                .unwrap();
        }
    }

    // Supervisor receives correlated reply!
    let replies = supervisor_box.poll_inbound().unwrap();
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].body, "42");
    assert_eq!(replies[0].headers.in_reply_to.as_deref(), Some("req-42"));
    assert_eq!(replies[0].headers.exit_code, Some(0));
}

#[derive(Default)]
struct MockSerialHost {
    inbound: std::collections::VecDeque<String>,
    outbound: Vec<String>,
    wal_lines: Vec<String>,
    streamed: String,
    replies: Vec<(String, bool)>,
    tool_calls: Vec<String>,
    tick: u64,
}

impl MockSerialHost {
    fn push_in(&mut self, line: impl Into<String>) {
        self.inbound.push_back(line.into());
    }

    fn push_frame(&mut self, frame: &SerialFrame) {
        self.push_in(serial_wire::encode(frame).unwrap());
    }
}

impl anix_transport::SerialPortHost for MockSerialHost {
    fn now_ms(&self) -> u64 {
        self.tick * 1000
    }

    fn timestamp(&self) -> String {
        format!("2026-01-01T00:00:{:02}Z", self.tick % 60)
    }

    fn send_line(&mut self, line: &str) -> Result<(), String> {
        self.tick += 1;
        self.outbound.push(line.to_string());
        Ok(())
    }

    fn recv_line(&mut self, _max_bytes: usize) -> Result<Option<String>, String> {
        Ok(self.inbound.pop_front())
    }

    fn persist_wal(&mut self, event: &anix_proto::wal::WalEvent) -> Result<(), String> {
        let line = anix_transport::codec::jsonl::encode_wal_event(event)
            .map_err(|e| format!("wal encode: {e}"))?;
        self.wal_lines.push(line);
        Ok(())
    }

    fn invoke_tool(
        &mut self,
        _assistant_turn: u64,
        call: &anix_proto::ir::ToolCall,
    ) -> anix_transport::ToolInvocationResult {
        self.tool_calls.push(call.name.clone());
        anix_transport::ToolInvocationResult {
            exit_code: 0,
            is_error: false,
            output: "Linux 0.01 i386".into(),
            ..Default::default()
        }
    }

    fn on_delta(&mut self, kind: anix_kernel::DeltaKind, text: &str) {
        if kind == anix_kernel::DeltaKind::Text {
            self.streamed.push_str(text);
        }
    }

    fn on_reply(&mut self, reply: &str, streamed_text: bool) -> Result<(), String> {
        self.replies.push((reply.to_string(), streamed_text));
        Ok(())
    }

    fn on_usage(
        &mut self,
        ctx_tokens: u64,
        run_usage: &anix_proto::provider::TokenUsage,
        _session_usage: &anix_proto::provider::TokenUsage,
    ) {
        self.outbound.push(format!(
            "USAGE ctx={ctx_tokens} {}",
            anix_transport::runner::format_usage_summary(run_usage)
        ));
    }
}

#[test]
fn runner_drives_handshake_streaming_tool_loop_and_wal_resume() {
    use anix_proto::ir::{ToolCall, ToolDef};
    use anix_transport::{KernelRunner, SessionSpec, runner};

    let mut host = MockSerialHost::default();
    host.push_in(serial_wire::PREFIX_START);
    // Turn 1: tool call
    host.push_frame(&SerialFrame::ProviderEvent(ProviderEvent::ToolCall {
        id: "call-1".into(),
        name: "sh".into(),
        arguments: serde_json::json!({"cmd": "uname -a"}),
    }));
    host.push_frame(&SerialFrame::ProviderEvent(ProviderEvent::Done {
        finish_reason: "tool_calls".into(),
    }));
    // Turn 2: streamed final answer
    host.push_frame(&SerialFrame::ProviderEvent(ProviderEvent::TextDelta {
        text: "Running ".into(),
    }));
    host.push_frame(&SerialFrame::ProviderEvent(ProviderEvent::TextDelta {
        text: "Linux 0.01".into(),
    }));
    host.push_frame(&SerialFrame::ProviderEvent(ProviderEvent::Done {
        finish_reason: "stop".into(),
    }));

    runner::handshake(&mut host, "rust-tiny 0.01").unwrap();
    assert_eq!(host.outbound[0], "ANIX HELLO rust-tiny 0.01");

    let spec = SessionSpec {
        session_id: "tiny-1".into(),
        req_prefix: "tiny".into(),
        model: Some("gpt-5.4-mini".into()),
        system_prompt: "You are a retro OS assistant.".into(),
        tools: vec![ToolDef {
            name: "sh".into(),
            description: "Run shell".into(),
            parameters: serde_json::json!({"type": "object"}),
        }],
        max_turns: 4,
        max_output_tokens: Some(256),
        wal_config: WalConfigSnapshot::default(),
        compact_threshold_tokens: None,
        context_limit_tokens: None,
    };

    let mut kr = KernelRunner::open(&mut host, spec.clone(), &[]).unwrap();
    kr.submit_prompt(&mut host, "what kernel is this?").unwrap();

    assert_eq!(host.tool_calls, vec!["sh"]);
    assert_eq!(host.streamed, "Running Linux 0.01");
    assert_eq!(host.replies, vec![("Running Linux 0.01".into(), true)]);
    assert!(host.outbound[1].contains("\"model\":\"gpt-5.4-mini\""));
    assert!(host.outbound.iter().any(|l| l.starts_with("USAGE ctx=")));
    assert!(host.wal_lines.len() >= 5);

    // Simulate crash with an unclosed trailing tool call, then resume from WAL.
    let mut crashed_wal = host.wal_lines.clone();
    let unclosed = anix_proto::wal::WalEvent::Message {
        id: Some(99),
        parent_id: Some(5),
        turn_id: 99,
        role: anix_proto::wal::WalRole::Assistant,
        ts: "2026-01-01T00:00:59Z".into(),
        text: None,
        reasoning: None,
        tool_calls: vec![ToolCall {
            id: "dangling".into(),
            name: "sh".into(),
            arguments: serde_json::json!({"cmd": "sleep 999"}),
        }],
        tool_call_id: None,
        is_error: false,
        media: Vec::new(),
        provider_opaque: None,
        usage: None,
        message_ids: Vec::new(),
    };
    crashed_wal.push(anix_transport::codec::jsonl::encode_wal_event(&unclosed).unwrap());

    let mut host2 = MockSerialHost::default();
    host2.push_frame(&SerialFrame::ProviderEvent(ProviderEvent::TextDelta {
        text: "Still Linux 0.01".into(),
    }));
    host2.push_frame(&SerialFrame::ProviderEvent(ProviderEvent::Done {
        finish_reason: "stop".into(),
    }));

    let mut resumed = KernelRunner::open(&mut host2, spec, &crashed_wal).unwrap();
    assert_eq!(resumed.kernel.session.session_id, "tiny-1");
    // Unclosed dangling tool call must have been pruned on replay!
    assert!(resumed.kernel.session.validate_invariants().is_ok());

    resumed.submit_prompt(&mut host2, "confirm again").unwrap();
    assert_eq!(host2.streamed, "Still Linux 0.01");
    // Follow-up request must contain the replayed prior conversation.
    assert!(host2.outbound[0].contains("what kernel is this?"));
    assert!(host2.outbound[0].contains("Running Linux 0.01"));
    assert!(!host2.outbound[0].contains("dangling"));
}

#[test]
fn runner_handles_in_band_compaction_and_envelope_reply() {
    use anix_transport::{KernelRunner, SessionSpec};

    let mut host = MockSerialHost::default();
    // 1. Trigger NeedCompact via low compact_threshold on an inbound envelope with reply_to.
    let inbound_env = MaildirEnvelope {
        headers: MaildirHeaders {
            message_id: Some("msg-7".into()),
            from: Some("host://supervisor".into()),
            reply_to: Some("host://supervisor".into()),
            ..Default::default()
        },
        body: "check status".into(),
    };
    host.push_frame(&SerialFrame::Envelope(inbound_env));
    // First inference: normal reply + usage that exceeds compact_threshold (10 tokens).
    host.push_frame(&SerialFrame::ProviderEvent(ProviderEvent::TextDelta {
        text: "all green".into(),
    }));
    host.push_frame(&SerialFrame::ProviderEvent(ProviderEvent::Usage {
        input_tokens: 150,
        output_tokens: 20,
        cached_tokens: None,
        cache_write_tokens: None,
        reasoning_tokens: None,
        cost: None,
    }));
    host.push_frame(&SerialFrame::ProviderEvent(ProviderEvent::Done {
        finish_reason: "stop".into(),
    }));
    // Second envelope triggers NeedCompact -> runner performs in-band compaction -> then answers.
    let inbound_env2 = MaildirEnvelope {
        headers: MaildirHeaders {
            message_id: Some("msg-8".into()),
            from: Some("host://supervisor".into()),
            reply_to: Some("host://supervisor".into()),
            ..Default::default()
        },
        body: "next check".into(),
    };
    host.push_frame(&SerialFrame::Envelope(inbound_env2));
    // Compaction summary inference response:
    host.push_frame(&SerialFrame::ProviderEvent(ProviderEvent::TextDelta {
        text: "Prior status was all green.".into(),
    }));
    host.push_frame(&SerialFrame::ProviderEvent(ProviderEvent::Done {
        finish_reason: "stop".into(),
    }));
    // Post-compact answer:
    host.push_frame(&SerialFrame::ProviderEvent(ProviderEvent::TextDelta {
        text: "still green".into(),
    }));
    host.push_frame(&SerialFrame::ProviderEvent(ProviderEvent::Done {
        finish_reason: "stop".into(),
    }));

    let spec = SessionSpec {
        session_id: "esp-1".into(),
        req_prefix: "esp32c3".into(),
        model: None,
        system_prompt: "Device agent".into(),
        tools: Vec::new(),
        max_turns: 4,
        max_output_tokens: Some(128),
        wal_config: WalConfigSnapshot::default(),
        compact_threshold_tokens: Some(100),
        context_limit_tokens: None,
    };

    let mut kr = KernelRunner::open(&mut host, spec, &[]).unwrap();
    kr.run_envelope_loop(&mut host).unwrap();

    // Must have persisted a Checkpoint WAL event during in-band compaction.
    assert!(
        host.wal_lines
            .iter()
            .any(|l| l.contains("\"type\":\"checkpoint\"")),
        "expected checkpoint WAL event, got: {:?}",
        host.wal_lines
    );

    // Must have emitted correlated ANIX MSG replies for both envelopes.
    let reply_frames: Vec<MaildirEnvelope> = host
        .outbound
        .iter()
        .filter_map(|line| match serial_wire::decode(line).ok()? {
            SerialFrame::Envelope(env) => Some(env),
            _ => None,
        })
        .collect();
    assert_eq!(reply_frames.len(), 2);
    assert_eq!(reply_frames[0].body, "all green");
    assert_eq!(
        reply_frames[0].headers.in_reply_to.as_deref(),
        Some("msg-7")
    );
    assert_eq!(reply_frames[1].body, "still green");
    assert_eq!(
        reply_frames[1].headers.in_reply_to.as_deref(),
        Some("msg-8")
    );
}
