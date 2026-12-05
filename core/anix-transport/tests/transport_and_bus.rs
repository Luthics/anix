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
