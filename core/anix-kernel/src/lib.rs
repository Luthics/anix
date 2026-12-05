//! Pure `#![no_std]` Sans-I/O Agent Kernel for Anix.
//!
//! This crate is **Layer 1 (Runtime Decoupling)**: it owns the complete Agent Loop,
//! Tree WAL lineage & recovery, Canonical IR assembly, turn/token budgets, and
//! Mailbox/Hold/Steering state machine with **zero OS dependencies, zero `std`,
//! zero async runtime, and zero I/O callbacks**.
//!
//! Any host (modern OS `anix-core`, Browser WASM, Linux 0.01, ESP32/RTOS, C ABI, or
//! transactional VMs like EVM/zkVM) drives [`AgentKernel`] by feeding [`KernelEvent`]
//! plus monotonic milliseconds (`now_ms: u64`) into [`AgentKernel::step`] and executing
//! the returned [`KernelEffect`]s.

#![no_std]

extern crate alloc;

pub mod engine;
pub mod mailbox;
pub mod protocol;
pub mod session;
pub mod turn;
pub mod wal_ops;

pub use engine::AgentKernel;
pub use mailbox::{ActiveHold, HoldRelease, HoldReleaseReason, MailboxState, format_envelope_body};
pub use protocol::{
    CompactReason, DeltaKind, KernelConfig, KernelEffect, KernelEvent, KernelFailure, KernelPhase,
};
pub use session::{EntryMeta, FoldCommit, SessionState};
pub use turn::{ProviderTurn, ProviderTurnResult, format_tool_message};
pub use wal_ops::{align_fold_from_turn, estimate_context_tokens, last_closed_message_len};
