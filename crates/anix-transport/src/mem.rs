//! `#![no_std]` in-memory multi-agent message bus for deterministic simulation testing
//! and single-process / browser / embedded multi-agent meshes.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::rc::Rc;
use alloc::vec::Vec;
use core::cell::RefCell;

use anix_proto::maildir::MaildirEnvelope;

use crate::{Endpoint, MailboxTransport};

/// Shared in-memory message router keyed by [`Endpoint`].
#[derive(Debug, Default, Clone)]
pub struct InMemoryBus {
    queues: Rc<RefCell<BTreeMap<Endpoint, VecDeque<MaildirEnvelope>>>>,
}

impl InMemoryBus {
    pub fn new() -> Self {
        Self::default()
    }

    /// Open a [`MailboxTransport`] handle bound to `address`.
    pub fn mailbox(&self, address: impl Into<Endpoint>) -> InMemoryMailbox {
        let address = address.into();
        self.queues.borrow_mut().entry(address.clone()).or_default();
        InMemoryMailbox {
            address,
            bus: self.clone(),
        }
    }

    /// Deliver an envelope directly to `to`.
    pub fn deliver(&self, to: &Endpoint, envelope: MaildirEnvelope) {
        self.queues
            .borrow_mut()
            .entry(to.clone())
            .or_default()
            .push_back(envelope);
    }

    /// Number of queued envelopes waiting at `address`.
    pub fn pending_count(&self, address: &Endpoint) -> usize {
        self.queues.borrow().get(address).map_or(0, VecDeque::len)
    }
}

/// Single agent's mailbox handle attached to an [`InMemoryBus`].
#[derive(Debug, Clone)]
pub struct InMemoryMailbox {
    address: Endpoint,
    bus: InMemoryBus,
}

impl InMemoryMailbox {
    pub fn address(&self) -> &Endpoint {
        &self.address
    }
}

impl MailboxTransport for InMemoryMailbox {
    type Error = core::convert::Infallible;

    fn poll_inbound(&mut self) -> Result<Vec<MaildirEnvelope>, Self::Error> {
        let mut queues = self.bus.queues.borrow_mut();
        let Some(q) = queues.get_mut(&self.address) else {
            return Ok(Vec::new());
        };
        Ok(q.drain(..).collect())
    }

    fn send(&mut self, to: &Endpoint, envelope: &MaildirEnvelope) -> Result<(), Self::Error> {
        self.bus.deliver(to, envelope.clone());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use anix_kernel::{AgentKernel, KernelConfig, KernelEffect, KernelEvent, SessionState};
    use anix_proto::IR_VERSION;
    use anix_proto::ir::{HeaderTag, IrHeader, IrMessage, IrMeta, OutputMode, StderrMode};
    use anix_proto::maildir::MaildirHeaders;
    use anix_proto::provider::ProviderEvent;
    use anix_proto::wal::WalConfigSnapshot;

    use crate::codec::serial_wire::{self, SerialFrame};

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
            params: alloc::collections::BTreeMap::new(),
            meta: IrMeta {
                stderr_mode: StderrMode::Auto,
                output_mode: Some(OutputMode::Reply),
                cwd: "/".into(),
                turn_budget: Some(4),
                extra: alloc::collections::BTreeMap::new(),
            },
            extra: alloc::collections::BTreeMap::new(),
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
}
