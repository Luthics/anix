//! Transport-independent communication layer for Anix (**Layer 2: Transport Decoupling**).
//!
//! Decouples *what* information flows in and out of [`anix_kernel::AgentKernel`] from
//! *how* bytes move over any substrate:
//! - [`endpoint::Endpoint`]: opaque URI-style transport address (`maildir://`, `serial://`,
//!   `uart://`, `postmessage://`, `mqtt://`, `mem://`, `evm://`, …).
//! - [`ports`]: 4 minimal, orthogonal semantic ports ([`MailboxTransport`], [`InferenceTransport`],
//!   [`ToolTransport`], [`JournalTransport`]) with zero OS primitives.
//! - [`codec`]: `#![no_std]` wire framing for JSONL, envelopes, and line-framed serial/UART links.
//! - [`mem`]: `#![no_std]` in-memory multi-agent message bus for deterministic simulation & embedded meshes.

#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

pub mod codec;
pub mod endpoint;
pub mod mem;
pub mod ports;
pub mod runner;

pub use endpoint::Endpoint;
pub use mem::{InMemoryBus, InMemoryMailbox};
pub use ports::{
    InferenceTransport, JournalTransport, MailboxTransport, NullJournal, NullMailbox,
    ToolInvocationResult, ToolTransport,
};
pub use runner::{KernelRunner, SerialPortHost, SessionSpec};
