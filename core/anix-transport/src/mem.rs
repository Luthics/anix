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
