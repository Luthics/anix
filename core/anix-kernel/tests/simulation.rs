//! Deterministic simulation tests for [`anix_kernel::AgentKernel`], Tree WAL recovery,
//! hold leases, and turn-boundary steering.

use std::collections::BTreeMap;

use anix_kernel::{
    AgentKernel, KernelConfig, KernelEffect, KernelEvent, KernelFailure, SessionState,
};
use anix_proto::IR_VERSION;
use anix_proto::ctl::CtlFrame;
use anix_proto::ir::{HeaderTag, IrHeader, IrMessage, IrMeta, OutputMode, StderrMode, ToolDef};
use anix_proto::maildir::{MaildirEnvelope, MaildirHeaders};
use anix_proto::provider::ProviderEvent;
use anix_proto::wal::{WalConfigSnapshot, WalEvent};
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

    let replayed = SessionState::replay_events(test_header(vec![echo_tool()]), wal, "fb".into());
    assert_eq!(replayed.session_id, "sid-test");
    assert!(replayed.validate_invariants().is_ok());
    // System + User survived; dangling Assistant(tool_calls) was pruned!
    assert_eq!(replayed.len(), 2);
}
