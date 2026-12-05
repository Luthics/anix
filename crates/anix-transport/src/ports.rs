//! Four minimal, orthogonal semantic transport ports (zero OS primitives).

use alloc::{string::String, vec::Vec};

use anix_proto::ctl::CtlFrame;
use anix_proto::ir::{MediaAttachment, ToolCall};
use anix_proto::maildir::MaildirEnvelope;
use anix_proto::provider::{ProviderEvent, ProviderRequestRef};
use anix_proto::wal::WalEvent;

use crate::Endpoint;

/// Result returned by a [`ToolTransport`] after executing one [`ToolCall`].
#[derive(Debug, Clone, Default)]
pub struct ToolInvocationResult {
    pub exit_code: i32,
    pub is_error: bool,
    pub output: String,
    pub media: Vec<MediaAttachment>,
    pub ctl_frames: Vec<CtlFrame>,
}

/// Port 1: Asynchronous message passing between agents, humans, or external supervisors.
pub trait MailboxTransport {
    type Error;

    /// Claim any immediately available inbound envelopes without blocking.
    fn poll_inbound(&mut self) -> Result<Vec<MaildirEnvelope>, Self::Error>;

    /// Deliver an envelope to the target [`Endpoint`].
    fn send(&mut self, to: &Endpoint, envelope: &MaildirEnvelope) -> Result<(), Self::Error>;

    /// Mark previously polled message IDs as durably committed by the kernel.
    fn ack(&mut self, _message_ids: &[String]) -> Result<(), Self::Error> {
        Ok(())
    }
}

/// Port 2: Streaming model inference transport (Coprocess pipe, HTTP SSE, UART relay, etc.).
pub trait InferenceTransport {
    type Error;

    /// Dispatch a zero-copy [`ProviderRequestRef`] and stream back [`ProviderEvent`] frames.
    fn infer(
        &mut self,
        request: ProviderRequestRef<'_>,
        on_event: &mut dyn FnMut(ProviderEvent),
    ) -> Result<(), Self::Error>;
}

/// Port 3: Tool / world action execution transport (`msh`, `/bin/sh`, JS iframe, firmware table, etc.).
pub trait ToolTransport {
    type Error;

    fn invoke(
        &mut self,
        assistant_turn: u64,
        call: &ToolCall,
    ) -> Result<ToolInvocationResult, Self::Error>;
}

/// Port 4: Append-only durable journal sink (JSONL+flock, bare file, Flash/NVS, IndexedDB, UART).
pub trait JournalTransport {
    type Error;

    fn append(&mut self, event: &WalEvent) -> Result<(), Self::Error>;

    fn flush(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

/// No-op [`JournalTransport`] for stateless sessions.
#[derive(Debug, Default, Clone, Copy)]
pub struct NullJournal;

impl JournalTransport for NullJournal {
    type Error = core::convert::Infallible;

    fn append(&mut self, _event: &WalEvent) -> Result<(), Self::Error> {
        Ok(())
    }
}

/// No-op [`MailboxTransport`] for one-shot sessions without an inbox.
#[derive(Debug, Default, Clone, Copy)]
pub struct NullMailbox;

impl MailboxTransport for NullMailbox {
    type Error = core::convert::Infallible;

    fn poll_inbound(&mut self) -> Result<Vec<MaildirEnvelope>, Self::Error> {
        Ok(Vec::new())
    }

    fn send(&mut self, _to: &Endpoint, _envelope: &MaildirEnvelope) -> Result<(), Self::Error> {
        Ok(())
    }
}
